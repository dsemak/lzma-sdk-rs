//! The presets of `xz`: a level and whether it is extreme.

use crate::error::{invalid_option, Error};

/// A preset of the `xz` tool: a level from 0 to 9, which can be extreme like `xz -9e`.
///
/// [`LzmaOptions::from_preset`](crate::LzmaOptions::from_preset) lists the values of the presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    level: u32,
    is_extreme: bool,
}

impl Preset {
    /// Largest level.
    pub const MAX_LEVEL: u32 = 9;
    /// The default of `xz`, which is level 6.
    pub const DEFAULT: Self = Self {
        level: 6,
        is_extreme: false,
    };

    /// Creates the preset of a level.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `level` is larger than [`Self::MAX_LEVEL`].
    pub fn new(level: u32) -> Result<Self, Error> {
        if level > Self::MAX_LEVEL {
            return Err(invalid_option(
                "level".into(),
                format!("expected a value in 0..={}", Self::MAX_LEVEL),
            ));
        }
        Ok(Self {
            level,
            is_extreme: false,
        })
    }

    /// Sets whether the encoder tries harder to make the output small. This takes more time, but
    /// the decoder needs the same memory.
    pub fn with_extreme(mut self, is_extreme: bool) -> Self {
        self.is_extreme = is_extreme;
        self
    }

    /// Returns the level.
    pub fn level(self) -> u32 {
        self.level
    }

    /// Returns whether the preset is extreme.
    pub fn is_extreme(self) -> bool {
        self.is_extreme
    }
}

#[cfg(test)]
mod tests {
    use super::Preset;

    #[test]
    fn validates_the_level() {
        assert_eq!(Preset::new(6).unwrap(), Preset::DEFAULT);
        assert_eq!(Preset::new(9).unwrap().level(), 9);
        assert!(Preset::new(10).is_err());
    }

    #[test]
    fn extreme_can_be_turned_on_and_off() {
        let preset = Preset::new(3).unwrap().with_extreme(true);
        assert!(preset.is_extreme());
        assert_eq!(preset.level(), 3);
        assert_eq!(preset.with_extreme(false), Preset::new(3).unwrap());
    }
}
