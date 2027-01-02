//! Tests of the threaded decoder.

use std::num::NonZeroU32;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::blocks::{Room, Shared, Waited, Wanted};
use super::memory::{workers_memory, BlockMemory};
use super::{ThreadedDecoder, ThreadedDecoderOptions, MAX_THREADS, SEGMENT_SIZE};
use crate::coder::{StepState, BASE_MEMORY};
use crate::sdk::OutputQueue;
use crate::testing::alloc::{
    allocated_size, current_meter, limit_allocations, measure_memory, with_allocations,
};
use crate::testing::{mixed, noise};
use crate::xz::header::{
    block_header, block_header_size, stream_header, BlockHeader, BlockSizes, FilterFlags,
};
use crate::xz::index::Index;
use crate::xz::threaded::testing::{self, BlockHook, OpenOnDrop};
use crate::xz::Check;
use crate::{
    Decoder, DecoderOptions, Error, Filter, Lzma2Options, Lzma2Property, LzmaAction, LzmaOptions,
    Result, XzOptions,
};

const NO_LIMIT: u64 = u64::MAX;

fn xz_options(dict_size: u32, block_size: u64) -> XzOptions {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    XzOptions::default()
        .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma))
        .with_block_size(block_size)
        .with_force_write_sizes_in_header(true)
}

fn compress(data: &[u8], options: &XzOptions) -> Vec<u8> {
    crate::xz::compress(data, options).unwrap().compressed
}

/// Returns a file with blocks of `block_size` bytes that threads can decode.
fn file(data: &[u8], block_size: u64) -> Vec<u8> {
    compress(data, &xz_options(1 << 16, block_size))
}

fn options(threads: u32, limit: u64) -> ThreadedDecoderOptions {
    ThreadedDecoderOptions::new(DecoderOptions::new(), NonZeroU32::new(threads).unwrap())
        .with_threading_memory_limit(limit)
}

fn new_decoder(threads: u32) -> ThreadedDecoder {
    ThreadedDecoder::new(options(threads, NO_LIMIT)).unwrap()
}

/// Decodes until the decoder is finished or fails. Returns the output, also from before the error.
fn decode(
    decoder: &mut ThreadedDecoder,
    input: &[u8],
    input_len: usize,
    output_len: usize,
) -> (Vec<u8>, Result<()>) {
    let mut output = Vec::new();
    let mut buffer = vec![0; output_len];
    let mut offset = 0;
    while !decoder.is_finished() {
        let end = input.len().min(offset + input_len);
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        match decoder.process(&input[offset..end], &mut buffer, action) {
            Ok((consumed, written)) => {
                let progress = consumed != 0 || written != 0 || decoder.is_finished();
                assert!(progress, "no progress and no error");
                offset += consumed;
                output.extend_from_slice(&buffer[..written]);
            }
            Err(error) => return (output, Err(error)),
        }
    }
    (output, Ok(()))
}

fn decode_all(decoder: &mut ThreadedDecoder, input: &[u8]) -> (Vec<u8>, Result<()>) {
    decode(decoder, input, usize::MAX / 2, 1 << 16)
}

fn hold_blocks(
    decoder: &mut ThreadedDecoder,
    is_held: impl Fn(u64) -> bool + Send + Sync + 'static,
) -> OpenOnDrop {
    let (hook, gate) = testing::hold_blocks(is_held);
    decoder.driver.hook = Some(hook);
    gate
}

/// Returns the parsed header of the first block of a file.
fn first_header(file: &[u8]) -> BlockHeader {
    BlockHeader::parse(&file[12..], file[7]).unwrap()
}

/// Returns the offset of the block with this number, and of the index if there are fewer blocks.
fn block_offset(file: &[u8], number: usize) -> usize {
    let mut offset = 12;
    for _ in 0..number {
        if block_header_size(file[offset]).is_none() {
            break;
        }
        let header = BlockHeader::parse(&file[offset..], file[7]).unwrap();
        offset += (header.header_size() + super::input_size(&header).unwrap()) as usize;
    }
    offset
}

/// Returns the start of a stream without a check, with the header of a block with these sizes.
fn stream_start(compressed: u64, uncompressed: u64) -> Vec<u8> {
    let filters = FilterFlags::new(&[], Lzma2Property::new(0));
    let sizes = BlockSizes {
        compressed,
        uncompressed,
    };
    let header = block_header(&filters, Some(sizes));
    [stream_header(Check::None), header].concat()
}

#[test]
fn threads_start_only_for_blocks_with_sizes() {
    let data = mixed(100_000);
    let with_sizes = file(&data, 20_000);
    let without_sizes = compress(
        &data,
        &xz_options(1 << 16, 20_000).with_force_write_sizes_in_header(false),
    );
    for (input, threads, workers) in [
        (&with_sizes, 1, 0..=0),
        (&with_sizes, 3, 1..=3),
        (&without_sizes, 3, 0..=0),
    ] {
        let mut decoder = new_decoder(threads);
        assert!(decode_all(&mut decoder, input) == (data.clone(), Ok(())));
        assert!(workers.contains(&decoder.driver.workers.len()));
    }

    let mut decoder = new_decoder(3);
    let _gate = hold_blocks(&mut decoder, |_| true);
    let part = &with_sizes[..block_offset(&with_sizes, 3)];
    let result = decoder.process(part, &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((part.len(), 0)));
    assert_eq!(decoder.driver.workers.len(), 3);
    assert_eq!(decoder.driver.shared.block_count(), 3);
}

#[test]
fn a_block_gives_output_before_its_end() {
    let data = noise(400_000);
    let input = file(&data, 1 << 20);
    let mut decoder = new_decoder(2);
    let mut buffer = vec![0; data.len()];
    // The encoder stores this data in chunks of at most 64 KiB.
    let result = decoder.process(&input[..200_000], &mut buffer, LzmaAction::Run);
    let (consumed, mut written) = result.unwrap();
    assert_eq!(consumed, 200_000);
    // A call without input returns nothing when all input so far is decoded.
    loop {
        let result = decoder.process(&[], &mut buffer[written..], LzmaAction::Run);
        let (_, len) = result.unwrap();
        if len == 0 {
            break;
        }
        written += len;
    }
    let first_written = written;
    assert!(first_written >= 190_000, "{first_written} bytes");
    assert!(buffer[..first_written] == data[..first_written]);

    let (rest, result) = decode(&mut decoder, &input[200_000..], 1000, 1 << 16);
    assert_eq!(result, Ok(()));
    assert!(rest == data[first_written..]);
}

