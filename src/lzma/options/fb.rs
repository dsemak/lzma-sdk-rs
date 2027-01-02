//! The `fb` option: number of fast bytes.

use crate::error::{invalid_option, Error};

const MIN_FAST_BYTES: u32 = 5;
const MAX_FAST_BYTES: u32 = 273;
const DEFAULT_FAST_BYTES: u32 = 64;

/// Number of fast bytes (`fb`), from 5 to 273. The default is 64.
///
/// This is the nice length of liblzma. When the match finder finds a match of at least this length,
/// the encoder takes it and does not look for a better one. Higher values usually make the output
/// smaller and the encoder slower.
///
/// liblzma also accepts 2 to 4. The SDK would use 5 for them, so they are an error here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FastBytes(u32);

impl FastBytes {
    /// Smallest value.
    pub const MIN: Self = Self(MIN_FAST_BYTES);
    /// Largest value.
    pub const MAX: Self = Self(MAX_FAST_BYTES);
    /// Default value.
    pub const DEFAULT: Self = Self(DEFAULT_FAST_BYTES);

    /// Creates the option.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `value` is not in the range of the type.
    pub fn new(value: u32) -> Result<Self, Error> {
        if (MIN_FAST_BYTES..=MAX_FAST_BYTES).contains(&value) {
            Ok(Self(value))
        } else {
            Err(invalid_option(
                "fast_bytes".into(),
                format!("expected a value in {MIN_FAST_BYTES}..={MAX_FAST_BYTES}"),
            ))
        }
    }

    /// Returns the number.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<FastBytes> for i32 {
    fn from(value: FastBytes) -> Self {
        // The value is at most 273.
        i32::try_from(value.0).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::FastBytes;

    #[test]
    fn validates_supported_range() {
        assert_eq!(FastBytes::MIN.get(), 5);
        assert_eq!(FastBytes::DEFAULT.get(), 64);
        assert_eq!(FastBytes::MAX.get(), 273);
        assert_eq!(FastBytes::new(5).unwrap(), FastBytes::MIN);
        assert_eq!(FastBytes::new(64).unwrap(), FastBytes::DEFAULT);
        assert_eq!(FastBytes::new(273).unwrap(), FastBytes::MAX);
        assert!(FastBytes::new(4).is_err());
        assert!(FastBytes::new(274).is_err());
    }
}
