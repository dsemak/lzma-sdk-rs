//! Typed representation of the raw 5-byte `LZMA` properties header.
//!
//! This header is used for encoding and decoding low-level `LZMA` streams.
//! It consists of the literal context bits (lc), literal position bits (lp),
//! position bits (pb), and dictionary size, following the 7z/LZMA SDK layout.

use std::mem::MaybeUninit;

use crate::error::{invalid_option, map_status, Error};
use crate::lzma::options::{LiteralContextBits, LiteralPosBits, PosBits, MIN_DICT_SIZE};

/// Number of bytes in the encoded raw-LZMA properties header.
pub const LZMA_PROPS_SIZE: usize = lzma_sdk_c_sys::LZMA_PROPS_SIZE as usize;

/// Typed representation of the five-byte raw `LZMA` properties blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Props {
    lc: LiteralContextBits,
    lp: LiteralPosBits,
    pb: PosBits,
    dict_size: u32,
}

impl Props {
    /// Creates a typed raw `LZMA` properties value.
    ///
    /// # Arguments
    ///
    /// * `lc` - The literal context bits.
    /// * `lp` - The literal position bits.
    /// * `pb` - The position bits.
    /// * `dict_size` - The dictionary size.
    ///
    /// # Returns
    ///
    /// A [`Result`] containing the [`Props`] or an [`Error`](crate::error::Error)
    /// if the dictionary size is smaller than `MIN_DICT_SIZE`.
    ///
    /// # Errors
    ///
    /// Returns an error if the dictionary size is smaller than `MIN_DICT_SIZE`.
    pub fn new(
        lc: LiteralContextBits,
        lp: LiteralPosBits,
        pb: PosBits,
        dict_size: u32,
    ) -> Result<Self, Error> {
        if dict_size < MIN_DICT_SIZE {
            return Err(invalid_option(
                "dict_size".into(),
                format!("expected at least {} bytes", MIN_DICT_SIZE),
            ));
        }
        Ok(Self {
            lc,
            lp,
            pb,
            dict_size,
        })
    }

    /// Decodes the five-byte raw property block produced by the SDK.
    ///
    /// A dictionary size below 4 KiB is returned as 4 KiB. The stored size is in the last four bytes of
    /// `encoded`, in little endian.
    ///
    /// # Arguments
    ///
    /// * `encoded` - The five-byte raw `LZMA` properties block to decode.
    ///
    /// # Returns
    ///
    /// A [`Result`] containing the decoded properties or an [`Error`](crate::error::Error)
    /// if the encoded properties are not a valid raw `LZMA` properties block.
    ///
    /// # Errors
    ///
    /// Returns an error if the encoded properties are not a valid raw `LZMA` properties block.
    pub fn decode(encoded: &[u8; LZMA_PROPS_SIZE]) -> Result<Self, Error> {
        let mut props = MaybeUninit::<lzma_sdk_c_sys::CLzmaProps>::zeroed();

        // SAFETY: `props` points to uninitialized storage for `CProps`, and `encoded`
        // is a valid 5-byte property payload required by the SDK.
        let code = unsafe {
            let encoded_len = u32::try_from(encoded.len()).map_err(|_| Error::SizeOverflow)?;
            lzma_sdk_c_sys::LzmaProps_Decode(props.as_mut_ptr(), encoded.as_ptr(), encoded_len)
        };

        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }

        // SAFETY: `LzmaProps_Decode` returned `SZ_OK`, so `props` was fully initialized.
        let props = unsafe { props.assume_init() };
        Self::new(
            LiteralContextBits::new(widen(props.lc))?,
            LiteralPosBits::new(widen(props.lp))?,
            PosBits::new(widen(props.pb))?,
            props.dicSize,
        )
    }

    /// Encodes the typed properties into the five-byte raw SDK representation.
    pub fn encode(self) -> [u8; LZMA_PROPS_SIZE] {
        let first = (u8::from(self.pb) * 5 + u8::from(self.lp)) * 9 + u8::from(self.lc);
        let mut encoded = [0_u8; LZMA_PROPS_SIZE];
        encoded[0] = first;
        encoded[1..].copy_from_slice(&self.dict_size.to_le_bytes());
        encoded
    }

    /// Returns the literal context bits (`lc`) stored in the header.
    pub fn lc(self) -> LiteralContextBits {
        self.lc
    }

    /// Returns the literal position bits (`lp`) stored in the header.
    pub fn lp(self) -> LiteralPosBits {
        self.lp
    }

    /// Returns the position bits (`pb`) stored in the header.
    pub fn pb(self) -> PosBits {
        self.pb
    }

    /// Returns the dictionary size in bytes, which is at least 4 KiB. [`Self::decode`] raises smaller
    /// sizes to 4 KiB.
    pub fn dict_size(self) -> u32 {
        self.dict_size
    }
}

