//! The constructors of [`Stream`].

use std::num::NonZeroU32;

use lzma_sdk::lzma::{LiteralContextBits, LiteralPosBits, PosBits};
use lzma_sdk::{
    DecoderOptions, Lzma2Options, Lzma2Property, LzmaOptions, LzmaProps, Stream,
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