/// Returns a decoder with two threads and all input of `count` blocks. The first block has ended, and the
/// others are held until the gate is dropped.
fn decoder_with_one_block_done(input: &[u8], count: usize) -> (ThreadedDecoder, usize, OpenOnDrop) {
    let mut decoder = new_decoder(2);
    let (first_hook, first_gate) = testing::hold_blocks(|number| number == 0);
    let (other_hook, other_gate) = testing::hold_blocks(|number| number != 0);
    decoder.driver.hook = Some(Arc::new(move |number| {
        first_hook(number);
        other_hook(number);
    }));
    let end = block_offset(input, 2);
    let result = decoder.process(&input[..end], &mut [0; 100], LzmaAction::Run);
    assert_eq!(result, Ok((end, 0)));
    drop(first_gate);
    decoder.driver.shared.wait_until_unfinished(1);
    let rest = &input[end..block_offset(input, count)];
    let result = decoder.process(rest, &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((rest.len(), 0)));
    (decoder, end + rest.len(), other_gate)
}

#[test]
fn a_call_without_input_waits_only_if_the_last_one_had_room() {
    let data = mixed(20_000);
    let input = file(&data, 10_000);
    for is_filled in [false, true] {
        let (mut decoder, _, _gate) = decoder_with_one_block_done(&input, 2);
        let mut buffer = vec![0; data.len()];
        let mut first_len = 0;
        if is_filled {
            let result = decoder.process(&[], &mut buffer[..1000], LzmaAction::Run);
            assert_eq!(result, Ok((0, 1000)));
            first_len = 1000;
        } else {
            decoder.driver.was_output_filled = false;
        }
        let driver = &mut decoder.driver;
        driver.options.timeout = Some(Duration::ZERO);
        let mut deadline = None;
        let step = driver.decode(&[], &mut buffer[first_len..], false, false, &mut deadline);
        assert_eq!(step.written, 10_000 - first_len);
        // The deadline is set before the first wait.
        assert_eq!(deadline.is_none(), is_filled);
        let state = if is_filled {
            StepState::InProgress
        } else {
            StepState::TimedOut
        };
        assert!(step.state == state);
    }
}

#[test]
fn a_filled_output_is_returned_without_a_wait_for_the_next_block() {
    let data = mixed(40_000);
    let input = file(&data, 10_000);
    let (mut decoder, mut offset, gate) = decoder_with_one_block_done(&input, 3);
    decoder.driver.options.timeout = Some(Duration::from_secs(10));
    let start = Instant::now();
    let mut output = vec![0; 10_000];
    // The first call finds one more byte. The second one gets it, while the next block has no room.
    let (first, last) = output.split_at_mut(9999);
    for part in [first, last] {
        let result = decoder.process(&input[offset..], part, LzmaAction::Finish);
        let (consumed, written) = result.unwrap();
        assert_eq!(written, part.len());
        offset += consumed;
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(decoder.driver.was_output_filled);

    drop(gate);
    let (rest, result) = decode_all(&mut decoder, &input[offset..]);
    assert_eq!(result, Ok(()));
    output.extend(rest);
    assert!(output == data);
}

#[test]
fn all_waits_of_a_call_have_one_deadline() {
    let input = file(&mixed(10_000), 10_000);
    let mut decoder = new_decoder(2);
    let _gate = hold_blocks(&mut decoder, |_| true);
    let driver = &mut decoder.driver;
    driver.options.timeout = Some(Duration::from_millis(1));
    let old_deadline = Some(Instant::now());
    let mut deadline = old_deadline;
    let step = driver.decode(&input, &mut [0; 9], true, false, &mut deadline);
    assert!(step.state == StepState::TimedOut);
    assert_eq!(deadline, old_deadline);
}

#[test]
fn without_room_only_the_end_of_a_block_is_waited_for() {
    let room = Room {
        threads: 2,
        workers: 1,
        memory: NO_LIMIT,
    };
    for size in [0, 1] {
        let header = BlockHeader::parse(&stream_start(1, size)[12..], 0).unwrap();
        let memory = BlockMemory::new(&header).unwrap();
        let shared = Shared::new();
        shared.add_block(header, false, memory, room).unwrap();
        // No worker runs, so nothing can happen before the deadline.
        let deadline = Some(Instant::now());
        let waited = shared.wait_for_work(Wanted::EmptyQueue, room, true, false, deadline);
        let is_stuck = matches!(waited.unwrap(), Waited::Stuck);
        assert_eq!(is_stuck, size != 0);
    }
}

#[test]
fn an_ended_block_frees_the_list_of_its_input() {
    let input = file(&noise(100_000), 100_000);
    let mut decoder = new_decoder(2);
    let result = decoder.process(&input, &mut [], LzmaAction::Run);
    result.unwrap();
    let shared = Arc::clone(&decoder.driver.shared);
    shared.wait_until_unfinished(0);
    assert_eq!(shared.lock().blocks[0].input().capacity(), 0);
}

#[test]
fn a_slow_block_limits_the_blocks_in_memory() {
    const THREADS: usize = 3;
    let data = noise(100_000);
    let input = file(&data, 5000);
    let mut decoder = new_decoder(THREADS as u32);
    let gate = hold_blocks(&mut decoder, |number| number == 0);
    let mut offset = 0;
    // Without room for output the call ends when no more blocks fit.
    loop {
        let result = decoder.process(&input[offset..], &mut [], LzmaAction::Run);
        let (consumed, _) = result.unwrap();
        if consumed == 0 {
            break;
        }
        offset += consumed;
    }
    assert_eq!(decoder.driver.shared.block_count(), 2 * THREADS);
    drop(gate);
    let (output, result) = decode(&mut decoder, &input[offset..], 1 << 20, 777);
    assert!(output == data);
    assert_eq!(result, Ok(()));
}

#[test]
fn a_call_returns_after_the_timeout() {
    let data = mixed(50_000);
    let input = file(&data, 10_000);
    for timeout in [Duration::ZERO, Duration::from_millis(1)] {
        let mut decoder = ThreadedDecoder::new(options(2, NO_LIMIT).with_timeout(timeout)).unwrap();
        let gate = hold_blocks(&mut decoder, |_| true);
        let mut buffer = vec![0; 1000];
        let result = decoder.process(&input, &mut buffer, LzmaAction::Finish);
        let mut offset = result.unwrap().0;
        // Two blocks and the header of the third one.
        let header_size = first_header(&input).header_size() as usize;
        assert_eq!(offset, block_offset(&input, 2) + header_size);
        for action in [LzmaAction::Finish, LzmaAction::Run] {
            for output_len in [0, 1000] {
                let output = &mut buffer[..output_len];
                let result = decoder.process(&input[offset..], output, action);
                assert_eq!(result, Ok((0, 0)));
                assert!(!decoder.is_finished());
            }
        }

        drop(gate);
        let mut output = Vec::new();
        while !decoder.is_finished() {
            let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
            let (consumed, written) = result.unwrap();
            offset += consumed;
            output.extend_from_slice(&buffer[..written]);
        }
        assert!(output == data);
    }
}

#[test]
fn an_error_of_a_later_block_waits_for_the_blocks_before_it() {
    let data = mixed(60_000);
    let mut input = file(&data, 10_000);
    let middle = block_offset(&input, 2) + 100;
    input[middle] ^= 0x55;
    let expected = {
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0; data.len()];
        let (_, written) = decoder
            .process(&input, &mut output, LzmaAction::Finish)
            .unwrap();
        let error = decoder.process(&[], &mut [0], LzmaAction::Finish);
        output.truncate(written);
        (output, error.unwrap_err())
    };

    let mut decoder = new_decoder(3);
    let gate = hold_blocks(&mut decoder, |number| number == 0);
    let result = decoder.process(&input, &mut [], LzmaAction::Run);
    let (consumed, _) = result.unwrap();
    let shared = Arc::clone(&decoder.driver.shared);
    shared.wait_for(|state| {
        let last = state.blocks.back();
        last.is_some_and(|block| block.data.has_failed())
    });
    // Nothing that follows matters.
    assert_eq!(shared.block_count(), 3);
    assert_eq!(
        decoder.process(&input[consumed..], &mut [], LzmaAction::Run),
        Ok((0, 0))
    );

    drop(gate);
    let (output, result) = decode_all(&mut decoder, &input[consumed..]);
    assert!(output.starts_with(&data[..20_000]));
    if cfg!(not(feature = "sdk-9-20")) {
        assert!(output == expected.0);
    }
    assert_eq!(result, Err(expected.1.clone()));
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        assert_eq!(
            decoder.process(&input, &mut [0; 9], action),
            Err(expected.1.clone())
        );
    }
    assert!(shared.is_stopped());

    decoder.reset();
    decoder.driver.hook = None;
    assert!(decode_all(&mut decoder, &file(&data, 10_000)) == (data, Ok(())));
}

