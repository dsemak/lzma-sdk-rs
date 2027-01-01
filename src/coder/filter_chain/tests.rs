//! Tests of the filter chains, alone and in the encoders and decoders that use them.

use super::{FilterCoder, FilterDecoder, BUFFER_SIZE};
use crate::coder::{Step, StepState};
use crate::lzma::EndMarkerMode;
use crate::testing::alloc::with_allocations;
use crate::testing::{branch_heavy_data, mixed, run_stream, supported_filters, ALL_BRANCH_FILTERS};
use crate::{
    BranchConverter, BranchFilter, BranchMode, DeltaFilter, Encoder, Error, Filter, Lzma2Decoder,
    Lzma2Encoder, Lzma2Options, LzmaAction, LzmaOptions, LzmaProps, RawDecoder, RawEncoder, Result,
    XzOptions,
};

const X86: Filter = Filter::Branch {
    filter: BranchFilter::X86,
    start_offset: 0,
};
const X86_WITH_OFFSET: Filter = Filter::Branch {
    filter: BranchFilter::X86,
    start_offset: 0x1235,
};
const ARM: Filter = Filter::Branch {
    filter: BranchFilter::Arm,
    start_offset: 0x1000,
};
const IA64: Filter = Filter::Branch {
    filter: BranchFilter::Ia64,
    start_offset: 0xffff_fff0,
};
const DELTA: Filter = Filter::Delta { distance: 4 };

const CHAINS: [&[Filter]; 8] = [
    &[],
    &[X86],
    &[X86, X86],
    &[DELTA, X86],
    &[X86, DELTA],
    &[IA64, ARM, X86],
    &[DELTA, X86_WITH_OFFSET, DELTA],
    &[X86, IA64, IA64],
];

/// Returns bytes with instructions of every filter, also of x86, which needs unaligned ones.
fn code(len: usize) -> Vec<u8> {
    let mut data = branch_heavy_data(len);
    for (index, part) in data.chunks_exact_mut(11).enumerate() {
        part[..5].copy_from_slice(&[0xe8, index as u8, 0x20, 0, 0]);
    }
    data
}

/// Applies one filter after the other to all of the data.
fn filter_one_by_one(data: &[u8], filters: &[Filter]) -> Vec<u8> {
    let mut data = data.to_vec();
    for filter in filters {
        match *filter {
            Filter::Delta { distance } => {
                DeltaFilter::new(distance)
                    .unwrap()
                    .encode_in_place(&mut data);
            }
            Filter::Branch {
                filter,
                start_offset,
            } => {
                BranchConverter::new(filter, BranchMode::Encode, start_offset)
                    .transform_in_place(&mut data);
            }
        }
    }
    data
}

fn run_chain(chain: &mut FilterCoder, data: &[u8], piece_len: usize) -> Vec<u8> {
    let mut output = Vec::new();
    let mut write = |bytes: &[u8]| {
        output.extend_from_slice(bytes);
        Ok(())
    };
    let mut written = 0;
    for piece in data.chunks(piece_len) {
        written += chain.push(piece, &mut write).unwrap();
    }
    written += chain.finish(&mut write).unwrap();
    assert_eq!(chain.finish(&mut write), Ok(0));
    assert_eq!(written, output.len());
    output
}

fn assert_chain(filters: &[Filter], data: &[u8]) {
    let expected = filter_one_by_one(data, filters);
    let mut encoder = FilterCoder::encoder(filters).unwrap();
    let mut decoder = FilterCoder::decoder(filters).unwrap();
    for piece_len in [1, 7, usize::MAX] {
        let context = format!("{filters:?}, {} bytes by {piece_len}", data.len());
        encoder.reset();
        decoder.reset();
        let encoded = run_chain(&mut encoder, data, piece_len);
        assert!(encoded == expected, "{context}");
        assert!(
            run_chain(&mut decoder, &encoded, piece_len) == data,
            "{context}"
        );
    }
}

