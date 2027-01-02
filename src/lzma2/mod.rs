//! `LZMA2` data: options, streaming encoder and decoder, and [`compress()`] for data in memory.

mod chunk_coder;
mod compress;
mod decoder;
mod encoder;
mod options;
mod sdk_decoder;
mod sdk_encoder;
#[cfg(test)]
mod testing;

pub use options::Options as Lzma2Options;
pub use options::OptionsBuilder as Lzma2OptionsBuilder;

pub use compress::compress;
pub use compress::CompressedData as Lzma2CompressedData;

pub(crate) use encoder::check_only_lc_lp_pb_differ;
pub use encoder::Encoder as Lzma2Encoder;

pub use decoder::Decoder as Lzma2Decoder;

pub(crate) use chunk_coder::{encoder_memory, Lzma2ChunkCoder};
pub(crate) use sdk_decoder::{decoder_memory, stream_decoder_memory, SdkDecoder};
pub(crate) use sdk_encoder::{check_props, effective_dict_size};

pub use Property as Lzma2Property;

/// Largest sum of `lc` and `lp` in `LZMA2` data. `xz` has the same limit for `.lzma` files.
pub(crate) const MAX_LC_LP: u32 = 4;

/// Property byte of `LZMA2` data, which holds the dictionary size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Property(u8);

impl Property {
    /// Creates a property from its byte.
    ///
    /// Valid bytes are 0 to 40. The byte is not checked here: [`Lzma2Decoder::new`] refuses the
    /// others.
    pub fn new(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the byte.
    pub fn raw(self) -> u8 {
        self.0
    }

    /// Returns the dictionary size, or `None` if the byte is not valid.
    pub(crate) fn dict_size(self) -> Option<u32> {
        match self.0 {
            0..=39 => Some((2 | u32::from(self.0 & 1)) << (self.0 / 2 + 11)),
            40 => Some(u32::MAX),
            _ => None,
        }
    }
}
