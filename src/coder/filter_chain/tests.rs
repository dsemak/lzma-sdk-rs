//! Tests of the filter chains, alone and in the encoders and decoders that use them.

use super::{FilterCoder, FilterDecoder, BUFFER_SIZE};
use crate::coder::{Step, StepState};
use crate::lzma::EndMarkerMode;
use crate::testing::alloc::with_allocations;
use crate::testing::filters::{
    encode_lzma, filter_one_by_one, lzma2_options, lzma_options, supported_filters, ARM, CHAINS,
    DELTA, IA64, X86, X86_WITH_OFFSET,
};
use crate::testing::{code, decode_until_error};
use crate::{
    BranchFilter, Encoder, Error, Filter, Lzma2Decoder, Lzma2Encoder, LzmaProps, RawDecoder,
    RawEncoder, Result, XzOptions,
};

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
fn a_failed_write_is_returned() {
    let mut chain = FilterCoder::encoder(&[X86, DELTA]).unwrap();
    let mut write = |_: &[u8]| -> Result<()> { Err(Error::Mem) };
    assert_eq!(chain.push(&code(100), &mut write), Err(Error::Mem));
}
