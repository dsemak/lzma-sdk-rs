//! Encoder and decoder of legacy `.lzma` (`LZMA_Alone`) files.

mod decoder;
mod encoder;

pub use decoder::Decoder;
pub use encoder::Encoder;

/// Size of the header of a `.lzma` file in bytes.
pub const LZMA_ALONE_HEADER_SIZE: usize = 1 + 4 + 8;

const UNKNOWN_UNCOMPRESSED_SIZE: u64 = u64::MAX;

#[cfg(test)]
mod tests;