/// Rounds `size` up to 2^n or 2^n + 2^(n-1), or to `u32::MAX` if there is no such number.
/// The property byte of `LZMA2` can only have these sizes, and `xz` refuses other sizes in the header of
/// a `.lzma` file.
pub(crate) fn round_dict_size(size: u32) -> u32 {
    if size.is_power_of_two() {
        return size;
    }
    let Some(power) = size.checked_next_power_of_two() else {
        // The largest sum is 2^31 + 2^30.
        return if size <= 3 << 30 { 3 << 30 } else { u32::MAX };
    };
    let sum = power / 4 * 3;
    if size <= sum {
        sum
    } else {
        power
    }
}

/// Converts a raw property field to `u32`.
///
/// `lc`, `lp` and `pb` are `unsigned` in SDK 9.20 and 16.04 and `Byte` in later versions.
fn widen(value: impl Into<u32>) -> u32 {
    value.into()
}

#[cfg(test)]
mod tests {
    use crate::lzma::options::{LiteralContextBits, LiteralPosBits, PosBits, MIN_DICT_SIZE};

    use super::{round_dict_size, Props, LZMA_PROPS_SIZE};

    #[test]
    fn getters_expose_components_used_for_encoding() {
        let props = Props::new(
            LiteralContextBits::new(3).unwrap(),
            LiteralPosBits::new(1).unwrap(),
            PosBits::new(2).unwrap(),
            1 << 20,
        )
        .unwrap();

        assert_eq!(props.lc(), LiteralContextBits::new(3).unwrap());
        assert_eq!(props.lp(), LiteralPosBits::new(1).unwrap());
        assert_eq!(props.pb(), PosBits::new(2).unwrap());
        assert_eq!(props.dict_size(), 1 << 20);
        assert_eq!(props.encode().len(), LZMA_PROPS_SIZE);
    }

    #[test]
    fn encode_and_decode_round_trip() {
        let props = Props::new(
            LiteralContextBits::new(4).unwrap(),
            LiteralPosBits::new(0).unwrap(),
            PosBits::new(2).unwrap(),
            1 << 19,
        )
        .unwrap();

        let encoded = props.encode();
        let decoded = Props::decode(&encoded).unwrap();

        assert_eq!(decoded, props);
    }

    #[test]
    fn decode_reads_each_component() {
        // (pb * 5 + lp) * 9 + lc, then the dictionary size in little endian.
        let decoded = Props::decode(&[(2 * 5 + 1) * 9 + 3, 0, 0, 0x10, 0]).unwrap();

        assert_eq!(decoded.lc(), LiteralContextBits::new(3).unwrap());
        assert_eq!(decoded.lp(), LiteralPosBits::new(1).unwrap());
        assert_eq!(decoded.pb(), PosBits::new(2).unwrap());
        assert_eq!(decoded.dict_size(), 1 << 20);
    }

    #[test]
    fn decode_raises_small_dictionary_sizes() {
        for (size, expected) in [
            (0, 4096),
            (1000, 4096),
            (4095, 4096),
            (4096, 4096),
            (4097, 4097),
        ] {
            let [a, b, c, d] = u32::to_le_bytes(size);
            let decoded = Props::decode(&[0x5d, a, b, c, d]).unwrap();
            assert_eq!(decoded.dict_size(), expected, "{size}");
        }
    }

    #[test]
    fn rejects_dictionary_sizes_smaller_than_minimum() {
        let result = Props::new(
            LiteralContextBits::DEFAULT,
            LiteralPosBits::DEFAULT,
            PosBits::DEFAULT,
            MIN_DICT_SIZE - 1,
        );

        assert!(result.is_err());
    }

    #[test]
    fn rejects_invalid_encoded_properties() {
        let encoded = [225, 0, 0, 0, 0];

        assert!(Props::decode(&encoded).is_err());
    }

    #[test]
    fn dictionary_sizes_are_rounded_up() {
        const MIB: u32 = 1 << 20;
        for (size, expected) in [
            (1 << 12, 1 << 12),
            ((1 << 12) + 1, 3 << 11),
            (3 << 11, 3 << 11),
            ((3 << 11) + 1, 1 << 13),
            (5 * MIB, 6 * MIB),
            (7 * MIB, 8 * MIB),
            ((1 << 31) + 1, 3 << 30),
            (3 << 30, 3 << 30),
            ((3 << 30) + 1, u32::MAX),
        ] {
            assert_eq!(round_dict_size(size), expected, "{size}");
        }
    }
}