#[test]
fn a_pair_converts_like_its_filters_one_by_one() {
    let data = code(277);
    for first in supported_filters() {
        for second in supported_filters() {
            for len in (0..=20).chain(256..=277) {
                assert_chain(&[first, second], &data[..len]);
            }
        }
    }
}

#[test]
fn three_filters_convert_like_one_by_one() {
    let data = code(150);
    for first in supported_filters() {
        for second in supported_filters() {
            for third in supported_filters() {
                for len in [3, 150] {
                    assert_chain(&[first, second, third], &data[..len]);
                }
            }
        }
    }
    for chain in CHAINS {
        assert_chain(chain, &code(3 * BUFFER_SIZE + 5));
    }
}

#[test]
fn chains_convert_as_in_xz() {
    fn branch(filter: BranchFilter, start_offset: u32) -> Filter {
        Filter::Branch {
            filter,
            start_offset,
        }
    }

    // CRC32 of the data after the filters of `xz --format=raw`.
    let cases = [
        (vec![X86, X86], 0x6f5b_6c4c),
        (vec![DELTA, X86], 0x5f1f_6431),
        (vec![X86, DELTA], 0x54e4_96a9),
        (vec![IA64, ARM, X86], 0x8bb3_434a),
        (vec![DELTA, X86_WITH_OFFSET, DELTA], 0xddf6_4d8d),
        (vec![X86, IA64, IA64], 0x801a_8fec),
        (
            vec![
                branch(BranchFilter::Arm64, 0x1000),
                X86,
                branch(BranchFilter::Arm64, 0),
            ],
            0x0b16_e79c,
        ),
        (
            vec![
                branch(BranchFilter::RiscV, 0x1002),
                branch(BranchFilter::RiscV, 0),
                DELTA,
            ],
            0xbca3_9fcd,
        ),
    ];
    let data = code(5003);
    for (filters, expected) in cases {
        if filters.iter().any(|filter| filter.check().is_err()) {
            continue;
        }
        let mut chain = FilterCoder::encoder(&filters).unwrap();
        let filtered = run_chain(&mut chain, &data, 1000);
        assert_eq!(crate::crc32(&filtered), expected, "{filters:?}");
    }
}

fn lzma_options(end_marker: EndMarkerMode) -> LzmaOptions {
    LzmaOptions::default()
        .with_dict_size(1 << 12)
        .unwrap()
        .with_end_marker(end_marker)
}

fn lzma2_options() -> Lzma2Options {
    Lzma2Options::default().with_lzma_options(lzma_options(EndMarkerMode::Disabled))
}

fn encode_lzma(
    data: &[u8],
    filters: &[Filter],
    end_marker: EndMarkerMode,
    input_len: usize,
) -> (LzmaProps, Vec<u8>) {
    let mut encoder = RawEncoder::with_filters(lzma_options(end_marker), filters).unwrap();
    let encoded = run_stream(data, input_len, 1 << 12, |input, output, action| {
        let result = encoder.process(input, output, action);
        (result, encoder.is_finished())
    });
    (LzmaProps::decode(&encoder.properties()).unwrap(), encoded)
}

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

