//! [`Stream`], which creates the encoders and decoders of all formats.

mod ffi;
#[cfg(not(feature = "sdk-9-20"))]
mod look;
mod queue;

use crate::error::Result;
use crate::{
    AloneDecoder, AloneEncoder, Decoder, DecoderOptions, Encoder, Lzma2Decoder, Lzma2Encoder,
    Lzma2Options, Lzma2Property, LzmaOptions, LzmaProps, RawDecoder, RawEncoder, ThreadedEncoder,
    ThreadedOptions, XzOptions,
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
}

#[cfg(test)]
mod tests {
    use super::Stream;
    use crate::lzma::{LiteralContextBits, LiteralPosBits, PosBits};
    use crate::{Lzma2Options, Lzma2Property, LzmaOptions, LzmaProps, XzOptions};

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

        assert_eq!(raw_encoder.total_in(), 0);
        assert_eq!(lzma2_encoder.total_in(), 0);
        assert_eq!(xz_encoder.total_in(), 0);
        assert_eq!(raw_decoder.total_in(), 0);
        assert_eq!(lzma2_decoder.total_in(), 0);
        assert_eq!(xz_decoder.total_in(), 0);
    }
}
