//! The `pb` option: number of position bits.

use crate::error::{invalid_option, Error};

const MIN_POSITION_BITS: u32 = 0;
const MAX_POSITION_BITS: u32 = 4;
const DEFAULT_POSITION_BITS: u32 = 2;

/// Number of position bits (`pb`), from 0 to 4. The default is 2.
///
/// Higher values can help with periodic patterns that are aligned to certain positions, but can
/// need more memory and make coding a little slower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PosBits(u32);

impl PosBits {
    /// Smallest value.
    pub const MIN: Self = Self(MIN_POSITION_BITS);
    /// Largest value.
    pub const MAX: Self = Self(MAX_POSITION_BITS);
    /// Default value.
    pub const DEFAULT: Self = Self(DEFAULT_POSITION_BITS);

    /// Creates the option.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `value` is not in the range of the type.
    pub fn new(value: u32) -> Result<Self, Error> {
        if value <= MAX_POSITION_BITS {
            Ok(Self(value))
        } else {
            Err(invalid_option(
                "pb".into(),
                format!("expected a value in {MIN_POSITION_BITS}..={MAX_POSITION_BITS}"),
            ))
        }
    }

    /// Returns the number.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<PosBits> for i32 {
    fn from(value: PosBits) -> Self {
        // The value is at most 4.
        i32::try_from(value.0).unwrap()
    }
}

impl From<PosBits> for u8 {
    fn from(value: PosBits) -> Self {
        // The value is at most 4.
        u8::try_from(value.0).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::PosBits;

    #[test]
    fn validates_supported_range() {
        assert_eq!(PosBits::MIN.get(), 0);
        assert_eq!(PosBits::DEFAULT.get(), 2);
        assert_eq!(PosBits::MAX.get(), 4);
        assert_eq!(PosBits::new(0).unwrap(), PosBits::MIN);
        assert_eq!(PosBits::new(2).unwrap(), PosBits::DEFAULT);
        assert_eq!(PosBits::new(4).unwrap(), PosBits::MAX);
        assert!(PosBits::new(5).is_err());
    }
}
