//! Compression of data in memory to an `.xz` stream.

use crate::error::{Error, Result};
use crate::{LzmaAction, XzOptions};

use super::encoder::Encoder;

/// Output of [`compress`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedData {
    /// Size of the input in bytes.
    pub uncompressed_len: usize,
    /// The complete `.xz` stream.
    pub compressed: Vec<u8>,
}

/// Compresses data in memory to a complete `.xz` stream.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{decode_xz, text};

    #[test]
    fn compress_returns_the_payload_size() {
        let input = text(1000);
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        assert_eq!(compressed.uncompressed_len, input.len());
        assert!(decode_xz(&compressed.compressed) == input);
    }
}
