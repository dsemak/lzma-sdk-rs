//! Branch and delta filters, which change data before the compression and restore it after.

use crate::error::{invalid_option, Error, Result};

const ARM64_UNSUPPORTED: &str = "ARM64 branch filters require sdk-23-01 or newer";
const RISCV_UNSUPPORTED: &str = "RISC-V branch filters require sdk-26-00 or newer";

/// Direction of a [`BranchConverter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMode {
    /// Convert code before the compression, so that it compresses better.
    Encode,

    /// Restore the code after the decompression.
    Decode,
}

/// Instruction set of the code that a branch filter converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchFilter {
    /// x86 and x86_64.
    X86,
    /// 32-bit ARM (A32).
    Arm,
    /// ARM Thumb (T16/T32).
    ArmThumb,
    /// 64-bit ARM (AArch64).
    Arm64,
    /// PowerPC.
    PowerPc,
    /// SPARC.
    Sparc,
    /// IA-64 (Itanium).
    Ia64,
    /// RISC-V.
    RiscV,
}

impl BranchFilter {
    /// Returns whether the selected SDK version has this filter.
    ///
    /// [`Self::Arm64`] needs `sdk-23-01` or newer and [`Self::RiscV`] needs `sdk-26-00`. All
    /// versions have the other filters.
    pub fn is_supported(self) -> bool {
        self.unsupported_message().is_none()
    }

    /// Returns the reason why the selected SDK version does not have this filter.
    fn unsupported_message(self) -> Option<&'static str> {
        match self {
            Self::Arm64 if cfg!(not(any(feature = "sdk-23-01", feature = "sdk-26-00"))) => {
                Some(ARM64_UNSUPPORTED)
            }
            Self::RiscV if cfg!(not(feature = "sdk-26-00")) => Some(RISCV_UNSUPPORTED),
            _ => None,
        }
    }
}

/// A filter that changes the data before `LZMA` or `LZMA2`, so that it compresses better.
///
/// The encoders take a list of up to three filters. The first one gets the original data, and each
/// of the others gets the output of the one before it. A decoder needs the same list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// Replaces each byte with its difference to the byte `distance` bytes before it.
    Delta {
        /// The distance in bytes, from 1 to 256.
        distance: u32,
    },
    /// Converts the branch addresses in executable code, also known as BCJ. A [`BranchFilter`] can be
    /// turned into this filter with a start offset of 0.
    Branch {
        /// The instruction set of the code.
        filter: BranchFilter,
        /// Address of the first byte of the data. It must be a multiple of 16 for IA-64, of 4 for
        /// ARM, ARM64, PowerPC and SPARC, and of 2 for ARM Thumb and RISC-V.
        start_offset: u32,
    },
}

impl From<BranchFilter> for Filter {
    fn from(filter: BranchFilter) -> Self {
        Self::Branch {
            filter,
            start_offset: 0,
        }
    }
}

impl Filter {
    /// Checks the options and that the selected SDK version has the filter.
    pub(crate) fn check(self) -> Result<()> {
        self.check_except_offset()?;
        if let Self::Branch {
            filter,
            start_offset,
        } = self
        {
            check_alignment(filter, "start_offset", start_offset)?;
        }
        Ok(())
    }

    /// Checks everything like [`Self::check`], but not the alignment of the start offset.
    pub(crate) fn check_except_offset(self) -> Result<()> {
        match self {
            Self::Delta { distance } => check_distance(distance),
            Self::Branch { filter, .. } => match filter.unsupported_message() {
                Some(message) => Err(Error::UnsupportedFeature(message.to_string())),
                None => Ok(()),
            },
        }
    }
}

/// Branch filter for code that arrives in pieces. It changes the code in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchConverter {
    filter: BranchFilter,
    mode: BranchMode,
    /// Address of the next byte.
    pc: u32,
    /// State of the x86 filter. The others have none.
    x86_state: u32,
}

