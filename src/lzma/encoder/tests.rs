//! Tests of the raw `LZMA` encoder.
//!
//! Its output must be the same as from one call of the SDK.

use std::num::NonZeroU32;
use std::ptr;

use super::{Encoder, MAX_STEP_INPUT};
use crate::lzma::{
    Algorithm, EndMarkerMode, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder,
};
use crate::sdk::{alloc, SliceInStream, VecOutStream};
use crate::testing::alloc::{allocated_size, with_allocations};
use crate::testing::{self, better_matches, mixed, noise, run_stream, text};
use crate::{Error, LzmaAction, LzmaOptions, LzmaProps, RawDecoder};

/// Encodes `input` with one call of `LzmaEnc_Encode`.
fn encode_with_sdk(input: &[u8], options: &LzmaOptions) -> Vec<u8> {
    let props = options.to_raw_encoder_props().unwrap();
    let mut output = Vec::new();
    let mut in_stream = SliceInStream::new(input);
    let mut out_stream = VecOutStream::new(&mut output);
    // SAFETY: The streams outlive the calls, and the encoder is destroyed once.
    unsafe {
        let enc = lzma_sdk_c_sys::LzmaEnc_Create(alloc());
        let code = lzma_sdk_c_sys::LzmaEnc_SetProps(enc, &props);
        assert_eq!(code, 0);
        let code = lzma_sdk_c_sys::LzmaEnc_Encode(
            enc,
            out_stream.as_ptr(),
            in_stream.as_ptr(),
            ptr::null_mut(),
            alloc(),
            alloc(),
        );
        assert_eq!(code, 0);
        lzma_sdk_c_sys::LzmaEnc_Destroy(enc, alloc(), alloc());
    }
    output
}

fn encode_in_pieces(
    input: &[u8],
    options: &LzmaOptions,
    input_len: usize,
    output_len: usize,
) -> Vec<u8> {
    let mut encoder = Encoder::new(options.clone()).unwrap();
    testing::encode_in_pieces(input, input_len, output_len, |input, output, action| {
        let result = encoder.process(input, output, action);
        let totals = (encoder.total_in(), encoder.total_out());
        (result, totals, encoder.is_finished())
    })
}

fn decode(encoded: &[u8], options: &LzmaOptions) -> Vec<u8> {
    let props = Encoder::new(options.clone()).unwrap().properties();
    let mut decoder = RawDecoder::new(&LzmaProps::decode(&props).unwrap()).unwrap();
    run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

fn fast_options() -> LzmaOptions {
    LzmaOptions::builder()
        .algorithm(Algorithm::Fast)
        .match_finder(MatchFinder::HashChain4)
        .dict_size(1 << 18)
        .unwrap()
        .end_marker(EndMarkerMode::Enabled)
        .build()
}

fn normal_options() -> LzmaOptions {
    LzmaOptions::default()
        .with_dict_size(1 << 16)
        .unwrap()
        .with_end_marker(EndMarkerMode::Enabled)
}

#[test]
fn output_equals_the_sdk_for_any_split() {
    let smallest_dict = normal_options()
        .with_dict_size(1 << 12)
        .unwrap()
        .with_end_marker(EndMarkerMode::Disabled);
    let most_fast_bytes = LzmaOptions::builder()
        .dict_size(1 << 16)
        .unwrap()
        .fast_bytes(FastBytes::new(273).unwrap())
        .end_marker(EndMarkerMode::Enabled)
        .build();
    let step = 1 << 17;

    for options in [
        fast_options(),
        normal_options(),
        smallest_dict,
        most_fast_bytes,
    ] {
        for data in [
            Vec::new(),
            b"x".to_vec(),
            text(step - 1),
            text(MAX_STEP_INPUT),
            vec![0; MAX_STEP_INPUT + 1],
            noise(step + 1),
            mixed(2 * step + 5000),
        ] {
            let expected = encode_with_sdk(&data, &options);
            for (input_len, output_len) in [(usize::MAX, 1 << 16), (4099, 777)] {
                let encoded = encode_in_pieces(&data, &options, input_len, output_len);
                assert!(
                    encoded == expected,
                    "{options:?}, {} bytes, input by {input_len}",
                    data.len()
                );
            }
            // Without the marker the decoder does not know where the data ends.
            if options.end_marker() == EndMarkerMode::Enabled {
                assert!(decode(&expected, &options) == data);
            }
        }
    }
}

#[test]
fn output_equals_the_sdk_for_other_match_finders() {
    let data = mixed(2 * MAX_STEP_INPUT);
    for (algorithm, match_finder) in [
        (Algorithm::Normal, MatchFinder::HashChain4),
        (Algorithm::Normal, MatchFinder::BinaryTree2),
        (Algorithm::Normal, MatchFinder::BinaryTree3),
        (Algorithm::Fast, MatchFinder::BinaryTree4),
    ] {
        let options = LzmaOptions::builder()
            .algorithm(algorithm)
            .match_finder(match_finder)
            .fast_bytes(FastBytes::new(273).unwrap())
            .match_cycles(NonZeroU32::new(8))
            .dict_size(1 << 16)
            .unwrap()
            .build();
        let encoded = encode_in_pieces(&data, &options, 5000, 5000);
        assert!(encoded == encode_with_sdk(&data, &options), "{options:?}");
    }
}

#[test]
fn single_byte_buffers_give_the_same_output() {
    let data = mixed(MAX_STEP_INPUT + 100);
    let options = fast_options();
    let encoded = encode_in_pieces(&data, &options, 1, 1);
    assert!(encoded == encode_with_sdk(&data, &options));
}

#[test]
fn a_long_run_of_better_matches_does_not_read_past_the_input() {
    // A step of SDK 9.20 starts every 32 KiB. The run is long enough to pass `MAX_STEP_INPUT` from
    // the next start of a step.
    let data = better_matches((8 << 17) - 500, 140_000);
    let options = fast_options().with_dict_size(1 << 20).unwrap();
    let encoded = encode_in_pieces(&data, &options, 1000, 1 << 16);
    assert!(encoded == encode_with_sdk(&data, &options));
    assert!(decode(&encoded, &options) == data);
}

#[test]
fn output_appears_before_the_input_ends() {
    let mut encoder = Encoder::new(normal_options()).unwrap();
    let data = noise(2 * MAX_STEP_INPUT);
    let mut output = vec![0_u8; 1 << 19];
    let mut rest = data.as_slice();
    while !rest.is_empty() {
        let (consumed, written) = encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
        assert!(consumed != 0 || written != 0, "no progress and no error");
        rest = &rest[consumed..];
    }
    assert!(encoder.total_out() >= 1 << 16);
    assert!(!encoder.is_finished());
}

#[test]
fn queues_stay_small() {
    let data = noise(100_000);
    let mut output = vec![0_u8; 1 << 16];
    let mut encoder = Encoder::new(fast_options()).unwrap();
    for _ in 0..20 {
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (consumed, written) = encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
            assert!(consumed != 0 || written != 0, "no progress and no error");
            rest = &rest[consumed..];
            assert!(encoder.inner.queued_memory() <= 4 * MAX_STEP_INPUT);
        }
    }
}

