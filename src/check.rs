//! Integrity checks of the `.xz` format, which decoders of the other formats also report.

/// Largest check ID that fits in the stream flags.
pub const MAX_CHECK_ID: u8 = 15;

/// Integrity check of an `.xz` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// No check.
    None,
    /// CRC32.
    Crc32,
    /// CRC64.
    Crc64,
    /// SHA-256.
    Sha256,
}

impl Check {
    /// Returns the check ID that the `.xz` format uses for this check.
    pub fn id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Crc32 => 1,
            Self::Crc64 => 4,
            Self::Sha256 => 10,
        }
    }

    /// Returns the check with this ID, or `None` for the reserved IDs, which the crate cannot verify.
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::None),
            1 => Some(Self::Crc32),
            4 => Some(Self::Crc64),
            10 => Some(Self::Sha256),
            _ => None,
        }
    }

    /// Returns the size in bytes of the check with this ID at the end of every block, also for the
    /// reserved IDs, or `None` for an ID of more than 15.
    pub fn size_from_id(id: u8) -> Option<usize> {
        (id <= MAX_CHECK_ID).then(|| check_size(id))
    }
}

/// Returns the size of the check with this ID, which may be a reserved one.
pub fn check_size(id: u8) -> usize {
    match id {
        0 => 0,
        1..=3 => 4,
        4..=6 => 8,
        7..=9 => 16,
        10..=12 => 32,
        _ => 64,
    }
}