impl BranchConverter {
    /// Creates a converter for code whose first byte has the address `start_pc`. It checks nothing,
    /// so use [`Self::try_new`] if the filter comes from untrusted data.
    ///
    /// If the SDK does not have the filter, [`Self::transform_in_place`] panics. `start_pc` must be
    /// a multiple of 16 for IA-64, of 4 for ARM, ARM64, PowerPC and SPARC, and of 2 for ARM Thumb
    /// and RISC-V. With another value, decoding may not restore the data.
    pub fn new(filter: BranchFilter, mode: BranchMode, start_pc: u32) -> Self {
        Self {
            filter,
            mode,
            pc: start_pc,
            x86_state: 0,
        }
    }

    /// Creates a converter like [`Self::new`], but checks the filter and `start_pc`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if [`BranchFilter::is_supported`] is `false`, or
    /// [`Error::InvalidOption`] if `start_pc` is not a multiple of the number that [`Self::new`]
    /// names for the filter.
    pub fn try_new(filter: BranchFilter, mode: BranchMode, start_pc: u32) -> Result<Self> {
        if let Some(message) = filter.unsupported_message() {
            return Err(Error::UnsupportedFeature(message.to_string()));
        }
        check_alignment(filter, "start_pc", start_pc)?;
        Ok(Self::new(filter, mode, start_pc))
    }

    /// Starts new code whose first byte has the address `start_pc`. The rules for this address are
    /// those of [`Self::new`], and they are not checked here either.
    pub fn reset(&mut self, start_pc: u32) {
        self.pc = start_pc;
        self.x86_state = 0;
    }

    /// Converts the next part of the code and returns the number of bytes processed. This is less
    /// than the length of `data` if an incomplete instruction is left at the end.
    ///
    /// With `sdk-23-01` and newer, all filters except x86 need aligned data: 16 bytes for IA-64, 2
    /// for ARM Thumb and RISC-V, 4 for the others. Other data is converted through a temporary copy
    /// of the same size, so pass large unaligned buffers in smaller chunks.
    ///
    /// # Panics
    ///
    /// Panics if `data` is not empty and the selected SDK version does not have the filter.
    pub fn transform_in_place(&mut self, data: &mut [u8]) -> usize {
        if data.is_empty() {
            return 0;
        }

        let processed = match (self.filter, self.mode) {
            (BranchFilter::X86, BranchMode::Encode) => {
                convert_x86(data, self.pc, &mut self.x86_state, true)
            }
            (BranchFilter::X86, BranchMode::Decode) => {
                convert_x86(data, self.pc, &mut self.x86_state, false)
            }
            (BranchFilter::Arm, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::Arm, true)
            }
            (BranchFilter::Arm, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::Arm, false)
            }
            (BranchFilter::ArmThumb, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::ArmThumb, true)
            }
            (BranchFilter::ArmThumb, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::ArmThumb, false)
            }
            (BranchFilter::PowerPc, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::PowerPc, true)
            }
            (BranchFilter::PowerPc, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::PowerPc, false)
            }
            (BranchFilter::Sparc, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::Sparc, true)
            }
            (BranchFilter::Sparc, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::Sparc, false)
            }
            (BranchFilter::Ia64, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::Ia64, true)
            }
            (BranchFilter::Ia64, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::Ia64, false)
            }
            #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
            (BranchFilter::Arm64, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::Arm64, true)
            }
            #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
            (BranchFilter::Arm64, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::Arm64, false)
            }
            #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
            (BranchFilter::Arm64, _) => unsupported_branch_filter(ARM64_UNSUPPORTED),
            #[cfg(feature = "sdk-26-00")]
            (BranchFilter::RiscV, BranchMode::Encode) => {
                convert_branch(data, self.pc, BranchFilter::RiscV, true)
            }
            #[cfg(feature = "sdk-26-00")]
            (BranchFilter::RiscV, BranchMode::Decode) => {
                convert_branch(data, self.pc, BranchFilter::RiscV, false)
            }
            #[cfg(any(
                feature = "sdk-9-20",
                feature = "sdk-16-04",
                feature = "sdk-19-00",
                feature = "sdk-23-01"
            ))]
            (BranchFilter::RiscV, _) => unsupported_branch_filter(RISCV_UNSUPPORTED),
        };

        self.pc = self.pc.wrapping_add(processed as u32);

        processed
    }
}

