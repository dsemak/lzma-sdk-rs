//! Standalone pre/post-processing filters for executable code and data transformations.
//!
//! This module provides building blocks for in-place code and binary data transformation,
//! including support for stateful branch conversion (for various CPU architectures) and
//! delta filters (typically used for compressing image or other structured data).

use crate::error::{invalid_option, Error, Result};

const ARM64_UNSUPPORTED: &str = "ARM64 branch filters require sdk-23-01 or newer";
const RISCV_UNSUPPORTED: &str = "RISC-V branch filters require sdk-26-00 or newer";

/// BranchMode indicates whether an associated branch conversion filter transforms code for compression
/// (Encode) or restores it after decompression (Decode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMode {
    /// Transform executable code before compression or storage to improve compressibility.
    Encode,

    /// Restore the original executable code after decompression or retrieval.
    Decode,
}

/// BranchFilter denotes the specific family of executable code (CPU ISA) for which branch
/// conversion should be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchFilter {
    /// x86 and x86_64 instruction set (Intel/AMD/compatible CPUs)
    X86,
    /// ARM 32-bit mode (A32)
    Arm,
    /// ARM Thumb mode (T16/T32)
    ArmThumb,
    /// 64-bit ARM architecture (AArch64)
    Arm64,
    /// PowerPC family (PPC32/PPC64)
    PowerPc,
    /// SPARC instruction set
    Sparc,
    /// IA-64 (Intel Itanium)
    Ia64,
    /// RISC-V instruction set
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

    /// Returns the filter ID of the `.xz` format.
    pub(crate) fn id(self) -> u8 {
        match self {
            Self::Delta { .. } => 3,
            Self::Branch { filter, .. } => match filter {
                BranchFilter::X86 => 4,
                BranchFilter::PowerPc => 5,
                BranchFilter::Ia64 => 6,
                BranchFilter::Arm => 7,
                BranchFilter::ArmThumb => 8,
                BranchFilter::Sparc => 9,
                BranchFilter::Arm64 => 10,
                BranchFilter::RiscV => 11,
            },
        }
    }

    /// Reads a filter of the `.xz` format. The caller must still use [`Self::check`].
    ///
    /// Fails with [`Error::Unsupported`] if the ID is not known or the properties have a wrong size.
    pub(crate) fn from_properties(id: u64, properties: &[u8]) -> Result<Self> {
        let filter = match id {
            3 => {
                let &[distance] = properties else {
                    return Err(Error::Unsupported);
                };
                let distance = u32::from(distance) + 1;
                return Ok(Self::Delta { distance });
            }
            4 => BranchFilter::X86,
            5 => BranchFilter::PowerPc,
            6 => BranchFilter::Ia64,
            7 => BranchFilter::Arm,
            8 => BranchFilter::ArmThumb,
            9 => BranchFilter::Sparc,
            10 => BranchFilter::Arm64,
            11 => BranchFilter::RiscV,
            _ => return Err(Error::Unsupported),
        };
        let start_offset = match *properties {
            [] => 0,
            [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
            _ => return Err(Error::Unsupported),
        };
        Ok(Self::Branch {
            filter,
            start_offset,
        })
    }

    /// Returns the filter properties of the `.xz` format. The filter must be valid.
    pub(crate) fn properties(self) -> Vec<u8> {
        match self {
            Self::Delta { distance } => vec![(distance - 1) as u8],
            Self::Branch {
                start_offset: 0, ..
            } => Vec::new(),
            Self::Branch { start_offset, .. } => start_offset.to_le_bytes().to_vec(),
        }
    }
}

/// BranchConverter implements a stateful, incremental branch instruction code transformer for
/// various architectures. Used for branch conversion filters that operate in-place on byte buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchConverter {
    /// The target CPU instruction set architecture for branch conversion.
    filter: BranchFilter,
    /// The direction of transformation.
    mode: BranchMode,
    /// Virtual program counter at the start of this chunk.
    pc: u32,
    /// x86 branch converter internal state (ignored for non-x86).
    x86_state: u32,
}

impl BranchConverter {
    /// Construct a new [`BranchConverter`] for the provided architecture, conversion direction,
    /// and starting virtual address.
    ///
    /// This does not check that the SDK has the filter: with an unsupported one,
    /// [`Self::transform_in_place`] panics. Use [`Self::try_new`] if the filter comes from
    /// untrusted data.
    ///
    /// `start_pc` must be a multiple of 16 for IA-64, of 4 for ARM, ARM64, PowerPC and SPARC, and of 2
    /// for ARM Thumb and RISC-V. This is not checked here. With another value, decoding may not restore
    /// the data.
    ///
    /// # Arguments
    ///
    /// * `filter` - The desired CPU ISA transformation (see [`BranchFilter`]).
    /// * `mode` - Conversion direction: encode or decode (see [`BranchMode`]).
    /// * `start_pc` - Virtual instruction pointer to use as the base for code relative offsets.
    ///
    /// # Returns
    /// A new `BranchConverter` with clean internal state, ready for use.
    pub fn new(filter: BranchFilter, mode: BranchMode, start_pc: u32) -> Self {
        Self {
            filter,
            mode,
            pc: start_pc,
            x86_state: 0,
        }
    }