#[test]
fn no_block_is_added_after_a_failed_one() {
    let input = file(&mixed(1000), 1000);
    let memory = BlockMemory::new(&first_header(&input)).unwrap();
    let room = Room {
        threads: 2,
        workers: 2,
        memory: NO_LIMIT,
    };
    let shared = Shared::new();
    let add_block = || shared.add_block(first_header(&input), false, memory, room);
    add_block().unwrap();
    // The caller has seen no error before this.
    shared.fail_last_block(Error::Data);
    add_block().unwrap();
    assert_eq!(shared.block_count(), 1);
    assert!(shared.has_failed_block().unwrap());
}

/// Decodes with a hook in the workers.
fn decode_with_hook(input: &[u8], hook: BlockHook) -> (Vec<u8>, Result<()>) {
    let mut decoder = new_decoder(3);
    decoder.driver.hook = Some(hook);
    let decoded = decode_all(&mut decoder, input);
    if let Err(error) = &decoded.1 {
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let result = decoder.process(b"x", &mut [0; 9], action);
            assert_eq!(result, Err(error.clone()));
        }
        decoder.driver.hook = None;
        decoder.reset();
        assert_eq!(decode_all(&mut decoder, input).1, Ok(()));
    }
    decoded
}

#[test]
fn a_failed_allocation_in_a_worker_comes_after_the_blocks_before_it() {
    let data = mixed(210_000);
    let filters = [Filter::Delta { distance: 1 }];
    let input = compress(&data, &xz_options(1 << 16, 70_000).with_filters(&filters));
    for failing_block in [0, 2] {
        let mut count = 0;
        loop {
            let hook = move |number| {
                if number == failing_block {
                    limit_allocations(count);
                }
            };
            let (output, result) = decode_with_hook(&input, Arc::new(hook));
            if result.is_ok() {
                assert!(output == data);
                break;
            }
            assert_eq!(result, Err(Error::Mem));
            assert!(output.len() >= failing_block as usize * 70_000);
            assert!(data.starts_with(&output));
            count += 1;
        }
        // Every block has two output segments. The first one also needs a new decoder.
        assert!(count >= if failing_block == 0 { 4 } else { 2 }, "{count}");
    }
}

#[test]
fn a_failed_allocation_of_the_caller_comes_after_the_blocks_before_it() {
    let data = mixed(100_000);
    let with_sizes = file(&data, 20_000);
    let without_sizes = compress(
        &data,
        &xz_options(1 << 16, 20_000).with_force_write_sizes_in_header(false),
    );
    let input = [with_sizes, without_sizes].concat();
    let expected = data.repeat(2);
    let mut count = 0;
    loop {
        let mut decoder = new_decoder(2);
        let (output, result) = with_allocations(count, || decode_all(&mut decoder, &input));
        assert!(expected.starts_with(&output));
        if result.is_ok() {
            assert!(output == expected);
            break;
        }
        assert_eq!(result, Err(Error::Mem));
        // Every block with sizes needs one segment.
        assert_eq!(output.len(), count.min(5) * 20_000);
        count += 1;
    }
    // The direct mode needs the probabilities and the dictionary.
    assert_eq!(count, 7);
}

#[test]
fn a_panic_in_a_worker_is_an_error() {
    let input = file(&mixed(60_000), 10_000);
    for failing_block in [0, 1, 5] {
        let hook = move |number| {
            if number == failing_block {
                // Unlike `panic!` this prints nothing.
                resume_unwind(Box::new(()));
            }
        };
        let (_, result) = decode_with_hook(&input, Arc::new(hook));
        assert_eq!(result, Err(Error::Thread));
    }
}

