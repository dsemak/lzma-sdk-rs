//! Tests of the `LZMA2` encoder.
//!
//! Its output must be the same as from one call of the SDK.

use std::num::NonZeroU32;
use std::ptr;

use super::Encoder;
use crate::coder::ChunkCoder;
use crate::lzma::{LiteralContextBits, LiteralPosBits};
use crate::lzma2::sdk_encoder::EncoderHandle;
use crate::lzma2::testing::{decode, fast_options, normal_options};
use crate::lzma2::Lzma2ChunkCoder;
use crate::sdk::{SliceInStream, VecOutStream};
use crate::testing::alloc::{allocated_size, with_allocations, without_memory};
use crate::testing::{self, better_matches, mixed, noise, run_stream, text};
use crate::{Error, Lzma2Options, LzmaAction, LzmaOptions};

/// Largest number of input bytes in a chunk, for which the format has 21 bits.
const MAX_CHUNK_SIZE: usize = 1 << 21;

/// Encodes `input` from a stream of unknown size with one call of the SDK.
fn encode_with_sdk(input: &[u8], options: &Lzma2Options) -> Vec<u8> {
    let encoder = EncoderHandle::new(&options.to_raw_props().unwrap()).unwrap();
    let mut output = Vec::new();
    let mut in_stream = SliceInStream::new(input);
    let mut out_stream = VecOutStream::new(&mut output);
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    // SAFETY: The encoder and the streams are live during the call.
    let code = unsafe {
        lzma_sdk_c_sys::Lzma2Enc_Encode(
            encoder.handle(),
            out_stream.as_ptr(),
            in_stream.as_ptr(),
            ptr::null_mut(),
        )
    };
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    // SAFETY: The encoder and the streams are live during the call.
    let code = unsafe {
        lzma_sdk_c_sys::Lzma2Enc_Encode2(
            encoder.handle(),
            out_stream.as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            in_stream.as_ptr(),
            ptr::null(),
            0,
            ptr::null_mut(),
        )
    };
    assert_eq!(code, 0);
    output
}

