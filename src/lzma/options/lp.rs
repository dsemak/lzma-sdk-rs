//! The `lp` option: number of literal position bits.

use crate::error::{invalid_option, Error};

const MIN_LITERAL_POSITION_BITS: u32 = 0;
const MAX_LITERAL_POSITION_BITS: u32 = 4;
const DEFAULT_LITERAL_POSITION_BITS: u32 = 0;

/// Number of literal position bits (`lp`), from 0 to 4. The default is 0.
///
/// Higher values can help with periodic patterns that are aligned to certain positions, but can
/// need more memory and make encoding and decoding slower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiteralPosBits(u32);

impl LiteralPosBits {
    /// Smallest value.
    pub const MIN: Self = Self(MIN_LITERAL_POSITION_BITS);
    /// Largest value.
    pub const MAX: Self = Self(MAX_LITERAL_POSITION_BITS);
    /// Default value.
    pub const DEFAULT: Self = Self(DEFAULT_LITERAL_POSITION_BITS);

    /// Creates the option.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `value` is not in the range of the type.
    pub fn new(value: u32) -> Result<Self, Error> {
        if (MIN_LITERAL_POSITION_BITS..=MAX_LITERAL_POSITION_BITS).contains(&value) {
            Ok(Self(value))
        } else {
            Err(invalid_option(
                "lp".into(),
                format!(
                    "expected a value in {MIN_LITERAL_POSITION_BITS}..={MAX_LITERAL_POSITION_BITS}"
                ),
            ))
        }
    }

    /// Returns the number.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<LiteralPosBits> for i32 {
    fn from(value: LiteralPosBits) -> Self {
        // The value is at most 4.
        i32::try_from(value.0).unwrap()
    }
}

impl From<LiteralPosBits> for u8 {
    fn from(value: LiteralPosBits) -> Self {
        // The value is at most 4.
        u8::try_from(value.0).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::LiteralPosBits;

    #[test]
    fn validates_supported_range() {
        assert_eq!(LiteralPosBits::MIN.get(), 0);
        assert_eq!(LiteralPosBits::DEFAULT.get(), 0);
        assert_eq!(LiteralPosBits::MAX.get(), 4);
        assert_eq!(LiteralPosBits::new(0).unwrap(), LiteralPosBits::MIN);
        assert_eq!(LiteralPosBits::new(4).unwrap(), LiteralPosBits::MAX);
        assert!(LiteralPosBits::new(5).is_err());
    }
}
