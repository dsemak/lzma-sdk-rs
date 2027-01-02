//! Raw `LZMA` and `LZMA2` streams with filters.

mod common;

use lzma_sdk::lzma::EndMarkerMode;
use lzma_sdk::{
    BranchFilter, Encoder, Error, Filter, Lzma2Decoder, Lzma2Encoder, Lzma2Options, Lzma2Property,
    LzmaAction, LzmaOptions, LzmaProps, RawDecoder, RawEncoder, XzOptions,
};

use common::data::{code, mixed};
use common::filters::{
    encode_lzma, filter_one_by_one, lzma2_options, ALL_BRANCH_FILTERS, CHAINS, DELTA, X86,
};
use common::stream::{decode_until_error, run_stream};

/// Sizes of the input pieces and of the output buffer.
const DECODE_SIZES: [(usize, usize); 5] = [
    (1, 1),
    (7, 3),
    (100, 1000),
    (usize::MAX, 1),
    (usize::MAX, 1 << 17),
];

fn encode_lzma2(data: &[u8], filters: &[Filter], input_len: usize) -> Vec<u8> {
    let mut encoder = Lzma2Encoder::with_filters(lzma2_options(), filters).unwrap();
    run_stream(data, input_len, 1 << 12, |input, output, action| {
        let result = encoder.process(input, output, action);
        (result, encoder.is_finished())
    })
}

fn lzma2_decoder(filters: &[Filter]) -> Lzma2Decoder {
    let property = Lzma2Encoder::new(lzma2_options()).unwrap().property();
    Lzma2Decoder::with_filters(property, filters).unwrap()
}