/// Converts x86 code.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn convert_x86(data: &mut [u8], pc: u32, state: &mut u32, encode: bool) -> usize {
    // SAFETY: the pointer and the length describe `data`, which is borrowed mutably.
    unsafe {
        lzma_sdk_c_sys::x86_Convert(data.as_mut_ptr(), data.len(), pc, state, i32::from(encode))
    }
}

/// Converts x86 code.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn convert_x86(data: &mut [u8], pc: u32, state: &mut u32, encode: bool) -> usize {
    // SAFETY: the pointer and the length describe `data`, which is borrowed mutably.
    unsafe {
        let end = if encode {
            lzma_sdk_c_sys::z7_BranchConvSt_X86_Enc(data.as_mut_ptr(), data.len(), pc, state)
        } else {
            lzma_sdk_c_sys::z7_BranchConvSt_X86_Dec(data.as_mut_ptr(), data.len(), pc, state)
        };
        ptr_diff(data.as_mut_ptr(), end)
    }
}

/// Converts code of the other instruction sets.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn convert_branch(data: &mut [u8], pc: u32, filter: BranchFilter, encode: bool) -> usize {
    let encoding = i32::from(encode);
    // SAFETY: the pointer and the length describe `data`, which is borrowed mutably.
    unsafe {
        match filter {
            BranchFilter::Arm => {
                lzma_sdk_c_sys::ARM_Convert(data.as_mut_ptr(), data.len(), pc, encoding)
            }
            BranchFilter::ArmThumb => {
                lzma_sdk_c_sys::ARMT_Convert(data.as_mut_ptr(), data.len(), pc, encoding)
            }
            BranchFilter::PowerPc => {
                lzma_sdk_c_sys::PPC_Convert(data.as_mut_ptr(), data.len(), pc, encoding)
            }
            BranchFilter::Sparc => {
                lzma_sdk_c_sys::SPARC_Convert(data.as_mut_ptr(), data.len(), pc, encoding)
            }
            BranchFilter::Ia64 => {
                lzma_sdk_c_sys::IA64_Convert(data.as_mut_ptr(), data.len(), pc, encoding)
            }
            BranchFilter::Arm64 => unsupported_branch_filter(ARM64_UNSUPPORTED),
            BranchFilter::RiscV => unsupported_branch_filter(RISCV_UNSUPPORTED),
            BranchFilter::X86 => unreachable!("x86 conversion is handled separately"),
        }
    }
}

/// Returns the alignment of the instructions of `filter`, from the table in `Bra.h`. Since 23.01 the
/// SDK needs data with this alignment.
fn branch_alignment(filter: BranchFilter) -> usize {
    match filter {
        BranchFilter::X86 => 1,
        BranchFilter::ArmThumb | BranchFilter::RiscV => 2,
        BranchFilter::Arm | BranchFilter::Arm64 | BranchFilter::PowerPc | BranchFilter::Sparc => 4,
        BranchFilter::Ia64 => 16,
    }
}

/// Checks the address of the first byte of the data, which the option `name` has set.
fn check_alignment(filter: BranchFilter, name: &str, address: u32) -> Result<()> {
    let alignment = branch_alignment(filter);
    if address as usize % alignment != 0 {
        return Err(invalid_option(
            name.to_string(),
            format!("expected a multiple of {alignment}"),
        ));
    }
    Ok(())
}

/// Converts code of the other instruction sets. Data that is not aligned for the SDK is converted
/// in a temporary copy.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn convert_branch(data: &mut [u8], pc: u32, filter: BranchFilter, encode: bool) -> usize {
    let alignment = branch_alignment(filter);
    if data.as_ptr().align_offset(alignment) == 0 {
        // SAFETY: `data` is aligned for `filter`.
        return unsafe { convert_aligned_branch(data, pc, filter, encode) };
    }

    // One buffer for all of the data: the RISC-V filter may return a different count when the data
    // is split.
    let mut buffer = vec![0_u8; data.len() + alignment - 1];
    let start = buffer.as_ptr().align_offset(alignment);
    let aligned = &mut buffer[start..start + data.len()];
    aligned.copy_from_slice(data);
    // SAFETY: `aligned` starts at the offset that `align_offset` returned for this alignment.
    let processed = unsafe { convert_aligned_branch(aligned, pc, filter, encode) };
    data.copy_from_slice(aligned);
    processed
}

