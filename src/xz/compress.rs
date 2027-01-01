//! Compression of data in memory to an `.xz` stream.

use crate::error::{Error, Result};
use crate::{LzmaAction, XzOptions};

use super::encoder::Encoder;

/// Output of an `XZ` encode operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedData {
    /// Number of bytes in the original uncompressed payload.
    pub uncompressed_len: usize,
    /// Encoded `XZ` payload bytes.
    pub compressed: Vec<u8>,
}

/// Compresses a slice of raw input data to a complete `.xz` stream.
///
/// # Arguments
///
/// * `input` - The raw data to be compressed.
/// * `options` - Compression settings to use.
///
/// # Errors
///
/// Returns the errors of [`Encoder::new`], or [`Error::Mem`] if there is not enough memory for the
/// output.
pub fn compress(input: &[u8], options: &XzOptions) -> Result<CompressedData> {
    let mut encoder = Encoder::new(options.clone())?;
    let mut compressed = Vec::new();
    let mut buffer = [0_u8; 1 << 14];
    let mut rest = input;

    while !encoder.is_finished() {
        let (consumed, written) = encoder.process(rest, &mut buffer, LzmaAction::Finish)?;
        rest = &rest[consumed..];
        compressed.try_reserve(written).map_err(|_| Error::Mem)?;
        compressed.extend_from_slice(&buffer[..written]);
    }

    Ok(CompressedData {
        uncompressed_len: input.len(),
        compressed,
    })
}