    /// Construct a new [`BranchConverter`], checking `start_pc` and that the selected SDK version has the
    /// filter.
    ///
    /// # Arguments
    ///
    /// * `filter` - The desired CPU ISA transformation (see [`BranchFilter`]).
    /// * `mode` - Conversion direction: encode or decode (see [`BranchMode`]).
    /// * `start_pc` - Virtual instruction pointer to use as the base for code relative offsets.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if [`BranchFilter::is_supported`] is `false`, or
    /// [`Error::InvalidOption`] if `start_pc` is not a multiple of the number that [`Self::new`] names
    /// for the filter.
    pub fn try_new(filter: BranchFilter, mode: BranchMode, start_pc: u32) -> Result<Self> {
        if let Some(message) = filter.unsupported_message() {
            return Err(Error::UnsupportedFeature(message.to_string()));
        }
        check_alignment(filter, "start_pc", start_pc)?;
        Ok(Self::new(filter, mode, start_pc))
    }

    /// Reset the converter's internal state and program counter to the beginning of a new stream or chunk.
    ///
    /// `start_pc` must be a multiple of 16 for IA-64, of 4 for ARM, ARM64, PowerPC and SPARC, and of 2
    /// for ARM Thumb and RISC-V. This is not checked here. With another value, decoding may not restore
    /// the data.
    ///
    /// # Arguments
    ///
    /// * `start_pc` - The instruction pointer to use as a new base for future conversions.
    pub fn reset(&mut self, start_pc: u32) {
        self.pc = start_pc;
        self.x86_state = 0;
    }

    /// Perform in-place branch transformation on a buffer slice using the current state of the converter,
    /// updating the internal instruction pointer as appropriate.
    ///
    /// With `sdk-23-01` and newer, all filters except x86 need aligned data: 16 bytes for IA-64, 2 for
    /// ARM Thumb and RISC-V, 4 for the others. Other data is converted through a temporary copy of the
    /// same size, so pass large unaligned buffers in smaller chunks.
    ///
    /// # Arguments
    ///
    /// * `data` - The mutable byte slice containing machine code to transform.
    ///
    /// # Returns
    ///
    /// The number of bytes processed (may be less than input length if an incomplete instruction was left at end).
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

/// Helper function to convert x86 branch instructions.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn convert_x86(data: &mut [u8], pc: u32, state: &mut u32, encode: bool) -> usize {
    unsafe {
        lzma_sdk_c_sys::x86_Convert(data.as_mut_ptr(), data.len(), pc, state, i32::from(encode))
    }
}

/// Helper function to convert x86 branch instructions.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn convert_x86(data: &mut [u8], pc: u32, state: &mut u32, encode: bool) -> usize {
    unsafe {
        let end = if encode {
            lzma_sdk_c_sys::z7_BranchConvSt_X86_Enc(data.as_mut_ptr(), data.len(), pc, state)
        } else {
            lzma_sdk_c_sys::z7_BranchConvSt_X86_Dec(data.as_mut_ptr(), data.len(), pc, state)
        };
        ptr_diff(data.as_mut_ptr(), end)
    }
}

/// Helper function to convert branch instructions for other architectures.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn convert_branch(data: &mut [u8], pc: u32, filter: BranchFilter, encode: bool) -> usize {
    let encoding = i32::from(encode);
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

/// Helper function to convert branch instructions for other architectures.
///
/// Data that is not aligned for the SDK is converted in a temporary copy.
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

/// Helper function to report unsupported branch filters.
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

/// DeltaFilter implements a general stateful delta filter for binary data, useful for
/// data that exhibits repeatable values at regular intervals (e.g., image, sound samples).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaFilter {
    /// Byte distance (delta order) for the filter, must be in 1..=256.
    distance: u32,
    /// SDK-managed running state, always 256 bytes as required by the LZMA SDK.
    state: [u8; 256],
}

impl DeltaFilter {
    /// Construct a new delta filter for the requested byte distance/order.
    ///
    /// # Arguments
    ///
    /// * `distance` - Number of bytes to look back (offset) in the delta operation.
    ///
    /// # Returns
    ///
    /// A new [`DeltaFilter`] with the requested byte distance.
    ///
    /// # Errors
    ///
    /// Returns an error if the supplied `distance` is outside the valid range.
    pub fn new(distance: u32) -> Result<Self> {
        check_distance(distance)?;

        // Pre-clear state and call SDK initializer.
        let mut filter = Self {
            distance,
            state: [0_u8; 256],
        };
        filter.reset();
        Ok(filter)
    }

    /// Reset the delta filter's internal state to its initial condition.
    /// Call this before beginning to encode/decode a new stream or after using different input.
    ///
    /// After reset, the history buffer is cleared and the filter will treat all new chunks as independent.
    pub fn reset(&mut self) {
        // SAFETY: `self.state` points to the exact 256-byte state buffer required by the SDK.
        unsafe {
            lzma_sdk_c_sys::Delta_Init(self.state.as_mut_ptr());
        }
    }

    /// Apply delta encoding on the provided data buffer, mutating the buffer in place.
    ///
    /// The encoding is cumulative and depends on the internal state, so the filter can
    /// be used with chunks split anywhere within the data stream.
    ///
    /// # Arguments
    ///
    /// * `data` - Mutable byte slice to delta-encode.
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

    /// Apply delta decoding on the provided data buffer, mutating the buffer in place.
    ///
    /// The decoding is cumulative and depends on the internal state, so the filter can
    /// handle data in multiple chunks processed in sequence.
    ///
    /// # Arguments
    ///
    /// * `data` - Mutable byte slice to delta-decode.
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

/// Calculate the offset (number of bytes) between two pointers.
///
/// Used internally to determine how many bytes were processed by the SDK's in-place
/// transform functions, which return a pointer to the position after the last processed byte.
///
/// # Safety
///
/// Both pointers must belong to the same allocated object or slice.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn ptr_diff(start: *mut u8, end: *mut u8) -> usize {
    (end as usize).saturating_sub(start as usize)
}

#[cfg(test)]
mod tests {
    use crate::encode::testing::{branch_heavy_data, ALL_BRANCH_FILTERS};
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
