//! The integrity check at the end of a block.

use crate::check::Check;
use crate::checksum::{Crc32, Crc64, Sha256};
use crate::error::Result;
use crate::sdk::OutputQueue;

/// Computes the check of a block.
pub(super) enum BlockCheck {
    None,
    Crc32(Crc32),
    Crc64(Crc64),
    Sha256(Sha256),
}

impl BlockCheck {
    pub(super) fn new(check: Check) -> Self {
        match check {
            Check::None => Self::None,
            Check::Crc32 => Self::Crc32(Crc32::new()),
            Check::Crc64 => Self::Crc64(Crc64::new()),
            Check::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            Self::None => {}
            Self::Crc32(hasher) => hasher.update(data),
            Self::Crc64(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
        }
    }

    /// Whether `stored` is the check of the data. [`Self::None`] accepts everything.
    pub(super) fn matches(self, stored: &[u8]) -> bool {
        match self {
            Self::None => true,
            Self::Crc32(hasher) => stored == hasher.finish().to_le_bytes(),
            Self::Crc64(hasher) => stored == hasher.finish().to_le_bytes(),
            Self::Sha256(hasher) => stored == hasher.finish(),
        }
    }

    /// Writes the check and returns its size.
    pub(super) fn write(self, output: &mut OutputQueue) -> Result<u64> {
        match self {
            Self::None => Ok(0),
            Self::Crc32(hasher) => push_check(output, &hasher.finish().to_le_bytes()),
            Self::Crc64(hasher) => push_check(output, &hasher.finish().to_le_bytes()),
            Self::Sha256(hasher) => push_check(output, &hasher.finish()),
        }
    }
}

fn push_check(output: &mut OutputQueue, check: &[u8]) -> Result<u64> {
    output.push(check)?;
    Ok(check.len() as u64)
}