/// Calls the SDK converter for `filter`.
///
/// # Safety
///
/// `data` must be aligned to [`branch_alignment`] of `filter`.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
unsafe fn convert_aligned_branch(
    data: &mut [u8],
    pc: u32,
    filter: BranchFilter,
    encode: bool,
) -> usize {
    debug_assert_eq!(data.as_ptr().align_offset(branch_alignment(filter)), 0);
    // SAFETY: The pointer and length come from one slice, and the caller aligned it for `filter`.
    unsafe {
        let end = match (filter, encode) {
            (BranchFilter::Arm64, true) => {
                lzma_sdk_c_sys::z7_BranchConv_ARM64_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Arm64, false) => {
                lzma_sdk_c_sys::z7_BranchConv_ARM64_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Arm, true) => {
                lzma_sdk_c_sys::z7_BranchConv_ARM_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Arm, false) => {
                lzma_sdk_c_sys::z7_BranchConv_ARM_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::ArmThumb, true) => {
                lzma_sdk_c_sys::z7_BranchConv_ARMT_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::ArmThumb, false) => {
                lzma_sdk_c_sys::z7_BranchConv_ARMT_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::PowerPc, true) => {
                lzma_sdk_c_sys::z7_BranchConv_PPC_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::PowerPc, false) => {
                lzma_sdk_c_sys::z7_BranchConv_PPC_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Sparc, true) => {
                lzma_sdk_c_sys::z7_BranchConv_SPARC_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Sparc, false) => {
                lzma_sdk_c_sys::z7_BranchConv_SPARC_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Ia64, true) => {
                lzma_sdk_c_sys::z7_BranchConv_IA64_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            (BranchFilter::Ia64, false) => {
                lzma_sdk_c_sys::z7_BranchConv_IA64_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            #[cfg(feature = "sdk-26-00")]
            (BranchFilter::RiscV, true) => {
                lzma_sdk_c_sys::z7_BranchConv_RISCV_Enc(data.as_mut_ptr(), data.len(), pc)
            }
            #[cfg(feature = "sdk-26-00")]
            (BranchFilter::RiscV, false) => {
                lzma_sdk_c_sys::z7_BranchConv_RISCV_Dec(data.as_mut_ptr(), data.len(), pc)
            }
            #[cfg(feature = "sdk-23-01")]
            (BranchFilter::RiscV, _) => unsupported_branch_filter(RISCV_UNSUPPORTED),
            (BranchFilter::X86, _) => unreachable!("x86 conversion is handled separately"),
        };
        ptr_diff(data.as_mut_ptr(), end)
    }
}

/// Panics because the SDK does not have the filter.
#[cfg(not(feature = "sdk-26-00"))]
fn unsupported_branch_filter(message: &str) -> ! {
    panic!("{message}")
}

fn check_distance(distance: u32) -> Result<()> {
    if !(1..=256).contains(&distance) {
        return Err(invalid_option(
            "distance".to_string(),
            "delta distance must be in 1..=256".to_string(),
        ));
    }
    Ok(())
}

/// Delta filter for data that arrives in pieces. It changes the data in place.
///
/// It helps with values that repeat at regular distances, as in images and sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaFilter {
    distance: u32,
    /// State of the SDK, which always needs 256 bytes.
    state: [u8; 256],
}

impl DeltaFilter {
    /// Creates a filter that uses the difference to the byte `distance` bytes before, from 1 to
    /// 256.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `distance` is outside this range.
    pub fn new(distance: u32) -> Result<Self> {
        check_distance(distance)?;

        let mut filter = Self {
            distance,
            state: [0_u8; 256],
        };
        filter.reset();
        Ok(filter)
    }

    /// Starts new data, which does not depend on the data before it.
    pub fn reset(&mut self) {
        // SAFETY: `self.state` points to the exact 256-byte state buffer required by the SDK.
        unsafe {
            lzma_sdk_c_sys::Delta_Init(self.state.as_mut_ptr());
        }
    }

    /// Encodes the next part of the data. It can be split anywhere.
    pub fn encode_in_place(&mut self, data: &mut [u8]) {
        // SAFETY: The SDK mutates the provided byte slice in place and the state buffer is valid.
        unsafe {
            lzma_sdk_c_sys::Delta_Encode(
                self.state.as_mut_ptr(),
                self.distance,
                data.as_mut_ptr(),
                data.len(),
            );
        }
    }

    /// Decodes the next part of the data. It can be split anywhere.
    pub fn decode_in_place(&mut self, data: &mut [u8]) {
        // SAFETY: The SDK mutates the provided byte slice in place and the state buffer is valid.
        unsafe {
            lzma_sdk_c_sys::Delta_Decode(
                self.state.as_mut_ptr(),
                self.distance,
                data.as_mut_ptr(),
                data.len(),
            );
        }
    }
}

/// Returns the number of bytes from `start` to `end`, which the SDK returns as the position after
/// the last converted byte. Both must point into the same slice.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn ptr_diff(start: *mut u8, end: *mut u8) -> usize {
    (end as usize).saturating_sub(start as usize)
}