#[test]
fn failed_allocations_are_reported_by_the_constructor() {
    let mut count = 0;
    while let Err(error) = with_allocations(count, || Encoder::new(normal_options())) {
        assert_eq!(error, Error::Mem);
        count += 1;
    }
    assert!(count > 3);
}

#[test]
fn the_memory_estimate_covers_an_encoder() {
    let data = noise(2 * MAX_STEP_INPUT);
    let many_literals = LzmaOptions::builder()
        .dict_size(1 << 16)
        .unwrap()
        .literal_context_bits(LiteralContextBits::MAX)
        .literal_pos_bits(LiteralPosBits::MAX)
        .build();
    for options in [fast_options(), normal_options(), many_literals] {
        let estimate = options.memory_usage().unwrap();
        let old_size = allocated_size();
        let mut encoder = Encoder::new(options.clone()).unwrap();
        let mut queued = 0;
        run_stream(&data, usize::MAX, 1 << 16, |input, output, action| {
            let result = encoder.process(input, output, action);
            queued = queued.max(encoder.inner.queued_memory());
            (result, encoder.is_finished())
        });
        let size = (allocated_size() - old_size + queued) as u64;
        let context = format!("{options:?}: {size} of {estimate}");
        assert!(size <= estimate, "{context}");
        assert!(estimate <= size + size / 4 + (1 << 20), "{context}");
    }
}

#[test]
fn an_sdk_error_is_reported_by_every_later_call() {
    let mut encoder = Encoder::new(normal_options()).unwrap();
    let mut output = [0_u8; 64];
    encoder.inner.code_too_early_after(3);

    let result = encoder.process(b"abc", &mut output, LzmaAction::Run);
    assert_eq!(result, Ok((3, 0)));
    for action in [LzmaAction::Run, LzmaAction::Finish, LzmaAction::Run] {
        let result = encoder.process(b"def", &mut output, action);
        assert_eq!(result, Err(Error::Read));
    }
    assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
    assert!(!encoder.is_finished());
}

#[test]
fn a_failed_write_to_the_queue_is_out_of_memory_in_every_later_call() {
    let mut encoder = Encoder::new(normal_options()).unwrap();
    let mut output = [0_u8; 64];
    encoder.inner.set_output_fails(true);
    let result = encoder.process(b"abc", &mut output, LzmaAction::Finish);
    assert_eq!(result, Ok((3, 0)));

    encoder.inner.set_output_fails(false);
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        let result = encoder.process(&[], &mut output, action);
        assert_eq!(result, Err(Error::Mem));
    }
    assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
    assert!(!encoder.is_finished());
}