#[test]
fn the_decoder_goes_on_without_threads_that_do_not_start() {
    let data = mixed(100_000);
    let input = file(&data, 10_000);
    for threads in 0..3 {
        let options = options(4, NO_LIMIT).with_timeout(Duration::ZERO);
        let mut decoder = ThreadedDecoder::new(options).unwrap();
        decoder.driver.spawns_left = threads;
        // The first blocks wait, so that the decoder needs more threads.
        let gate = hold_blocks(&mut decoder, |_| true);
        let result = decoder.process(&input, &mut [], LzmaAction::Run);
        let (consumed, _) = result.unwrap();
        assert_eq!(decoder.driver.workers.len(), threads);
        drop(gate);
        decoder.driver.options.timeout = None;
        let (output, result) = decode_all(&mut decoder, &input[consumed..]);
        assert_eq!(result, Ok(()));
        assert!(output == data);

        // The next stream tries to start threads again.
        decoder.driver.spawns_left = usize::MAX;
        decoder.reset();
        assert!(decode_all(&mut decoder, &input) == (data.clone(), Ok(())));
        assert_ne!(decoder.driver.workers.len(), 0);
    }
}

#[test]
fn a_reset_or_a_drop_stops_the_threads_in_a_block() {
    let data = mixed(3 << 20);
    let input = file(&data, 1 << 20);
    for len in [0, 13, 100, input.len() / 5, input.len() / 2, input.len()] {
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let mut decoder = new_decoder(3);
            decoder.process(&input[..len], &mut [0; 100], action).ok();
            let shared = Arc::clone(&decoder.driver.shared);
            decoder.reset();
            assert_eq!(Arc::strong_count(&shared), 1);
            assert_eq!((decoder.total_in(), decoder.total_out()), (0, 0));
            assert_eq!(decoder.progress(), (0, 0));

            decoder.process(&input[..len], &mut [0; 100], action).ok();
            let shared = Arc::clone(&decoder.driver.shared);
            drop(decoder);
            assert_eq!(Arc::strong_count(&shared), 1);
            assert_eq!(shared.error(), None);
        }
    }
}

#[test]
fn a_stopped_worker_leaves_its_block() {
    // The data decodes to much more than the worker writes at once.
    const PART_SIZE: usize = 1 << 20;
    const PART_COUNT: usize = 32;
    let lzma = LzmaOptions::default().with_dict_size(1 << 12).unwrap();
    let options = Lzma2Options::default().with_lzma_options(lzma);
    let part = crate::lzma2::compress(&[0; PART_SIZE], &options).unwrap();
    // Every part starts with a new dictionary and ends with a zero byte.
    let chunks = part.compressed.split_last().unwrap().1;
    let data = [&chunks.repeat(PART_COUNT)[..], &[0]].concat();
    let size = (PART_COUNT * PART_SIZE) as u64;
    let input = [stream_start(data.len() as u64, size), data].concat();
    let mut decoder = new_decoder(2);
    decoder.process(&input, &mut [], LzmaAction::Run).unwrap();
    let shared = Arc::clone(&decoder.driver.shared);
    shared.wait_for_progress(0);
    drop(decoder);
    assert!(shared.progress().output < size);
}

#[test]
fn progress_follows_the_workers() {
    let data = mixed(100_000);
    let input = file(&data, 10_000);
    let mut decoder = new_decoder(2);
    let gate = hold_blocks(&mut decoder, |_| true);
    let consumed = block_offset(&input, 2);
    let result = decoder.process(&input[..consumed], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((consumed, 0)));
    // The caller has read only the headers.
    let headers_size = 12 + 2 * first_header(&input).header_size();
    assert_eq!(decoder.progress(), (headers_size, 0));

    drop(gate);
    decoder.driver.shared.wait_until_unfinished(0);
    let (input_done, output_done) = decoder.progress();
    assert_eq!((input_done, output_done), (consumed as u64, 20_000));
    assert_eq!(decoder.total_out(), 0);

    let mut last = (input_done, output_done);
    let mut buffer = [0; 1000];
    let mut offset = consumed;
    while !decoder.is_finished() {
        let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
        offset += result.unwrap().0;
        let now = decoder.progress();
        assert!(now.0 >= last.0 && now.1 >= last.1);
        assert!(now.0 <= decoder.total_in() && now.1 >= decoder.total_out());
        last = now;
    }
    assert_eq!(last, (input.len() as u64, data.len() as u64));
}

#[test]
fn an_error_keeps_the_progress() {
    let data = mixed(40_000);
    let mut input = file(&data, 10_000);
    let last = block_offset(&input, 3);
    input[last + 100] ^= 0x55;
    let mut decoder = new_decoder(2);
    let gate = hold_blocks(&mut decoder, |number| number == 3);
    let mut output = vec![0; data.len()];
    let result = decoder.process(&input, &mut output[..30_000], LzmaAction::Run);
    let (consumed, _) = result.unwrap();
    decoder.driver.shared.wait_until_unfinished(1);
    let before = decoder.progress();
    assert!(before.0 >= last as u64 && before.1 >= 30_000);

    drop(gate);
    let (_, result) = decode_all(&mut decoder, &input[consumed..]);
    assert_eq!(result, Err(Error::Data));
    let after = decoder.progress();
    assert!(after.0 >= before.0 && after.1 >= before.1);
    assert!(after.0 <= decoder.total_in() && after.1 >= decoder.total_out());
}

#[test]
fn an_idle_decoder_keeps_its_dictionary() {
    let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_sizes = Arc::clone(&sizes);
    let mut decoder = new_decoder(2);
    decoder.driver.hook = Some(Arc::new(move |_| {
        hook_sizes.lock().unwrap().push(allocated_size());
    }));
    let block = file(&mixed(5000), 5000);
    for _ in 0..4 {
        // Every block ends before the next one starts, so there is only one worker.
        let mut offset = 0;
        while offset < block.len() {
            let result = decoder.process(&block[offset..], &mut [0; 5000], LzmaAction::Run);
            offset += result.unwrap().0;
        }
    }
    assert_eq!(decoder.driver.workers.len(), 1);
    let sizes = sizes.lock().unwrap();
    assert_eq!(sizes.len(), 4);
    assert!(sizes[1] > sizes[0]);
    assert!(sizes[1..].iter().all(|size| *size == sizes[1]));
}

/// Returns the memory for a block and this many workers.
fn need(header: &BlockHeader, workers: usize) -> u64 {
    BASE_MEMORY + workers_memory(workers) + BlockMemory::new(header).unwrap().total()
}

