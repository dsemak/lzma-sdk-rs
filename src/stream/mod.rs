//! [`Stream`], which creates the encoders and decoders of all formats.

mod ffi;
#[cfg(not(feature = "sdk-9-20"))]
mod look;
mod queue;

use crate::error::Result;
use crate::{
    AloneDecoder, AloneEncoder, AutoDecoder, Decoder, DecoderOptions, Encoder, FileInfoDecoder,
    IndexDecoder, LzipDecoder, Lzma2Decoder, Lzma2Encoder, Lzma2Options, Lzma2Property,
    LzmaOptions, LzmaProps, RawDecoder, RawEncoder, ThreadedDecoder, ThreadedDecoderOptions,
    ThreadedEncoder, ThreadedOptions, XzOptions,
};

#[cfg(any(test, feature = "sdk-9-20", feature = "sdk-16-04"))]
pub(crate) use ffi::SliceInStream;
pub(crate) use ffi::VecOutStream;
#[cfg(not(feature = "sdk-9-20"))]
pub(crate) use look::{LookStream, ReadSeek};
pub(crate) use queue::{InputQueue, OutputQueue};

/// Owned entrypoint used to construct encoders and decoders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stream;

impl Stream {
    /// Creates a new stream factory.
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::Stream;
    use crate::lzma::{LiteralContextBits, LiteralPosBits, PosBits};
    use crate::{
        DecoderOptions, Lzma2Options, Lzma2Property, LzmaOptions, LzmaProps,
        ThreadedDecoderOptions, XzOptions,
    };

    #[test]
    fn constructs_all_wrapper_types() {
        let stream = Stream::new();
        let props = LzmaProps::new(
            LiteralContextBits::DEFAULT,
            LiteralPosBits::DEFAULT,
            PosBits::DEFAULT,
            1 << 20,
        )
        .unwrap();

        let raw_encoder = stream.raw_encoder(LzmaOptions::default()).unwrap();
        let lzma2_encoder = stream.lzma2_encoder(Lzma2Options::default()).unwrap();
        let xz_encoder = stream.encoder(XzOptions::default()).unwrap();
        let raw_decoder = stream.raw_decoder(&props).unwrap();
        let lzma2_decoder = stream.lzma2_decoder(Lzma2Property::new(0)).unwrap();
        let xz_decoder = stream.decoder().unwrap();
        let alone_decoder = stream.alone_decoder().unwrap();
        let limited_decoder = stream.alone_decoder_with_memory_limit(1 << 19).unwrap();
        let checking_decoder = stream.alone_decoder_with_lc_lp_check(1 << 16).unwrap();
        let options = DecoderOptions::new().with_memory_limit(1 << 18);
        let lzip_decoder = stream.lzip_decoder().unwrap();
        let limited_lzip_decoder = stream.lzip_decoder_with_options(options.clone()).unwrap();
        let auto_decoder = stream.auto_decoder().unwrap();
        let limited_auto_decoder = stream.auto_decoder_with_options(options).unwrap();
        let threads = NonZeroU32::new(2).unwrap();
        let options = DecoderOptions::new().with_memory_limit(1 << 17);
        let options = ThreadedDecoderOptions::new(options, threads);
        let threaded_decoder = stream.threaded_decoder(options).unwrap();
        let file_info_decoder = stream.file_info_decoder(1000, 1 << 20);
        let index_decoder = stream.index_decoder(1 << 21);

        assert_eq!(raw_encoder.total_in(), 0);
        assert_eq!(lzma2_encoder.total_in(), 0);
        assert_eq!(xz_encoder.total_in(), 0);
        assert_eq!(raw_decoder.total_in(), 0);
        assert_eq!(lzma2_decoder.total_in(), 0);
        assert_eq!(xz_decoder.total_in(), 0);
        assert_eq!(alone_decoder.memory_limit(), u64::MAX);
        assert_eq!(limited_decoder.memory_limit(), 1 << 19);
        assert_eq!(checking_decoder.memory_limit(), 1 << 16);
        assert_eq!(lzip_decoder.memory_limit(), u64::MAX);
        assert_eq!(limited_lzip_decoder.memory_limit(), 1 << 18);
        assert_eq!(auto_decoder.memory_limit(), u64::MAX);
        assert_eq!(limited_auto_decoder.memory_limit(), 1 << 18);
        assert_eq!(threaded_decoder.memory_limit(), 1 << 17);
        assert_eq!(file_info_decoder.file_size(), 1000);
        assert_eq!(file_info_decoder.memory_limit(), 1 << 20);
        assert_eq!(index_decoder.memory_limit(), 1 << 21);
    }
}
