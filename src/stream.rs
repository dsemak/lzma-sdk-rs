//! [`Stream`], which creates the encoders and decoders of all formats.

use crate::error::Result;
use crate::{
    AloneDecoder, AloneEncoder, AutoDecoder, Decoder, DecoderOptions, Encoder, FileInfoDecoder,
    IndexDecoder, LzipDecoder, Lzma2Decoder, Lzma2Encoder, Lzma2Options, Lzma2Property,
    LzmaOptions, LzmaProps, RawDecoder, RawEncoder, ThreadedDecoder, ThreadedDecoderOptions,
    ThreadedEncoder, ThreadedOptions, XzOptions,
};

/// Creates the encoders and decoders of all formats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stream;

impl Stream {
    /// Creates a `Stream`, which has no state.
    pub fn new() -> Self {
        Self
    }

    /// Creates a new raw `LZMA` encoder. Fails if the options are not valid or there is not enough
    /// memory.
    pub fn raw_encoder(self, options: LzmaOptions) -> Result<RawEncoder> {
        let _ = self;
        RawEncoder::new(options)
    }

    /// Creates a new `LZMA2` encoder. Fails if the options are not valid or there is not enough
    /// memory.
    pub fn lzma2_encoder(self, options: Lzma2Options) -> Result<Lzma2Encoder> {
        let _ = self;
        Lzma2Encoder::new(options)
    }

    /// Creates a new `XZ` encoder. Fails if the options are not valid or there is not enough memory.
    pub fn encoder(self, options: XzOptions) -> Result<Encoder> {
        let _ = self;
        Encoder::new(options)
    }

    /// Creates a new `XZ` encoder that uses several threads. Fails if the options are not valid or do
    /// not fit in the memory limit.
    pub fn threaded_encoder(self, options: ThreadedOptions) -> Result<ThreadedEncoder> {
        let _ = self;
        ThreadedEncoder::new(options)
    }

    /// Creates a new raw `LZMA` decoder from typed properties.
    pub fn raw_decoder(self, props: &LzmaProps) -> Result<RawDecoder> {
        let _ = self;
        RawDecoder::new(props)
    }

    /// Creates a new `LZMA2` decoder.
    pub fn lzma2_decoder(self, property: Lzma2Property) -> Result<Lzma2Decoder> {
        let _ = self;
        Lzma2Decoder::new(property)
    }

    /// Creates a new `XZ` decoder.
    pub fn decoder(self) -> Result<Decoder> {
        let _ = self;
        Decoder::new()
    }

    /// Creates a new `XZ` decoder with a memory limit or other options.
    pub fn decoder_with_options(self, options: DecoderOptions) -> Result<Decoder> {
        let _ = self;
        Decoder::with_options(options)
    }

    /// Creates a new `XZ` decoder that uses several threads.
    pub fn threaded_decoder(self, options: ThreadedDecoderOptions) -> Result<ThreadedDecoder> {
        let _ = self;
        ThreadedDecoder::new(options)
    }

    /// Creates a new decoder of the indexes in an `.xz` file of `file_size` bytes. A memory limit of
    /// `u64::MAX` means no limit.
    pub fn file_info_decoder(self, file_size: u64, memory_limit: u64) -> FileInfoDecoder {
        let _ = self;
        FileInfoDecoder::new(file_size, memory_limit)
    }

    /// Creates a new decoder of the index of one `XZ` stream. A memory limit of `u64::MAX` means no
    /// limit.
    pub fn index_decoder(self, memory_limit: u64) -> IndexDecoder {
        let _ = self;
        IndexDecoder::new(memory_limit)
    }

    /// Creates a new `.lzma` encoder. Fails if the options are not valid or there is not enough
    /// memory.
    pub fn alone_encoder(self, options: LzmaOptions) -> Result<AloneEncoder> {
        let _ = self;
        AloneEncoder::new(options)
    }

    /// Creates a new `.lzma` decoder.
    pub fn alone_decoder(self) -> Result<AloneDecoder> {
        let _ = self;
        AloneDecoder::new()
    }

    /// Creates a new `.lzma` decoder with a memory limit in bytes.
    pub fn alone_decoder_with_memory_limit(self, limit: u64) -> Result<AloneDecoder> {
        let _ = self;
        AloneDecoder::with_memory_limit(limit)
    }

    /// Creates a new `.lzma` decoder with a memory limit in bytes that refuses files with a sum of `lc`
    /// and `lp` of more than 4.
    pub fn alone_decoder_with_lc_lp_check(self, limit: u64) -> Result<AloneDecoder> {
        let _ = self;
        AloneDecoder::with_lc_lp_check(limit)
    }

    /// Creates a new `.lz` decoder.
    pub fn lzip_decoder(self) -> Result<LzipDecoder> {
        let _ = self;
        LzipDecoder::new()
    }

    /// Creates a new `.lz` decoder with a memory limit or other options.
    pub fn lzip_decoder_with_options(self, options: DecoderOptions) -> Result<LzipDecoder> {
        let _ = self;
        LzipDecoder::with_options(options)
    }

    /// Creates a new decoder that detects if a file is an `.xz`, `.lz` or `.lzma` file.
    pub fn auto_decoder(self) -> Result<AutoDecoder> {
        let _ = self;
        AutoDecoder::new()
    }

    /// Creates a new decoder that detects the format, with a memory limit or other options.
    pub fn auto_decoder_with_options(self, options: DecoderOptions) -> Result<AutoDecoder> {
        let _ = self;
        AutoDecoder::with_options(options)
    }
}