/// Decodes with threads that count their memory together with this one, and drops the output.
fn measure(
    options: ThreadedDecoderOptions,
    input: &[u8],
    input_len: usize,
    is_slow: bool,
) -> (Result<u64>, u64, u64) {
    let mut buffer = vec![0; 3000];
    let ((result, usage), used) = measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(ThreadedDecoder::new(options).unwrap());
        decoder.driver.hook = Some(Arc::new(move |_| meter.join()));
        let mut offset = 0;
        let mut usage = 0;
        let mut run = || loop {
            if decoder.is_finished() {
                return Ok(decoder.total_out());
            }
            let end = input.len().min(offset + input_len);
            let action = if end == input.len() {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            if is_slow {
                // Without room for output the queue gets as long as it can.
                while offset < end {
                    let result = decoder.process(&input[offset..end], &mut [], LzmaAction::Run);
                    match result?.0 {
                        0 => break,
                        consumed => offset += consumed,
                    }
                }
                decoder.driver.shared.wait_until_idle();
            }
            let (consumed, _) = decoder.process(&input[offset..end], &mut buffer, action)?;
            offset += consumed;
            usage = usage.max(decoder.memory_usage());
        };
        (run(), usage)
    });
    (result, usage, used)
}

#[test]
fn the_memory_stays_below_both_limits() {
    let data = mixed(400_000);
    let delta = [Filter::Delta { distance: 1 }];
    let parts = [
        compress(&data, &xz_options(1 << 16, 100_000)),
        compress(&data, &xz_options(1 << 20, 70_000)),
        compress(&data, &xz_options(1 << 12, 3000).with_filters(&delta)),
        compress(
            &data,
            &xz_options(1 << 18, 200_000).with_force_write_sizes_in_header(false),
        ),
        compress(&data, &xz_options(1 << 14, 300_000).with_filters(&delta)),
    ];
    let input = parts.concat();
    let size = 5 * data.len() as u64;
    let largest = parts.iter().map(|part| first_header(part).memory_usage());
    let hard = largest.max().unwrap();
    let one_block = need(&first_header(&parts[1]), 1);
    let few = [one_block, 2 * one_block];
    let all = [hard, one_block + 100_000, 4 * one_block];

    for (is_slow, soft_limits) in [(false, &all[..]), (true, &few[..])] {
        for input_len in [1000, input.len()] {
            for &soft in soft_limits {
                let options = options(4, soft);
                let (result, usage, used) = measure(options, &input, input_len, is_slow);
                let context = format!("{soft} bytes, slow: {is_slow}, input by {input_len}");
                assert_eq!(result, Ok(size), "{context}");
                assert!(used <= soft, "{context}: {used} bytes");
                assert!(usage <= soft, "{context}: {usage} bytes in the estimate");
            }

            let decoder_options = DecoderOptions::new().with_memory_limit(hard);
            let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(4).unwrap());
            let (result, usage, used) = measure(options, &input, input_len, is_slow);
            assert_eq!(result, Ok(size));
            assert!(used <= hard && usage <= hard, "{used}, {usage} of {hard}");
        }
    }
}

/// Returns a block without a check that has one stored byte. `dictionary` is the property from its header.
fn one_byte_block(dictionary: u8, has_sizes: bool) -> Vec<u8> {
    let filters = FilterFlags::new(&[], Lzma2Property::new(dictionary));
    let sizes = BlockSizes {
        compressed: 5,
        uncompressed: 1,
    };
    let mut block = block_header(&filters, has_sizes.then_some(sizes));
    block.extend([1, 0, 0, b'x', 0, 0, 0, 0]);
    block
}

#[test]
fn idle_decoders_of_larger_blocks_do_not_add_up() {
    // The dictionaries have from 16 MiB down to 4 KiB.
    let blocks: Vec<_> = (0..=24)
        .rev()
        .map(|size| one_byte_block(size, true))
        .collect();
    let limit = need(&BlockHeader::parse(&blocks[0], 0).unwrap(), 1);
    let stream = stream_header(Check::None);
    for threads in [2, 16] {
        let ((workers, usage), used) = measure_memory(|| {
            let meter = current_meter().unwrap();
            let mut decoder = Box::new(new_decoder(threads));
            decoder.driver.hook = Some(Arc::new(move |_| meter.join()));
            decoder.process(&stream, &mut [], LzmaAction::Run).unwrap();
            let mut usage = 0;
            for block in &blocks {
                let result = decoder.process(block, &mut [], LzmaAction::Run);
                assert_eq!(result, Ok((block.len(), 0)));
                usage = usage.max(decoder.memory_usage());
                decoder.driver.shared.wait_until_unfinished(0);
                let result = decoder.process(&[], &mut [0], LzmaAction::Run);
                assert_eq!(result, Ok((0, 1)));
                usage = usage.max(decoder.memory_usage());
            }
            (decoder.driver.workers.len(), usage)
        });
        assert_eq!(workers, 1);
        assert!(
            used <= limit && usage <= limit,
            "{used}, {usage} of {limit}"
        );
    }
}

/// Starts `workers` threads with small blocks, fills the queue, and then decodes `last`. Returns the
/// number of workers after that and the most memory used.
fn measure_after_small_blocks(
    threads: usize,
    workers: usize,
    limit: u64,
    last: &[u8],
) -> (usize, u64) {
    let small = one_byte_block(0, true);
    let start = [&stream_header(Check::None)[..], &small.repeat(workers)].concat();
    let decoder_options = DecoderOptions::new().with_memory_limit(limit);
    let thread_count = NonZeroU32::new(threads as u32).unwrap();
    let options = ThreadedDecoderOptions::new(decoder_options, thread_count);
    let (hook, gate) = testing::hold_blocks(|_| true);
    let mut output = vec![0; 3 * threads];
    measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(ThreadedDecoder::new(options).unwrap());
        decoder.driver.hook = Some(Arc::new(move |number| {
            meter.join();
            hook(number);
        }));
        let result = decoder.process(&start, &mut [], LzmaAction::Run);
        assert_eq!(result, Ok((start.len(), 0)));
        assert_eq!(decoder.driver.workers.len(), workers);
        drop(gate);
        for _ in workers..2 * threads {
            decoder.driver.shared.wait_until_unfinished(0);
            let result = decoder.process(&small, &mut [], LzmaAction::Run);
            assert_eq!(result, Ok((small.len(), 0)));
        }
        assert_eq!(decoder.driver.shared.block_count(), 2 * threads);

        let mut input = last;
        while !input.is_empty() {
            let result = decoder.process(input, &mut output, LzmaAction::Run);
            input = &input[result.unwrap().0..];
            assert!(decoder.memory_usage() <= limit);
        }
        decoder.driver.shared.wait_until_unfinished(0);
        decoder.driver.workers.len()
    })
}