#[cfg(test)]
mod tests {
    use crate::testing::branch_heavy_data;
    use crate::testing::filters::ALL_BRANCH_FILTERS;
    use crate::Error;

    use super::{BranchConverter, BranchFilter, BranchMode, DeltaFilter};

    #[test]
    fn delta_round_trips_in_place() {
        let original = b"delta filter payload".repeat(8);
        let mut encoded = original.clone();
        let mut encoder = DeltaFilter::new(4).unwrap();
        encoder.encode_in_place(&mut encoded);
        assert_ne!(encoded, original);

        let mut decoder = DeltaFilter::new(4).unwrap();
        decoder.decode_in_place(&mut encoded);
        assert_eq!(encoded, original);
    }

    #[test]
    fn x86_branch_filter_round_trips() {
        let original = vec![
            0xE8, 0x00, 0x00, 0x00, 0x00, 0xC3, 0xE9, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut encoded = original.clone();

        let mut encoder = BranchConverter::new(BranchFilter::X86, BranchMode::Encode, 0);
        let processed = encoder.transform_in_place(&mut encoded);
        assert!(processed != 0);

        let mut decoder = BranchConverter::new(BranchFilter::X86, BranchMode::Decode, 0);
        decoder.transform_in_place(&mut encoded);
        assert_eq!(encoded, original);
    }

    #[test]
    fn conversion_does_not_depend_on_alignment() {
        for filter in ALL_BRANCH_FILTERS
            .into_iter()
            .filter(|filter| filter.is_supported())
        {
            for mode in [BranchMode::Encode, BranchMode::Decode] {
                for len in [1, 15, 16, 47, 5000] {
                    let source = branch_heavy_data(len);
                    let convert = |offset: usize| {
                        let mut buffer = vec![0_u8; len + 32];
                        let start = buffer.as_ptr().align_offset(16) + offset;
                        buffer[start..start + len].copy_from_slice(&source);
                        let mut converter = BranchConverter::new(filter, mode, 0x1000);
                        let processed =
                            converter.transform_in_place(&mut buffer[start..start + len]);
                        assert!(buffer[..start].iter().all(|byte| *byte == 0));
                        assert!(buffer[start + len..].iter().all(|byte| *byte == 0));
                        (processed, buffer[start..start + len].to_vec())
                    };

                    let expected = convert(0);
                    for offset in 1..16 {
                        assert_eq!(
                            convert(offset),
                            expected,
                            "{filter:?} {mode:?} {len} {offset}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unaligned_data_is_converted_as_in_xz() {
        // CRC32 of the data after encoding and after decoding with xz and `start=4096`.
        let cases = [
            (BranchFilter::X86, 0x4724_31D8, 0x90C1_E1CA),
            (BranchFilter::Arm, 0x532E_F845, 0xF7D3_9AC1),
            (BranchFilter::ArmThumb, 0xFC8D_67B3, 0x68A2_A1F2),
            (BranchFilter::Arm64, 0x755F_AF12, 0xE767_B2DD),
            (BranchFilter::PowerPc, 0xE64F_5CE1, 0x3966_5356),
            (BranchFilter::Sparc, 0x02D3_92CE, 0xF311_90A8),
            (BranchFilter::Ia64, 0x189F_A728, 0x162C_452F),
            (BranchFilter::RiscV, 0x9711_DE04, 0x0CE0_B2A6),
        ];
        let source = branch_heavy_data(5000);
        for (filter, encoded, decoded) in cases {
            if !filter.is_supported() {
                continue;
            }
            for (mode, expected) in [(BranchMode::Encode, encoded), (BranchMode::Decode, decoded)] {
                let mut buffer = vec![0_u8; source.len() + 16];
                let start = buffer.as_ptr().align_offset(16) + 1;
                let data = &mut buffer[start..start + source.len()];
                data.copy_from_slice(&source);
                BranchConverter::new(filter, mode, 0x1000).transform_in_place(data);
                assert_eq!(crate::crc32(data), expected, "{filter:?} {mode:?}");
            }
        }
    }

    #[test]
    fn try_new_accepts_only_supported_filters() {
        for filter in ALL_BRANCH_FILTERS {
            let converter = BranchConverter::try_new(filter, BranchMode::Decode, 0);
            if filter.is_supported() {
                converter.unwrap().transform_in_place(&mut [0_u8; 32]);
            } else {
                assert!(matches!(converter, Err(Error::UnsupportedFeature(_))));
            }
        }

        let version = crate::sdk_version();
        assert_eq!(
            BranchFilter::Arm64.is_supported(),
            matches!(version, "23.01" | "26.00")
        );
        assert_eq!(BranchFilter::RiscV.is_supported(), version == "26.00");
    }

    #[test]
    fn try_new_accepts_only_aligned_addresses() {
        for filter in ALL_BRANCH_FILTERS {
            let alignment = match filter {
                BranchFilter::X86 => 1,
                BranchFilter::ArmThumb | BranchFilter::RiscV => 2,
                BranchFilter::Ia64 => 16,
                _ => 4,
            };
            for start_pc in (0..=32).chain([u32::MAX - 15, u32::MAX]) {
                for mode in [BranchMode::Encode, BranchMode::Decode] {
                    let result = BranchConverter::try_new(filter, mode, start_pc);
                    if !filter.is_supported() {
                        assert!(matches!(result, Err(Error::UnsupportedFeature(_))));
                    } else if start_pc % alignment == 0 {
                        assert_eq!(result, Ok(BranchConverter::new(filter, mode, start_pc)));
                    } else {
                        assert!(
                            matches!(&result, Err(Error::InvalidOption { .. })),
                            "{filter:?} {start_pc}: {result:?}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
    #[test]
    #[should_panic(expected = "ARM64 branch filters require sdk-23-01 or newer")]
    fn arm64_filter_reports_unsupported_sdk() {
        let mut converter = BranchConverter::new(BranchFilter::Arm64, BranchMode::Encode, 0);
        let mut data = [0_u8; 4];
        converter.transform_in_place(&mut data);
    }

    #[cfg(any(
        feature = "sdk-9-20",
        feature = "sdk-16-04",
        feature = "sdk-19-00",
        feature = "sdk-23-01"
    ))]
    #[test]
    #[should_panic(expected = "RISC-V branch filters require sdk-26-00 or newer")]
    fn riscv_filter_reports_unsupported_sdk() {
        let mut converter = BranchConverter::new(BranchFilter::RiscV, BranchMode::Encode, 0);
        let mut data = [0_u8; 8];
        converter.transform_in_place(&mut data);
    }
}
