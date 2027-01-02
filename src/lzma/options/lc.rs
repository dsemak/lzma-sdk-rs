//! The `lc` option: number of literal context bits.

use crate::error::{invalid_option, Error};

const MIN_LITERAL_CONTEXT_BITS: u32 = 0;
const MAX_LITERAL_CONTEXT_BITS: u32 = 8;
const DEFAULT_LITERAL_CONTEXT_BITS: u32 = 3;

/// Number of literal context bits (`lc`), from 0 to 8. The default is 3.
///
/// This is how many high bits of the previous byte select the context for the next literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiteralContextBits(u32);

impl LiteralContextBits {
    /// Smallest value.
    pub const MIN: Self = Self(MIN_LITERAL_CONTEXT_BITS);
    /// Largest value.
    pub const MAX: Self = Self(MAX_LITERAL_CONTEXT_BITS);
    /// Default value.
    pub const DEFAULT: Self = Self(DEFAULT_LITERAL_CONTEXT_BITS);

    /// Creates the option.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `value` is not in the range of the type.
    pub fn new(value: u32) -> Result<Self, Error> {
        if (MIN_LITERAL_CONTEXT_BITS..=MAX_LITERAL_CONTEXT_BITS).contains(&value) {
            Ok(Self(value))
        } else {
            Err(invalid_option(
                "lc".into(),
                format!(
                    "expected a value in {MIN_LITERAL_CONTEXT_BITS}..={MAX_LITERAL_CONTEXT_BITS}"
                ),
            ))
        }
    }

    /// Returns the number.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<LiteralContextBits> for i32 {
    fn from(value: LiteralContextBits) -> Self {
        // The value is at most 8.
        i32::try_from(value.0).unwrap()
    }
}

impl From<LiteralContextBits> for u8 {
    fn from(value: LiteralContextBits) -> Self {
        // The value is at most 8.
        u8::try_from(value.0).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::LiteralContextBits;

    #[test]
    fn validates_supported_range() {
        assert_eq!(LiteralContextBits::MIN.get(), 0);
        assert_eq!(LiteralContextBits::DEFAULT.get(), 3);
        assert_eq!(LiteralContextBits::MAX.get(), 8);
        assert_eq!(LiteralContextBits::new(0).unwrap(), LiteralContextBits::MIN);
        assert_eq!(
            LiteralContextBits::new(3).unwrap(),
            LiteralContextBits::DEFAULT
        );
        assert_eq!(LiteralContextBits::new(8).unwrap(), LiteralContextBits::MAX);
        assert!(LiteralContextBits::new(9).is_err());
    }
}