#[test]
fn idle_workers_count_for_both_limits() {
    let large = one_byte_block(24, true);
    let without_sizes = one_byte_block(24, false);
    let header = BlockHeader::parse(&large, 0).unwrap();
    let direct = header.memory_usage();
    for threads in [16, 128] {
        for (last, limit, workers) in [
            (&large, need(&header, threads), threads),
            // Without the other workers it fits.
            (&large, need(&header, 1), 1),
            (&without_sizes, direct + workers_memory(threads), threads),
            (&without_sizes, direct, 0),
        ] {
            let (left, used) = measure_after_small_blocks(threads, threads, limit, last);
            assert_eq!(left, workers);
            // Threads that start and exit free some bytes without counting them.
            let uncounted = 256 * (threads - workers) as u64;
            assert!(
                used <= limit + uncounted,
                "{threads} threads: {used} of {limit}"
            );
        }

        // One worker can fill the queue too.
        let limit = need(&header, 1);
        let (left, used) = measure_after_small_blocks(threads, 1, limit, &large);
        assert_eq!(left, 1);
        assert!(used <= limit, "{threads} threads: {used} of {limit}");
    }
}

#[test]
fn a_drained_block_leaves_no_memory_behind() {
    // The list of the output segments is larger than what the direct mode has to spare.
    let data = vec![0; 8 << 20];
    let block_options = xz_options(1 << 12, data.len() as u64).with_check(Check::None);
    let first = compress(&data, &block_options);
    let first = &first[..block_offset(&first, 1)];
    let last = one_byte_block(24, false);
    let limit = BlockHeader::parse(&last, 0).unwrap().memory_usage();
    let decoder_options = DecoderOptions::new().with_memory_limit(limit);
    let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(2).unwrap());
    let mut output = vec![0; 1 << 16];
    let (usage, used) = measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(ThreadedDecoder::new(options).unwrap());
        decoder.driver.hook = Some(Arc::new(move |_| meter.join()));
        let mut input = first;
        while !input.is_empty() {
            let result = decoder.process(input, &mut [], LzmaAction::Run);
            input = &input[result.unwrap().0..];
        }
        assert_eq!(decoder.driver.workers.len(), 1);
        // The whole output must be in one list.
        decoder.driver.shared.wait_until_unfinished(0);
        while decoder.total_out() < data.len() as u64 {
            let result = decoder.process(&[], &mut output, LzmaAction::Run);
            assert_ne!(result.unwrap().1, 0);
        }

        let mut input = &last[..];
        while !input.is_empty() {
            let result = decoder.process(input, &mut output, LzmaAction::Run);
            input = &input[result.unwrap().0..];
        }
        assert_eq!(decoder.total_out(), data.len() as u64 + 1);
        assert_eq!(decoder.driver.workers.len(), 0);
        decoder.memory_usage()
    });
    assert!(
        used <= limit && usage <= limit,
        "{used}, {usage} of {limit}"
    );
}

/// Checks that a decoder that has failed uses no more memory than it says.
fn assert_no_memory_left(decoder: &mut ThreadedDecoder) {
    assert_eq!(decoder.driver.workers.len(), 0);
    assert_eq!(decoder.memory_usage(), BASE_MEMORY);
    decoder.driver.hook = None;
    let used = current_meter().unwrap().used_size();
    assert!(used <= BASE_MEMORY, "{used} bytes");
    assert_eq!(decoder.set_memory_limit(BASE_MEMORY), Ok(()));
}

#[test]
fn an_error_frees_the_idle_decoders() {
    let data = mixed(40_000);
    let mut input = file(&data, 10_000);
    // Only after the last block no other one can use the idle decoders.
    let last = block_offset(&input, 3) + 100;
    input[last] ^= 0x55;
    let mut output = vec![0; data.len()];
    measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(new_decoder(2));
        decoder.driver.hook = Some(Arc::new(move |_| meter.join()));
        let mut offset = 0;
        let error = loop {
            match decoder.process(&input[offset..], &mut output, LzmaAction::Finish) {
                Ok((consumed, _)) => offset += consumed,
                Err(error) => break error,
            }
        };
        assert_eq!(error, Error::Data);
        assert_no_memory_left(&mut decoder);
    });
}

#[test]
fn an_error_waits_for_the_workers_of_later_blocks() {
    // The first block has a control byte that does not exist, the second one a dictionary of 16 MiB.
    let mut bad = one_byte_block(0, true);
    let header_size = bad.len() - 8;
    bad[header_size] = 3;
    let input = [
        &stream_header(Check::None)[..],
        &bad,
        &one_byte_block(24, true),
    ]
    .concat();
    measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(new_decoder(2));
        let shared = Arc::clone(&decoder.driver.shared);
        let (hook, gate) = testing::hold_blocks(|number| number == 0);
        decoder.driver.hook = Some(Arc::new(move |number| {
            meter.join();
            hook(number);
            // The worker has the block, and allocates the dictionary when nobody wants it any more.
            while number == 1 && !shared.is_stopped() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }));
        let result = decoder.process(&input, &mut [], LzmaAction::Run);
        assert_eq!(result, Ok((input.len(), 0)));
        let shared = Arc::clone(&decoder.driver.shared);
        // The first worker is at the gate. Without the block of the other one nothing would be allocated.
        shared.wait_until_taken();
        drop(gate);
        let result = decoder.process(&[], &mut [0; 9], LzmaAction::Finish);
        assert_eq!(result, Err(Error::Data));
        drop(shared);
        assert_no_memory_left(&mut decoder);
    });
}