const DECODE_SIZES: [(usize, usize); 5] = [
    (1, 1),
    (7, 3),
    (100, 1000),
    (usize::MAX, 1),
    (usize::MAX, 1 << 17),
];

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
fn a_raw_lzma_stream_of_unknown_size_needs_a_marker() {
    // The decoder can take the end of the input for the end of the stream only if the data ends
    // where its output buffer is full.
    let data = code(BUFFER_SIZE);
    for filters in CHAINS {
        let (props, encoded) = encode_lzma(&data, filters, EndMarkerMode::Disabled, usize::MAX);
        for (input_len, output_len) in [(1, 1000), (999, 1), (1 << 20, BUFFER_SIZE)] {
            let mut decoder = RawDecoder::with_filters(&props, filters, None).unwrap();
            let (decoded, error) =
                decode_until_error(&encoded, input_len, output_len, |input, output, action| {
                    let result = decoder.process(input, output, action);
                    (result, decoder.is_finished())
                });
            let context = format!("{filters:?}: input by {input_len}, output by {output_len}");
            assert_eq!(error, Error::InputEof, "{context}");
            assert!(decoded.len() + 45 >= data.len(), "{context}");
            assert!(data.starts_with(&decoded), "{context}");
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
fn failed_allocations_are_reported_by_the_constructors() {
    fn assert_reported<T>(new: impl Fn() -> Result<T>) {
        let mut count = 0;
        while let Err(error) = with_allocations(count, &new) {
            assert_eq!(error, Error::Mem);
            count += 1;
        }
        // There are up to four filter buffers. The SDK allocates after them.
        assert!(count > 4);
    }

    let filters = &[X86, DELTA, ARM];
    let lzma = lzma_options(EndMarkerMode::Enabled);
    let xz = XzOptions::default()
        .with_lzma2_options(lzma2_options())
        .with_filters(filters);
    let props = LzmaProps::decode(&[0x5d, 0, 0x10, 0, 0]).unwrap();
    assert_reported(|| RawEncoder::with_filters(lzma.clone(), filters));
    assert_reported(|| Lzma2Encoder::with_filters(lzma2_options(), filters));
    assert_reported(|| Encoder::new(xz.clone()));
    assert_reported(|| RawDecoder::with_filters(&props, filters, None));
    assert_reported(|| Lzma2Decoder::with_filters(crate::Lzma2Property::new(0), filters));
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

/// Like [`run_stream`], but for a stream that ends with an error.
fn decode_until_error(
    input: &[u8],
    input_len: usize,
    output_len: usize,
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, bool),
) -> (Vec<u8>, Error) {
    let mut decoded = Vec::new();
    let mut output = vec![0_u8; output_len];
    let mut offset = 0;
    loop {
        let end = input.len().min(offset + input_len);
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (counts, is_finished) = process(&input[offset..end], &mut output, action);
        assert!(!is_finished);
        match counts {
            Ok((consumed, written)) => {
                assert!(consumed != 0 || written != 0, "no progress and no error");
                offset += consumed;
                decoded.extend_from_slice(&output[..written]);
            }
            Err(error) => return (decoded, error),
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
fn the_decoder_holds_little_output() {
    let mut filters = FilterDecoder::new(&[X86, DELTA, ARM]).unwrap().unwrap();
    let mut left = 100 * BUFFER_SIZE;
    let mut decoded = 0;
    while decoded < 100 * BUFFER_SIZE {
        let step = filters.decode(&[], &mut [0; 777], |_, output| {
            let written = left.min(output.len());
            left -= written;
            let state = if left == 0 {
                StepState::Finished
            } else {
                StepState::InProgress
            };
            Step {
                consumed: 0,
                written,
                state,
            }
        });
        assert_ne!(step.written, 0);
        decoded += step.written;
        assert!(filters.ready.capacity() <= 4 * BUFFER_SIZE);
    }
    assert_eq!(decoded, 100 * BUFFER_SIZE);
}

#[test]
fn wrong_chains_are_refused() {
    fn errors(filters: &[Filter]) -> [Option<Error>; 5] {
        let raw = RawEncoder::with_filters(LzmaOptions::default(), filters);
        let lzma2 = Lzma2Encoder::with_filters(Lzma2Options::default(), filters);
        let xz = Encoder::new(XzOptions::default().with_filters(filters));
        let props = LzmaProps::decode(&[0x5d, 0, 0, 1, 0]).unwrap();
        let raw_decoder = RawDecoder::with_filters(&props, filters, None);
        let property = crate::Lzma2Property::new(8);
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

#[test]
fn a_failed_write_is_returned() {
    let mut chain = FilterCoder::encoder(&[X86, DELTA]).unwrap();
    let mut write = |_: &[u8]| -> Result<()> { Err(Error::Mem) };
    assert_eq!(chain.push(&code(100), &mut write), Err(Error::Mem));
}