fn encode_in_pieces(
    input: &[u8],
    options: &Lzma2Options,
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

fn assert_equals_sdk(data: &[u8], options: &Lzma2Options, sizes: &[(usize, usize)]) {
    let expected = encode_with_sdk(data, options);
    for &(input_len, output_len) in sizes {
        let encoded = encode_in_pieces(data, options, input_len, output_len);
        assert!(
            encoded == expected,
            "{options:?}, {} bytes, input by {input_len}",
            data.len()
        );
    }
    assert!(decode(&expected, options) == data);
}

#[test]
fn output_equals_the_sdk_for_any_split() {
    let sizes = [(usize::MAX, 1 << 16), (4099, 777)];
    for options in [fast_options(), normal_options(1 << 12)] {
        for data in [
            Vec::new(),
            b"x".to_vec(),
            text(300_000),
            noise(200_000),
            mixed(400_000),
            [noise(70_000), text(200_000), noise(70_000)].concat(),
            // Chunks without compression between compressed ones.
            [text(300_000), noise(300_000), text(300_000)].concat(),
        ] {
            assert_equals_sdk(&data, &options, &sizes);
        }
    }
}

#[test]
fn output_equals_the_sdk_around_the_largest_chunk() {
    for options in [fast_options(), normal_options(1 << 16)] {
        for len in [
            MAX_CHUNK_SIZE,
            Lzma2ChunkCoder::MAX_INPUT,
            Lzma2ChunkCoder::MAX_INPUT + 1,
        ] {
            assert_equals_sdk(&vec![0; len], &options, &[(1 << 20, 1 << 16)]);
        }
    }
}

#[test]
fn output_equals_the_sdk_with_blocks() {
    for lzma2 in [fast_options(), normal_options(1 << 16)] {
        for (block_size, len) in [
            (1, 5),
            (1000, 999),
            (1000, 3000),
            (1000, 3001),
            (100_000, 350_000),
        ] {
            let options = lzma2.clone().with_block_size(block_size);
            assert_equals_sdk(&mixed(len), &options, &[(usize::MAX, 1 << 16), (333, 50)]);
        }
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn every_block_resets_the_dictionary() {
    let data = text(1000).repeat(3);
    let options = normal_options(1 << 16).with_block_size(1000);
    let encoded = encode_in_pieces(&data, &options, 100, 100);
    // The last byte is the end of the stream. The blocks have the same input.
    let block = &encoded[..(encoded.len() - 1) / 3];
    assert_eq!(block[0] >> 5, 7);
    assert_eq!(encoded, [block.repeat(3), vec![0]].concat());
}

#[test]
fn single_byte_buffers_give_the_same_output() {
    let data = mixed(100_000);
    assert_equals_sdk(&data, &fast_options(), &[(1, 1)]);
}

#[test]
fn thread_options_do_not_change_the_output() {
    let options = fast_options();
    let threads = options
        .clone()
        .with_num_block_threads_max(4)
        .with_num_total_threads(NonZeroU32::new(8).unwrap());
    let data = text(100_000);
    assert!(
        encode_in_pieces(&data, &options, 5000, 5000)
            == encode_in_pieces(&data, &threads, 5000, 5000)
    );
}

#[test]
fn chunks_are_stored_without_compression_in_the_same_cases_as_in_the_sdk() {
    // The zeros at the end save a few bytes, so that some of the sizes are close to the limit.
    for zeros in 0..60 {
        let data = [noise(300), vec![0; zeros]].concat();
        for options in [fast_options(), normal_options(1 << 16)] {
            assert_equals_sdk(&data, &options, &[(1 << 16, 1 << 16)]);
        }
    }
}

#[test]
fn a_long_run_of_better_matches_does_not_make_a_chunk_too_large() {
    let data = better_matches(MAX_CHUNK_SIZE - 5000, 9_000);
    assert_equals_sdk(&data, &fast_options(), &[(1 << 16, 1 << 16)]);
}

#[test]
fn output_appears_before_the_input_ends() {
    let mut encoder = Encoder::new(normal_options(1 << 16)).unwrap();
    let data = noise(Lzma2ChunkCoder::MAX_INPUT);
    let mut output = vec![0_u8; 1 << 17];
    let (consumed, written) = encoder
        .process(&data, &mut output, LzmaAction::Run)
        .unwrap();
    assert_eq!(consumed, data.len());
    assert!(written > 1 << 15);
    assert!(!encoder.is_finished());
}

#[test]
fn queues_stay_small() {
    let data = noise(1 << 20);
    let mut output = vec![0_u8; 1 << 16];
    let mut encoder = Encoder::new(fast_options()).unwrap();
    for _ in 0..6 {
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (consumed, written) = encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
            assert!(consumed != 0 || written != 0, "no progress and no error");
            rest = &rest[consumed..];
            assert!(encoder.inner.queued_memory() <= 3 * Lzma2ChunkCoder::MAX_INPUT);
        }
    }
}

#[test]
fn the_constructor_checks_the_options() {
    let lzma = LzmaOptions::builder()
        .literal_context_bits(LiteralContextBits::new(3).unwrap())
        .literal_pos_bits(LiteralPosBits::new(2).unwrap())
        .build();
    let options = Lzma2Options::default().with_lzma_options(lzma);
    assert_eq!(Encoder::new(options).err(), Some(Error::Param));
}

#[test]
fn failed_allocations_are_reported_by_the_constructor() {
    let options = normal_options(1 << 16);
    let mut count = 0;
    while let Err(error) = with_allocations(count, || Encoder::new(options.clone())) {
        assert_eq!(error, Error::Mem);
        count += 1;
    }
    assert!(count > 3);
}

#[test]
fn the_memory_estimate_covers_an_encoder() {
    let data = noise(Lzma2ChunkCoder::MAX_INPUT + 100_000);
    for options in [fast_options(), normal_options(1 << 12)] {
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
fn a_new_block_needs_no_more_sdk_memory() {
    let data = mixed(3500);
    let options = normal_options(1 << 16).with_block_size(1000);
    let mut encoder = Encoder::new(options.clone()).unwrap();
    let encoded = without_memory(|| {
        run_stream(&data, 700, 500, |input, output, action| {
            let result = encoder.process(input, output, action);
            (result, encoder.is_finished())
        })
    });
    assert!(encoded == encode_with_sdk(&data, &options));
}

#[test]
fn an_sdk_error_is_reported_by_every_later_call() {
    // With small blocks a later call has enough input to code again, if the error is not kept.
    let options = normal_options(1 << 16).with_block_size(1000);
    let mut encoder = Encoder::new(options).unwrap();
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
    let mut encoder = Encoder::new(normal_options(1 << 16)).unwrap();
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

#[test]
fn a_failed_update_leaves_the_old_options() {
    let data = text(2000);
    let old = normal_options(1 << 12);
    let new = LzmaOptions::builder()
        .dict_size(1 << 12)
        .unwrap()
        .literal_context_bits(LiteralContextBits::new(0).unwrap())
        .build();
    let new = Lzma2Options::default().with_lzma_options(new);
    let run = |allocations: Option<usize>| {
        let mut encoder = Encoder::new(old.clone()).unwrap();
        let mut output = vec![0_u8; 1 << 12];
        let (_, written) = encoder
            .process(&data[..1000], &mut output, LzmaAction::SyncFlush)
            .unwrap();
        assert!(encoder.is_flushed());
        let result = allocations
            .map(|count| with_allocations(count, || encoder.update_options(new.clone())));
        let (_, rest) = encoder
            .process(&data[1000..], &mut output[written..], LzmaAction::Finish)
            .unwrap();
        assert!(encoder.is_finished());
        output.truncate(written + rest);
        assert!(decode(&output, &old) == data);
        (output, result)
    };

    let (expected, _) = run(None);
    for count in 0..2 {
        let (encoded, result) = run(Some(count));
        assert_eq!(result, Some(Err(Error::Mem)));
        assert!(encoded == expected);
    }
    let (encoded, result) = run(Some(2));
    assert_eq!(result, Some(Ok(())));
    assert!(encoded != expected);
}
