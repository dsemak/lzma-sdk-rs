//! The header and the data that the `.lzma` encoder writes.

mod common;

use lzma_sdk::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits};
use lzma_sdk::{
    AloneDecoder, AloneEncoder, Error, LzmaAction, LzmaOptions, RawEncoder, LZMA_ALONE_HEADER_SIZE,
};

use common::data::mixed;
use common::stream::run_stream;

#[test]
fn round_trip_lzma_alone_stream() {
    let options = LzmaOptions::default().with_end_marker(EndMarkerMode::Enabled);
    let mut encoder = AloneEncoder::new(options).unwrap();
    let input = b"legacy container payload";
    let mut encoded = vec![0u8; 512];

    let (read, _) = encoder.process(input, &mut [], LzmaAction::Run).unwrap();
    assert_eq!(read, input.len());
    let (_, written) = encoder
        .process(&[], &mut encoded, LzmaAction::Finish)
        .unwrap();
    encoded.truncate(written);
    assert!(encoded.len() > LZMA_ALONE_HEADER_SIZE);

    let mut decoder = AloneDecoder::new().unwrap();
    let mut output = vec![0u8; 128];
    let (consumed, restored) = decoder
        .process(&encoded, &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(consumed, encoded.len());
    assert_eq!(&output[..restored], input);
}

#[test]
fn encoder_drains_output_incrementally() {
    let options = LzmaOptions::default();
    let mut encoder = AloneEncoder::new(options).unwrap();
    let input = b"drain me slowly";
    let _ = encoder.process(input, &mut [], LzmaAction::Finish).unwrap();
    let mut first = [0u8; 8];
    let (_, written_first) = encoder
        .process(&[], &mut first, LzmaAction::Finish)
        .unwrap();
    assert!(written_first > 0);
}

#[test]
fn encoder_writes_the_header_first() {
    let mut encoder = AloneEncoder::new(LzmaOptions::default()).unwrap();
    let mut output = [0_u8; 64];
    let (consumed, written) = encoder
        .process(b"abc", &mut output, LzmaAction::Run)
        .unwrap();
    assert_eq!((consumed, written), (3, LZMA_ALONE_HEADER_SIZE));
    assert_eq!(output[0], 0x5d);
    assert_eq!(output[5..13], [0xff; 8]);

    let result = encoder.process(&[], &mut [], LzmaAction::Finish);
    assert_eq!(result, Err(Error::OutputEof));
    let (_, written) = encoder
        .process(&[], &mut output, LzmaAction::Finish)
        .unwrap();
    assert!(encoder.is_finished());
    assert_eq!(
        encoder.total_out(),
        (LZMA_ALONE_HEADER_SIZE + written) as u64
    );
}

#[test]
fn data_after_the_header_always_has_an_end_marker() {
    let options = LzmaOptions::default().with_dict_size(1 << 16).unwrap();
    let with_marker = options.clone().with_end_marker(EndMarkerMode::Enabled);
    for data in [Vec::new(), mixed(200_000)] {
        let mut raw_encoder = RawEncoder::new(with_marker.clone()).unwrap();
        let expected = run_stream(&data, 5000, 5000, |input, output, action| {
            let result = raw_encoder.process(input, output, action);
            (result, raw_encoder.is_finished())
        });

        for end_marker in [EndMarkerMode::Disabled, EndMarkerMode::Enabled] {
            let options = options.clone().with_end_marker(end_marker);
            let mut encoder = AloneEncoder::new(options).unwrap();
            let encoded = run_stream(&data, 5000, 5000, |input, output, action| {
                let result = encoder.process(input, output, action);
                (result, encoder.is_finished())
            });
            assert!(
                encoded[LZMA_ALONE_HEADER_SIZE..] == expected,
                "{} bytes, {end_marker:?}",
                data.len()
            );
        }
    }
}

#[test]
fn dictionary_size_is_rounded_as_xz_expects() {
    let options = LzmaOptions::default().with_dict_size(5 << 20).unwrap();
    let mut encoder = AloneEncoder::new(options).unwrap();
    let mut encoded = [0_u8; 64];
    let (_, written) = encoder
        .process(b"abc", &mut encoded, LzmaAction::Finish)
        .unwrap();
    assert!(encoder.is_finished());
    assert_eq!(encoded[..5], [0x5d, 0, 0, 0x60, 0]);

    let mut decoder = AloneDecoder::new().unwrap();
    let mut output = [0_u8; 8];
    let (_, restored) = decoder
        .process(&encoded[..written], &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(&output[..restored], b"abc");
}

#[test]
fn the_encoder_refuses_literal_bits_that_xz_refuses() {
    for (lc, lp, is_valid) in [
        (4, 0, true),
        (0, 4, true),
        (4, 1, false),
        (3, 2, false),
        (8, 4, false),
    ] {
        let options = LzmaOptions::builder()
            .dict_size(1 << 16)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(lc).unwrap())
            .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
            .build();
        let error = AloneEncoder::new(options).err();
        let is_expected = match error {
            None => is_valid,
            Some(Error::InvalidOption { .. }) => !is_valid,
            Some(_) => false,
        };
        assert!(is_expected, "lc {lc}, lp {lp}");
    }
}