#[test]
fn an_error_frees_the_output_that_was_not_written() {
    let data = noise(200_000);
    let input = file(&data, 100_000);
    measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(new_decoder(2));
        let (hook, gate) = testing::hold_blocks(|number| number == 1);
        decoder.driver.hook = Some(Arc::new(move |number| {
            meter.join();
            hook(number);
            if number == 1 {
                resume_unwind(Box::new(()));
            }
        }));
        let end = block_offset(&input, 2);
        let result = decoder.process(&input[..end], &mut [], LzmaAction::Run);
        assert_eq!(result, Ok((end, 0)));
        decoder.driver.shared.wait_until_unfinished(1);
        let result = decoder.process(&[], &mut [0; 9], LzmaAction::Run);
        assert_eq!(result, Ok((0, 9)));
        assert!(!decoder.driver.draining.is_empty());

        drop(gate);
        decoder.driver.shared.wait_for_error();
        let result = decoder.process(&[], &mut [0; 9], LzmaAction::Run);
        assert_eq!(result, Ok((0, 9)));
        let result = decoder.process(&[], &mut [0; 9], LzmaAction::Run);
        assert_eq!(result, Err(Error::Thread));
        assert_no_memory_left(&mut decoder);
    });
}

#[test]
fn the_number_of_threads_has_an_upper_bound() {
    const BLOCKS: usize = MAX_THREADS + 20;
    let input = [
        stream_header(Check::None),
        one_byte_block(0, true).repeat(BLOCKS),
    ]
    .concat();
    // The last blocks wait for a thread, and no thread ends its block before the gate opens.
    let options = options(u32::MAX, NO_LIMIT).with_timeout(Duration::ZERO);
    let mut decoder = ThreadedDecoder::new(options).unwrap();
    let gate = hold_blocks(&mut decoder, |_| true);
    let (mut offset, _) = decoder.process(&input, &mut [], LzmaAction::Run).unwrap();
    assert_eq!(decoder.driver.workers.len(), MAX_THREADS);
    assert_eq!(decoder.driver.shared.block_count(), MAX_THREADS);
    drop(gate);
    decoder.driver.options.timeout = None;
    let mut output = Vec::new();
    while output.len() < BLOCKS {
        let mut buffer = [0; 100];
        let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Run);
        let (consumed, written) = result.unwrap();
        offset += consumed;
        output.extend_from_slice(&buffer[..written]);
    }
    assert_eq!(output, [b'x'; BLOCKS]);
    assert_eq!(decoder.driver.workers.len(), MAX_THREADS);
}

#[test]
fn a_block_that_waits_for_the_direct_mode_uses_no_memory() {
    let small = one_byte_block(0, true);
    let limit = need(&BlockHeader::parse(&small, 0).unwrap(), 1);
    let large = one_byte_block(24, true);
    let input = [&stream_header(Check::None)[..], &small, &large].concat();
    let mut decoder = ThreadedDecoder::new(options(2, limit)).unwrap();
    let _gate = hold_blocks(&mut decoder, |_| true);
    let result = decoder.process(&input, &mut [], LzmaAction::Run);
    // Only the header of the second block is read.
    let (consumed, _) = result.unwrap();
    assert!(consumed > input.len() - large.len() && consumed < input.len());
    let usage = decoder.memory_usage();
    assert!(usage <= limit, "{usage} of {limit}");
}

#[test]
fn the_need_of_the_next_block_counts_after_the_error() {
    let small = one_byte_block(0, true);
    let limit = need(&BlockHeader::parse(&small, 0).unwrap(), 1);
    let large = one_byte_block(24, true);
    let required = BlockHeader::parse(&large, 0).unwrap().memory_usage();
    let input = [&stream_header(Check::None)[..], &small, &large].concat();
    let decoder_options = DecoderOptions::new().with_memory_limit(limit);
    let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(2).unwrap());
    let mut decoder = ThreadedDecoder::new(options).unwrap();
    let gate = hold_blocks(&mut decoder, |_| true);
    let (consumed, _) = decoder.process(&input, &mut [], LzmaAction::Run).unwrap();
    let usage = decoder.memory_usage();
    assert!(usage <= limit, "{usage} of {limit}");
    drop(gate);

    let mut output = [0; 9];
    let result = decoder.process(&input[consumed..], &mut output, LzmaAction::Run);
    assert_eq!(result, Ok((0, 1)));
    let usage = decoder.memory_usage();
    assert!(usage <= limit, "{usage} of {limit}");

    let error = Error::MemoryLimit { required, limit };
    let result = decoder.process(&input[consumed..], &mut output, LzmaAction::Run);
    assert_eq!(result, Err(error));
    assert_eq!(decoder.memory_usage(), required);
    decoder.set_memory_limit(required).unwrap();
    let result = decoder.process(&input[consumed..], &mut output, LzmaAction::Run);
    assert_eq!(result, Ok((input.len() - consumed, 1)));

    // It does not count when it only waits again.
    let _gate = hold_blocks(&mut decoder, |_| true);
    let result = decoder.process(&input[12..], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((consumed - 12, 0)));
    let usage = decoder.memory_usage();
    assert!(usage <= limit, "{usage} of {limit}");
}

#[test]
fn the_memory_limit_comes_after_the_last_byte_of_the_block_before() {
    let small = one_byte_block(0, true);
    let limit = need(&BlockHeader::parse(&small, 0).unwrap(), 1);
    let large = one_byte_block(24, true);
    let required = BlockHeader::parse(&large, 0).unwrap().memory_usage();
    let input = [&stream_header(Check::None)[..], &small, &large].concat();
    let decoder_options = DecoderOptions::new().with_memory_limit(limit);
    let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(2).unwrap());
    let mut decoder = ThreadedDecoder::new(options).unwrap();
    let (consumed, _) = decoder.process(&input, &mut [], LzmaAction::Run).unwrap();
    decoder.driver.shared.wait_until_unfinished(0);

    let rest = &input[consumed..];
    for _ in 0..2 {
        let result = decoder.process(rest, &mut [], LzmaAction::Finish);
        assert_eq!(result, Err(Error::OutputEof));
    }
    let result = decoder.process(rest, &mut [0; 9], LzmaAction::Finish);
    assert_eq!(result, Ok((0, 1)));
    let result = decoder.process(rest, &mut [], LzmaAction::Finish);
    assert_eq!(result, Err(Error::MemoryLimit { required, limit }));
}

