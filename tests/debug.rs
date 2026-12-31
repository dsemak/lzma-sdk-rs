//! Checks the `Debug` output of the public types that have buffers.

use std::fmt::Debug;
use std::num::NonZeroU32;

use lzma_sdk::{
    AloneDecoder, AloneEncoder, Archive, AutoDecoder, Decoder, DecoderOptions, Encoder, FileIndex,
    FileInfoDecoder, IndexDecoder, LzipDecoder, Lzma2Decoder, Lzma2Encoder, Lzma2Options,
    Lzma2OptionsBuilder, LzmaAction, LzmaOptions, LzmaOptionsBuilder, LzmaProps, RawDecoder,
    RawEncoder, Sha256, ThreadedDecoder, ThreadedDecoderOptions, ThreadedEncoder, ThreadedOptions,
    XzOptions, XzOptionsBuilder,
};

fn assert_clone_and_debug<T: Clone + Debug>() {}

fn assert_debug<T: Debug>() {}

#[test]
fn builders_and_archive_have_debug() {
    assert_clone_and_debug::<LzmaOptionsBuilder>();
    assert_clone_and_debug::<Lzma2OptionsBuilder>();
    assert_clone_and_debug::<XzOptionsBuilder>();
    assert_debug::<Archive>();
}

#[test]
fn coders_show_their_state() {
    let mut encoder = Encoder::new(XzOptions::default()).unwrap();
    let mut output = [0_u8; 100];
    let (_, written) = encoder
        .process(b"secret", &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(
        format!("{encoder:?}"),
        format!("Encoder {{ total_in: 6, total_out: {written}, is_finished: true, .. }}")
    );

    let raw_encoder = RawEncoder::new(LzmaOptions::default()).unwrap();
    let props = LzmaProps::decode(&raw_encoder.properties()).unwrap();
    let lzma2_encoder = Lzma2Encoder::new(Lzma2Options::default()).unwrap();
    let lzma2_decoder = Lzma2Decoder::new(lzma2_encoder.property()).unwrap();
    let threads = ThreadedOptions::new(XzOptions::default(), NonZeroU32::MIN);
    let decoder_threads = ThreadedDecoderOptions::new(DecoderOptions::new(), NonZeroU32::MIN);
    let coders: [(&str, &dyn Debug); 13] = [
        ("RawEncoder", &raw_encoder),
        ("RawDecoder", &RawDecoder::new(&props).unwrap()),
        ("Lzma2Encoder", &lzma2_encoder),
        ("Lzma2Decoder", &lzma2_decoder),
        (
            "AloneEncoder",
            &AloneEncoder::new(LzmaOptions::default()).unwrap(),
        ),
        ("AloneDecoder", &AloneDecoder::new().unwrap()),
        ("Decoder", &Decoder::new().unwrap()),
        ("LzipDecoder", &LzipDecoder::new().unwrap()),
        ("AutoDecoder", &AutoDecoder::new().unwrap()),
        ("FileInfoDecoder", &FileInfoDecoder::new(100, u64::MAX)),
        ("IndexDecoder", &IndexDecoder::new(u64::MAX)),
        (
            "ThreadedDecoder",
            &ThreadedDecoder::new(decoder_threads).unwrap(),
        ),
        ("ThreadedEncoder", &ThreadedEncoder::new(threads).unwrap()),
    ];
    for (name, coder) in coders {
        assert_eq!(
            format!("{coder:?}"),
            format!("{name} {{ total_in: 0, total_out: 0, is_finished: false, .. }}")
        );
    }
    assert_eq!(format!("{:?}", Sha256::new()), "Sha256 { .. }");
    assert_eq!(
        format!("{:?}", FileIndex::new()),
        "FileIndex { stream_count: 0, block_count: 0, file_size: 0, uncompressed_size: 0, .. }"
    );
}