fn decode_lzma(
    decoder: &mut RawDecoder,
    encoded: &[u8],
    input_len: usize,
    output_len: usize,
) -> Vec<u8> {
    run_stream(encoded, input_len, output_len, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

fn decode_lzma2(
    decoder: &mut Lzma2Decoder,
    encoded: &[u8],
    input_len: usize,
    output_len: usize,
) -> Vec<u8> {
    run_stream(encoded, input_len, output_len, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

#[test]
fn raw_lzma_streams_round_trip_through_filters() {
    for filters in CHAINS {
        for len in (0..=20).chain([1500, 40_003]) {
            let data = code(len);
            let filtered = filter_one_by_one(&data, filters);
            for end_marker in [EndMarkerMode::Enabled, EndMarkerMode::Disabled] {
                let (props, encoded) = encode_lzma(&data, filters, end_marker, 1000);
                let (_, expected) = encode_lzma(&filtered, &[], end_marker, usize::MAX);
                assert!(encoded == expected, "{filters:?}, {len} bytes");

                let known_size = Some(len as u64);
                let sizes: &[_] = match end_marker {
                    EndMarkerMode::Enabled => &[None, known_size],
                    EndMarkerMode::Disabled => &[known_size],
                };
                for size in sizes {
                    let mut decoder = RawDecoder::with_filters(&props, filters, *size).unwrap();
                    for (input_len, output_len) in DECODE_SIZES {
                        decoder.reset();
                        let decoded = decode_lzma(&mut decoder, &encoded, input_len, output_len);
                        assert!(
                            decoded == data,
                            "{filters:?}, {len} bytes, {size:?}: input by {input_len}, output \
                             by {output_len}"
                        );
                        assert_eq!(decoder.total_out(), len as u64);
                    }
                }
            }
        }
    }
}

#[test]
fn a_reset_in_the_middle_of_a_stream_drops_its_bytes() {
    let data = code(5000);
    for filters in CHAINS {
        let (props, lzma) = encode_lzma(&data, filters, EndMarkerMode::Enabled, usize::MAX);
        let lzma2 = encode_lzma2(&data, filters, usize::MAX);
        let mut lzma_decoder = RawDecoder::with_filters(&props, filters, None).unwrap();
        let mut lzma2_decoder = lzma2_decoder(filters);
        // Different lengths leave different numbers of bytes in the filters. The rest of the output
        // waits behind them, because the output buffer is small.
        for len in 200..220 {
            let mut output = [0; 10];
            let result = lzma_decoder.process(&lzma[..len], &mut output, LzmaAction::Run);
            assert!(matches!(result, Ok((_, 10))), "{filters:?}, {len} bytes");
            lzma_decoder.reset();
            let decoded = decode_lzma(&mut lzma_decoder, &lzma, usize::MAX, 1000);
            assert!(decoded == data, "{filters:?}, {len} bytes");
            lzma_decoder.reset();

            let result = lzma2_decoder.process(&lzma2[..len], &mut output, LzmaAction::Run);
            assert!(matches!(result, Ok((_, 10))), "{filters:?}, {len} bytes");
            lzma2_decoder.reset();
            let decoded = decode_lzma2(&mut lzma2_decoder, &lzma2, usize::MAX, 1000);
            assert!(decoded == data, "{filters:?}, {len} bytes");
            lzma2_decoder.reset();
        }
    }
}

#[test]
fn lzma2_streams_round_trip_through_filters() {
    for filters in CHAINS {
        for len in (0..=20).chain([1500, 40_003]) {
            let data = code(len);
            let filtered = filter_one_by_one(&data, filters);
            let encoded = encode_lzma2(&data, filters, 1000);
            let expected = encode_lzma2(&filtered, &[], usize::MAX);
            assert!(encoded == expected, "{filters:?}, {len} bytes");

            let mut decoder = lzma2_decoder(filters);
            for (input_len, output_len) in DECODE_SIZES {
                decoder.reset();
                let decoded = decode_lzma2(&mut decoder, &encoded, input_len, output_len);
                assert!(
                    decoded == data,
                    "{filters:?}, {len} bytes: input by {input_len}, output by {output_len}"
                );
            }
        }
    }
}

#[test]
fn a_truncated_stream_can_go_on() {
    let data = code(5000);
    for filters in CHAINS {
        let encoded = encode_lzma2(&data, filters, usize::MAX);
        let (start, rest) = encoded.split_at(encoded.len() - 1);
        for output_len in [1, 999, 1 << 16] {
            let mut decoder = lzma2_decoder(filters);
            let (mut decoded, error) =
                decode_until_error(start, 100, output_len, |input, output, action| {
                    let result = decoder.process(input, output, action);
                    (result, decoder.is_finished())
                });
            assert_eq!(error, Error::InputEof);
            assert!(decoded.len() + 45 >= data.len());
            decoded.extend(decode_lzma2(&mut decoder, rest, 1, output_len));
            assert!(decoded == data, "{filters:?}, output by {output_len}");
        }
    }
}

#[test]
fn damaged_data_gives_an_error_after_the_output_before_it() {
    // Two chunks, and then a control byte that is not valid.
    let data = mixed(150_000);
    for filters in CHAINS {
        let mut encoded = encode_lzma2(&data, filters, usize::MAX);
        *encoded.last_mut().unwrap() = 0x7f;
        for (input_len, output_len) in [(1, 1000), (999, 1), (usize::MAX / 2, 1 << 18)] {
            let context = format!("{filters:?}: input by {input_len}, output by {output_len}");
            let mut decoder = lzma2_decoder(filters);
            let (decoded, error) =
                decode_until_error(&encoded, input_len, output_len, |input, output, action| {
                    let result = decoder.process(input, output, action);
                    (result, decoder.is_finished())
                });
            assert_eq!(error, Error::Data, "{context}");
            // Each filter may hold back 15 bytes.
            assert!(decoded.len() + 45 >= data.len(), "{context}");
            assert!(data.starts_with(&decoded), "{context}");
            let result = decoder.process(&encoded, &mut [0; 9], LzmaAction::Run);
            assert_eq!(result, Err(Error::Data), "{context}");

            decoder.reset();
            let result = decoder.process(&encoded, &mut [0; 9], LzmaAction::Run);
            assert!(matches!(result, Ok((1.., _))), "{context}");
        }
    }
}

#[test]
fn wrong_chains_are_refused() {
    fn errors(filters: &[Filter]) -> [Option<Error>; 5] {
        let raw = RawEncoder::with_filters(LzmaOptions::default(), filters);
        let lzma2 = Lzma2Encoder::with_filters(Lzma2Options::default(), filters);
        let xz = Encoder::new(XzOptions::default().with_filters(filters));
        let props = LzmaProps::decode(&[0x5d, 0, 0, 1, 0]).unwrap();
        let raw_decoder = RawDecoder::with_filters(&props, filters, None);
        let property = Lzma2Property::new(8);
        let lzma2_decoder = Lzma2Decoder::with_filters(property, filters);
        [
            raw.err(),
            lzma2.err(),
            xz.err(),
            raw_decoder.err(),
            lzma2_decoder.err(),
        ]
    }
    let assert_invalid = |filters: &[Filter]| {
        for error in errors(filters) {
            assert!(
                matches!(error, Some(Error::InvalidOption { .. })),
                "{filters:?}"
            );
        }
    };

    assert_eq!(errors(&[DELTA; 3]), [const { None }; 5]);
    assert_invalid(&[DELTA; 4]);
    for distance in [0, 257, u32::MAX] {
        assert_invalid(&[X86, Filter::Delta { distance }]);
    }
    for filter in ALL_BRANCH_FILTERS {
        let with_offset = |start_offset| Filter::Branch {
            filter,
            start_offset,
        };
        if !filter.is_supported() {
            for error in errors(&[DELTA, filter.into()]) {
                assert!(matches!(error, Some(Error::UnsupportedFeature(_))));
            }
            continue;
        }
        let alignment = match filter {
            BranchFilter::X86 => 1,
            BranchFilter::ArmThumb | BranchFilter::RiscV => 2,
            BranchFilter::Ia64 => 16,
            _ => 4,
        };
        assert_eq!(errors(&[with_offset(alignment)]), [const { None }; 5]);
        for start_offset in 1..alignment {
            assert_invalid(&[with_offset(start_offset), DELTA]);
        }
    }
}