#[test]
fn a_thread_gets_the_memory_of_the_direct_mode() {
    let without_sizes = one_byte_block(24, false);
    let with_sizes = one_byte_block(24, true);
    let limit = need(&BlockHeader::parse(&with_sizes, 0).unwrap(), 1);
    let input = [&stream_header(Check::None)[..], &without_sizes, &with_sizes].concat();
    let decoder_options = DecoderOptions::new().with_memory_limit(limit);
    let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(2).unwrap());
    let (usage, used) = measure_memory(|| {
        let meter = current_meter().unwrap();
        let mut decoder = Box::new(ThreadedDecoder::new(options).unwrap());
        decoder.driver.hook = Some(Arc::new(move |_| meter.join()));
        let mut rest = &input[..];
        while !rest.is_empty() {
            let result = decoder.process(rest, &mut [0; 9], LzmaAction::Run);
            rest = &rest[result.unwrap().0..];
        }
        decoder.driver.shared.wait_until_unfinished(0);
        assert_eq!(decoder.driver.workers.len(), 1);
        decoder.memory_usage()
    });
    assert!(
        used <= limit && usage <= limit,
        "{used}, {usage} of {limit}"
    );
}

#[test]
fn a_failed_block_that_no_worker_has_taken_needs_no_decoder() {
    let block = one_byte_block(24, true);
    let header = BlockHeader::parse(&block, 0).unwrap();
    let memory = BlockMemory::new(&header).unwrap();
    let room = Room {
        threads: 1,
        workers: 1,
        memory: NO_LIMIT,
    };
    let shared = Shared::new();
    shared.add_block(header, false, memory, room).unwrap();
    shared.fail_last_block(Error::Mem);
    assert!(matches!(shared.take_job(), Some((0, None))));
}

#[test]
fn blocks_that_do_not_fit_use_the_direct_mode() {
    // All blocks have the same size.
    let data = noise(60_000);
    let input = file(&data, 20_000);
    let header = first_header(&input);
    let memory = need(&header, 1);
    for (limit, has_threads) in [(0, false), (memory - 1, false), (memory, true)] {
        let mut decoder = ThreadedDecoder::new(options(3, limit)).unwrap();
        assert!(decode_all(&mut decoder, &input) == (data.clone(), Ok(())));
        assert_eq!(decoder.driver.workers.len(), usize::from(has_threads));

        let decoder_options = DecoderOptions::new().with_memory_limit(limit);
        let options = ThreadedDecoderOptions::new(decoder_options, NonZeroU32::new(3).unwrap());
        let mut decoder = ThreadedDecoder::new(options).unwrap();
        let (_, result) = decode_all(&mut decoder, &input);
        let required = header.memory_usage();
        if limit < required {
            assert_eq!(result, Err(Error::MemoryLimit { required, limit }));
        } else {
            assert_eq!(result, Ok(()));
        }
    }
}

#[test]
fn idle_decoders_give_up_their_memory() {
    let small_data = mixed(10_000);
    let small = file(&small_data, 10_000);
    let data = mixed(200_000);
    let large = compress(&data, &xz_options(1 << 18, 200_000));
    let large_options = xz_options(1 << 18, 200_000).with_force_write_sizes_in_header(false);
    let without_sizes = compress(&data, &large_options);
    let header = first_header(&large);
    let thread_limit = need(&header, 1);
    let direct_limit = first_header(&without_sizes).memory_usage();
    for (limit, next, workers) in [(thread_limit, &large, 1), (direct_limit, &without_sizes, 0)] {
        let mut decoder = ThreadedDecoder::new(options(3, limit)).unwrap();
        let mut output = vec![0; small_data.len()];
        let mut offset = 0;
        while offset < small.len() {
            let result = decoder.process(&small[offset..], &mut output, LzmaAction::Run);
            offset += result.unwrap().0;
        }
        assert_eq!(decoder.driver.workers.len(), 1);
        let usage = |file, workers| first_header(file).memory_usage() + workers_memory(workers);
        assert_eq!(decoder.memory_usage(), usage(&small, 1));
        assert!(decode_all(&mut decoder, next) == (data.clone(), Ok(())));
        assert_eq!(decoder.memory_usage(), usage(next, workers));
        assert_eq!(
            decoder.progress(),
            (decoder.total_in(), decoder.total_out())
        );
    }
}

#[test]
fn sizes_in_a_header_allocate_nothing() {
    let huge = 1 << 60;
    for sizes in [(huge, huge), (1 << 40, 1 << 40), (100, huge), (huge, 100)] {
        // Two blocks cannot follow each other here, so this is all of the file.
        let input = [&stream_start(sizes.0, sizes.1)[..], &[1, 0, 0, b'x']].concat();
        for soft in [NO_LIMIT, 1 << 20] {
            let (result, _, used) = measure(options(4, soft), &input, input.len(), false);
            assert_eq!(result, Err(Error::InputEof), "{sizes:?}");
            assert!(used < 1 << 18, "{sizes:?}: {used} bytes");
        }
    }
}

#[test]
fn the_data_of_a_block_is_allocated_when_it_arrives() {
    let mut decoder = new_decoder(2);
    let input = stream_start(1 << 30, 1 << 30);
    decoder.process(&input, &mut [], LzmaAction::Run).unwrap();
    // Every piece is a stored chunk with one byte.
    for _ in 0..1000 {
        for byte in [1, 0, 0, b'x'] {
            let result = decoder.process(&[byte], &mut [], LzmaAction::Run);
            assert_eq!(result, Ok((1, 0)));
        }
    }
    decoder.driver.shared.wait_until_idle();
    assert!(decoder.driver.shared.data_capacity() <= 2 * SEGMENT_SIZE);
    assert_eq!(decoder.progress().1, 1000);
}

#[test]
fn blocks_without_data_end() {
    // The end of the LZMA2 data with its padding.
    let header = stream_start(1, 0);
    let block = [&header[12..], &[0; 4]].concat();
    let mut index = Index::new();
    for _ in 0..20 {
        index.push(header.len() as u64 - 12 + 1, 0).unwrap();
    }
    let mut end = OutputQueue::new();
    index.write(Check::None, &mut end).unwrap();
    let mut end_bytes = vec![0; end.len()];
    end.drain(&mut end_bytes);
    let input = [&header[..12], &block.repeat(20), &end_bytes].concat();
    for (input_len, output_len) in [(input.len(), 10), (1, 1)] {
        let decoded = decode(&mut new_decoder(3), &input, input_len, output_len);
        assert_eq!(decoded, (Vec::new(), Ok(())));
    }
    // Even without room for output all blocks can go.
    let mut decoder = new_decoder(3);
    let result = decoder.process(&input, &mut [], LzmaAction::Finish);
    assert_eq!(result, Ok((input.len(), 0)));
    assert!(decoder.is_finished());
}
