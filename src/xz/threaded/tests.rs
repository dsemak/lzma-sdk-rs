use std::num::NonZeroU32;
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::options::check_options;
use super::worker::BlockHook;
use super::{ThreadedEncoder, ThreadedOptions, SEGMENT_SIZE};
use crate::encode::testing::{
    branch_heavy_data, mixed, noise, run_stream, supported_filters, text,
};
use crate::lzma::{Algorithm, LiteralContextBits, MatchFinder};
use crate::lzma2::encoder_memory;
use crate::test_alloc::{
    allocated_size, limit_allocations, refuse_large_allocations, with_allocations,
};
use crate::xz::encoder::max_queued_input;
use crate::xz::Check;
use crate::{
    Decoder, Encoder, Error, Filter, Lzma2Options, LzmaAction, LzmaOptions, LzmaOptionsBuilder,
    Result, XzOptions,
};

/// The methods that both encoders have.
trait AnyEncoder {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)>;
    fn is_flushed(&self) -> bool;
    fn is_finished(&self) -> bool;
    fn update(&mut self, lzma2: &Lzma2Options, filters: &[Filter]) -> Result<()>;
}

macro_rules! impl_any_encoder {
    ($($encoder:ty),*) => {$(
        impl AnyEncoder for $encoder {
            fn process(
                &mut self,
                input: &[u8],
                output: &mut [u8],
                action: LzmaAction,
            ) -> Result<(usize, usize)> {
                self.process(input, output, action)
            }

            fn is_flushed(&self) -> bool {
                self.is_flushed()
            }

            fn is_finished(&self) -> bool {
                self.is_finished()
            }

            fn update(&mut self, lzma2: &Lzma2Options, filters: &[Filter]) -> Result<()> {
                self.update_filters(lzma2.clone(), filters)
            }
        }
    )*};
}

impl_any_encoder!(Encoder, ThreadedEncoder);

/// Passes `input` with `action` to the encoder until the action is complete.
fn write(
    encoder: &mut dyn AnyEncoder,
    mut input: &[u8],
    action: LzmaAction,
    output_len: usize,
    encoded: &mut Vec<u8>,
) {
    let mut output = vec![0; output_len];
    loop {
        let (consumed, written) = encoder.process(input, &mut output, action).unwrap();
        input = &input[consumed..];
        encoded.extend_from_slice(&output[..written]);
        let is_done = match action {
            LzmaAction::Run => input.is_empty(),
            LzmaAction::Finish => encoder.is_finished(),
            _ => encoder.is_flushed(),
        };
        if is_done {
            assert!(input.is_empty());
            return;
        }
        assert!(consumed != 0 || written != 0, "no progress and no error");
    }
}

fn lzma2_from(builder: LzmaOptionsBuilder) -> Lzma2Options {
    Lzma2Options::default().with_lzma_options(builder.build())
}

fn fast_lzma() -> LzmaOptionsBuilder {
    LzmaOptions::builder()
        .algorithm(Algorithm::Fast)
        .match_finder(MatchFinder::HashChain4)
        .dict_size(1 << 16)
        .unwrap()
}

fn normal_lzma2() -> Lzma2Options {
    lzma2_from(LzmaOptions::builder().dict_size(1 << 14).unwrap())
}

fn options_with(block_size: u64) -> XzOptions {
    XzOptions::default()
        .with_lzma2_options(lzma2_from(fast_lzma()))
        .with_block_size(block_size)
}

fn threaded(options: &XzOptions, threads: u32) -> ThreadedOptions {
    ThreadedOptions::new(options.clone(), NonZeroU32::new(threads).unwrap())
}

fn new_encoder(options: &XzOptions, threads: u32) -> ThreadedEncoder {
    ThreadedEncoder::new(threaded(options, threads)).unwrap()
}

fn encode_with_one_thread(data: &[u8], options: &XzOptions) -> Vec<u8> {
    let options = options.clone().with_force_write_sizes_in_header(true);
    crate::xz::compress(data, &options).unwrap().compressed
}

fn encode(
    data: &[u8],
    options: &XzOptions,
    threads: u32,
    input_len: usize,
    output_len: usize,
) -> Vec<u8> {
    let mut encoder = new_encoder(options, threads);
    let mut totals = (0, 0);
    let mut progress = encoder.progress();
    assert_eq!(progress, (0, 12));
    let encoded = run_stream(data, input_len, output_len, |input, output, action| {
        let result = encoder.process(input, output, action);
        let (consumed, written) = result.clone().unwrap();
        totals.0 += consumed as u64;
        totals.1 += written as u64;
        assert_eq!((encoder.total_in(), encoder.total_out()), totals);

        let now = encoder.progress();
        assert!(now.0 >= progress.0 && now.1 >= progress.1);
        assert!(now.0 <= totals.0 && now.1 >= totals.1);
        progress = now;
        (result, encoder.is_finished())
    });
    assert_eq!(encoder.progress(), totals);
    assert!(encoder.workers.len() <= threads as usize);
    encoded
}

fn decode(encoded: &[u8]) -> Vec<u8> {
    let mut decoder = Decoder::new().unwrap();
    run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

/// Stops workers until a test opens it.
#[derive(Default)]
struct Gate {
    is_open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    fn wait(&self) {
        let is_open = self.is_open.lock().unwrap();
        drop(
            self.opened
                .wait_while(is_open, |is_open| !*is_open)
                .unwrap(),
        );
    }

    fn open(&self) {
        *self.is_open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// Opens the gate when a test ends or fails, because dropping the encoder waits for the workers. It
/// must be dropped before the encoder.
struct OpenOnDrop(Arc<Gate>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// Makes the workers wait before every block for which `is_held` returns `true`.
fn hold_blocks(
    encoder: &mut ThreadedEncoder,
    is_held: impl Fn(u64) -> bool + Send + Sync + 'static,
) -> OpenOnDrop {
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    encoder.hook = Some(Arc::new(move |number| {
        if is_held(number) {
            worker_gate.wait();
        }
    }));
    OpenOnDrop(gate)
}

#[test]
fn output_does_not_depend_on_threads_or_buffers() {
    let data = mixed(400_000);
    let normal = XzOptions::default()
        .with_lzma2_options(normal_lzma2())
        .with_check(Check::Sha256)
        .with_block_size(50_000);
    for options in [options_with(70_000), normal] {
        let expected = encode_with_one_thread(&data, &options);
        assert!(decode(&expected) == data);
        for threads in [1, 2, 3, 8] {
            for (input_len, output_len) in [(usize::MAX, 1 << 20), (4099, 777), (100_000, 1 << 16)]
            {
                let encoded = encode(&data, &options, threads, input_len, output_len);
                assert!(
                    encoded == expected,
                    "{threads} threads, input by {input_len}"
                );
            }
        }
    }

    let data = &data[80_000..100_000];
    let options = options_with(3000);
    let encoded = encode(data, &options, 3, 1, 1);
    assert!(encoded == encode_with_one_thread(data, &options));
}

#[test]
fn block_sizes_at_the_limits_work() {
    let data = text(300);
    for len in [0, 1, 2, 299, 300] {
        for block_size in [1, 2, 100, 299, 300, 301, 1 << 40] {
            let data = &data[..len];
            let options = options_with(block_size);
            let encoded = encode(data, &options, 3, 7, 50);
            let context = format!("{len} bytes, blocks of {block_size}");
            assert!(
                encoded == encode_with_one_thread(data, &options),
                "{context}"
            );
            assert!(decode(&encoded) == data, "{context}");
        }
    }
}

#[test]
fn data_that_does_not_compress_works() {
    let data = noise(3 * SEGMENT_SIZE + 10);
    for block_size in [SEGMENT_SIZE as u64, 100_000, 1 << 20] {
        let options = options_with(block_size);
        let encoded = encode(&data, &options, 2, usize::MAX, 1 << 16);
        assert!(encoded == encode_with_one_thread(&data, &options));
        assert!(encoded.len() < data.len() + 500);
        assert!(decode(&encoded) == data);
    }
}

#[test]
fn the_automatic_block_size_is_that_of_liblzma() {
    let block_size = |dict_size| {
        let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
        let lzma2 = Lzma2Options::default().with_lzma_options(lzma);
        let options = XzOptions::default().with_lzma2_options(lzma2);
        for automatic in [options.clone(), options.with_block_size(0)] {
            assert_eq!(
                threaded(&automatic, 1).block_size(),
                Ok((3 * u64::from(dict_size)).max(1 << 20))
            );
        }
    };
    block_size(1 << 12);
    block_size(1 << 23);

    let options = XzOptions::default().with_lzma2_options(normal_lzma2().with_block_size(12_345));
    let expected = if cfg!(any(feature = "sdk-9-20", feature = "sdk-16-04")) {
        1 << 20
    } else {
        12_345
    };
    assert_eq!(threaded(&options, 1).block_size(), Ok(expected));

    for block_size in [u64::MAX, u64::MAX / 1000] {
        let result = ThreadedEncoder::new(threaded(&options_with(block_size), 1));
        assert!(matches!(result.err(), Some(Error::InvalidOption { .. })));
    }
}

#[test]
fn filters_give_the_same_stream_as_with_one_thread() {
    let data = branch_heavy_data(30_000);
    let mut chains: Vec<Vec<Filter>> = supported_filters()
        .into_iter()
        .map(|filter| vec![filter])
        .collect();
    chains.push(supported_filters()[..3].to_vec());
    for filters in chains {
        let options = options_with(7001).with_filters(&filters);
        let encoded = encode(&data, &options, 3, 5000, 5000);
        assert!(
            encoded == encode_with_one_thread(&data, &options),
            "{filters:?}"
        );
        assert!(decode(&encoded) == data, "{filters:?}");
    }
}

/// `LZMA2` options and filters for [`AnyEncoder::update`].
type Update = (Lzma2Options, Vec<Filter>);

/// The parts of a stream, with new options after some of them.
fn update_steps() -> Vec<(LzmaAction, Option<Update>)> {
    let lc = LiteralContextBits::new(1).unwrap();
    let delta = Filter::Delta { distance: 3 };
    let x86 = crate::BranchFilter::X86.into();
    let fast = lzma2_from(fast_lzma());
    let fast_lc = lzma2_from(fast_lzma().literal_context_bits(lc));
    vec![
        (LzmaAction::FullBarrier, Some((fast_lc.clone(), vec![]))),
        (LzmaAction::FullBarrier, Some((fast_lc, vec![delta, x86]))),
        (LzmaAction::FullBarrier, Some((normal_lzma2(), vec![x86]))),
        (LzmaAction::FullFlush, Some((normal_lzma2(), vec![]))),
        (LzmaAction::Run, None),
        (LzmaAction::FullBarrier, None),
        (LzmaAction::FullFlush, None),
        (LzmaAction::FullBarrier, Some((fast.clone(), vec![]))),
        (LzmaAction::FullBarrier, Some((fast, vec![delta]))),
        (LzmaAction::Finish, None),
    ]
}

fn write_steps(encoder: &mut dyn AnyEncoder, data: &[u8], output_len: usize) -> Vec<u8> {
    let steps = update_steps();
    let mut encoded = Vec::new();
    for ((action, update), part) in steps
        .iter()
        .zip(data.chunks(data.len().div_ceil(steps.len())))
    {
        write(encoder, part, *action, output_len, &mut encoded);
        if let Some((lzma2, filters)) = update {
            encoder.update(lzma2, filters).unwrap();
        }
    }
    encoded
}

#[test]
fn flushes_and_updates_give_the_same_stream_as_with_one_thread() {
    let data = mixed(300_000);
    let options = options_with(20_000);
    let single = options.clone().with_force_write_sizes_in_header(true);
    let expected = write_steps(&mut Encoder::new(single).unwrap(), &data, 4096);
    assert!(decode(&expected) == data);
    for threads in [1, 2, 3, 8] {
        for output_len in [100, 1 << 16] {
            let encoded = write_steps(&mut new_encoder(&options, threads), &data, output_len);
            assert!(encoded == expected, "{threads} threads");
        }
    }
}

#[test]
fn random_calls_give_the_same_stream_as_with_one_thread() {
    let data = mixed(60_000);
    let updates = [
        (lzma2_from(fast_lzma()), vec![]),
        (lzma2_from(fast_lzma()), vec![Filter::Delta { distance: 2 }]),
        (normal_lzma2(), vec![crate::BranchFilter::X86.into()]),
    ];
    let mut random = noise(20_000).into_iter();
    let mut below = |limit: usize| {
        let bytes = [random.next().unwrap(), random.next().unwrap()];
        usize::from(u16::from_le_bytes(bytes)) % limit
    };

    for round in 0..30 {
        let options = options_with([700, 5000, 1 << 20][below(3)]);
        let mut encoder = new_encoder(&options, 1 + below(5) as u32);
        let single = options.with_force_write_sizes_in_header(true);
        let mut single = Encoder::new(single).unwrap();
        let (mut encoded, mut expected) = (Vec::new(), Vec::new());
        let mut output = vec![0; [50, 3000, 1 << 16][below(3)]];
        // The number of calls depends on the threads, so this must not use the random numbers.
        let mut output_lens = [output.len(), 0, 1, output.len()].into_iter().cycle();
        let mut rest = data.as_slice();

        while !encoder.is_finished() {
            let len = below(12_000).min(rest.len());
            let (part, after) = rest.split_at(len);
            rest = after;
            let action = match below(4) {
                _ if rest.is_empty() => LzmaAction::Finish,
                0 => LzmaAction::FullFlush,
                1 => LzmaAction::FullBarrier,
                _ => LzmaAction::Run,
            };

            let mut left = part;
            loop {
                // Some calls have no room for output, and then a flush or the end may be refused.
                let output_len = output_lens.next().unwrap();
                match encoder.process(left, &mut output[..output_len], action) {
                    Ok((consumed, written)) => {
                        left = &left[consumed..];
                        encoded.extend_from_slice(&output[..written]);
                    }
                    Err(error) => assert_eq!((error, output_len), (Error::OutputEof, 0)),
                }
                let is_done = match action {
                    LzmaAction::Run => left.is_empty(),
                    LzmaAction::Finish => encoder.is_finished(),
                    _ => encoder.is_flushed(),
                };
                if is_done {
                    break;
                }
            }
            write(&mut single, part, action, 1 << 16, &mut expected);
            if action.is_flush() {
                let (lzma2, filters) = &updates[below(updates.len())];
                encoder.update(lzma2, filters).unwrap();
                single.update(lzma2, filters).unwrap();
            }
        }
        assert!(encoded == expected, "round {round}");
        assert_eq!(
            encoder.progress(),
            (data.len() as u64, encoded.len() as u64)
        );
    }
}

#[test]
fn blocks_with_the_workers_keep_their_options() {
    let data = mixed(3000);
    let filters = [
        vec![],
        vec![Filter::Delta { distance: 1 }],
        vec![Filter::Delta { distance: 2 }],
    ];
    let options = options_with(1 << 20);

    let mut encoder = new_encoder(&options, 3);
    let gate = hold_blocks(&mut encoder, |_| true);
    let mut encoded = Vec::new();
    for (part, filters) in data.chunks(1000).zip(&filters) {
        encoder.update(&normal_lzma2(), filters).unwrap();
        // No block can be coded yet, and the barrier does not wait for one.
        write(
            &mut encoder,
            part,
            LzmaAction::FullBarrier,
            100,
            &mut encoded,
        );
    }
    assert_eq!((encoder.progress(), encoded.len()), ((0, 12), 12));
    drop(gate);
    write(&mut encoder, &[], LzmaAction::Finish, 100, &mut encoded);

    let single = options.with_force_write_sizes_in_header(true);
    let mut encoder = Encoder::new(single).unwrap();
    let mut expected = Vec::new();
    for (part, filters) in data.chunks(1000).zip(&filters) {
        encoder.update(&normal_lzma2(), filters).unwrap();
        write(
            &mut encoder,
            part,
            LzmaAction::FullFlush,
            100,
            &mut expected,
        );
    }
    write(&mut encoder, &[], LzmaAction::Finish, 100, &mut expected);
    assert!(encoded == expected);
}

#[test]
fn updates_need_a_closed_block() {
    let options = options_with(1000);
    let mut encoder = new_encoder(&options, 2);
    let mut output = [0; 4096];
    let lzma2 = normal_lzma2();
    encoder.update(&lzma2, &[]).unwrap();

    let data = text(1000);
    encoder
        .process(&data[..999], &mut output, LzmaAction::Run)
        .unwrap();
    assert_eq!(encoder.update(&lzma2, &[]), Err(Error::Param));
    encoder
        .process(&data[999..], &mut output, LzmaAction::Run)
        .unwrap();
    encoder.update(&lzma2, &[]).unwrap();

    let too_many = [Filter::Delta { distance: 1 }; 4];
    for filters in [&too_many[..], &[Filter::Delta { distance: 0 }]] {
        let result = encoder.update(&lzma2, filters);
        assert!(matches!(result, Err(Error::InvalidOption { .. })));
    }

    // The flush is not complete without room for the output.
    let result = encoder.process(&[], &mut [], LzmaAction::FullFlush);
    assert_eq!(result, Err(Error::OutputEof));
    assert_eq!(encoder.update(&lzma2, &[]), Err(Error::Param));
    write(
        &mut encoder,
        &[],
        LzmaAction::FullFlush,
        100,
        &mut Vec::new(),
    );
    encoder.update(&lzma2, &[]).unwrap();

    write(&mut encoder, &[], LzmaAction::Finish, 100, &mut Vec::new());
    assert_eq!(encoder.update(&lzma2, &[]), Err(Error::Param));
}

#[test]
fn calls_out_of_order_are_refused() {
    let data = text(100);
    let options = options_with(30);
    let mut encoder = new_encoder(&options, 2);
    let mut encoded = Vec::new();
    let result = encoder.process(&data, &mut [0; 10], LzmaAction::SyncFlush);
    assert!(matches!(result, Err(Error::UnsupportedFeature(_))));

    // Two threads take four blocks at most, and nothing takes the output.
    write(&mut encoder, &data, LzmaAction::Run, 0, &mut encoded);
    let result = encoder.process(b"more", &mut [], LzmaAction::FullBarrier);
    assert_eq!(result, Ok((4, 0)));
    assert!(encoder.is_flushed());
    let result = encoder.process(b"more", &mut [], LzmaAction::FullBarrier);
    assert_eq!(result, Err(Error::OutputEof));
    assert!(!encoder.is_flushed());
    for (input, action) in [
        (&b"more"[..], LzmaAction::Run),
        (b"more", LzmaAction::Finish),
        (b"mor", LzmaAction::FullBarrier),
    ] {
        let result = encoder.process(input, &mut [0; 100], action);
        assert_eq!(result, Err(Error::Param));
    }
    write(
        &mut encoder,
        b"more",
        LzmaAction::FullBarrier,
        100,
        &mut encoded,
    );

    write(&mut encoder, b"end", LzmaAction::Finish, 1, &mut encoded);
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        assert_eq!(encoder.process(&[], &mut [0; 10], action), Ok((0, 0)));
        assert_eq!(encoder.process(&[], &mut [], action), Ok((0, 0)));
        assert_eq!(
            encoder.process(b"x", &mut [0; 10], action),
            Err(Error::Param)
        );
    }
    let result = encoder.process(&[], &mut [0; 10], LzmaAction::FullFlush);
    assert_eq!(result, Err(Error::Param));
    assert!(encoder.is_finished());
    assert_eq!(decode(&encoded), [&data[..], b"moremoreend"].concat());
}

#[test]
fn flushes_without_input_add_no_blocks() {
    let mut encoder = new_encoder(&options_with(10), 2);
    let mut encoded = Vec::new();
    for action in [LzmaAction::FullBarrier, LzmaAction::FullFlush] {
        write(&mut encoder, &[], action, 5, &mut encoded);
        write(&mut encoder, &[], action, 5, &mut encoded);
    }
    assert_eq!(encoded.len(), 12);
    // The input ends at the end of a block.
    write(
        &mut encoder,
        &[1; 20],
        LzmaAction::FullBarrier,
        5,
        &mut encoded,
    );
    write(&mut encoder, &[], LzmaAction::FullFlush, 5, &mut encoded);
    write(&mut encoder, &[], LzmaAction::Finish, 5, &mut encoded);
    assert!(encoded == encode_with_one_thread(&[1; 20], &options_with(10)));
}

#[test]
fn threads_start_only_for_blocks() {
    let mut encoder = new_encoder(&options_with(1000), 8);
    let _gate = hold_blocks(&mut encoder, |_| true);
    assert_eq!(
        encoder.process(&[], &mut [0; 20], LzmaAction::Run),
        Ok((0, 12))
    );
    assert_eq!(encoder.workers.len(), 0);
    for (len, workers) in [(1, 1), (999, 1), (1, 2), (1998, 3), (2, 4)] {
        let result = encoder.process(&vec![0; len], &mut [], LzmaAction::Run);
        assert_eq!(result, Ok((len, 0)));
        assert_eq!(encoder.workers.len(), workers);
    }
}

#[test]
fn an_idle_thread_takes_the_next_block() {
    let mut encoder = new_encoder(&options_with(1000), 8);
    for _ in 0..5 {
        write(
            &mut encoder,
            &[0; 1000],
            LzmaAction::FullFlush,
            100,
            &mut Vec::new(),
        );
        assert_eq!(encoder.workers.len(), 1);
    }
}

#[test]
fn a_slow_block_limits_the_blocks_in_memory() {
    const THREADS: u32 = 3;
    let data = noise(20_000);
    let options = options_with(1000);
    let mut encoder = new_encoder(&options, THREADS);
    let gate = hold_blocks(&mut encoder, |number| number == 0);
    let mut output = [0; 512];
    let mut encoded = Vec::new();
    write(&mut encoder, &[], LzmaAction::FullFlush, 12, &mut encoded);

    // Without room for output the call ends when no more blocks fit.
    let mut consumed = 0;
    loop {
        match encoder
            .process(&data[consumed..], &mut [], LzmaAction::Run)
            .unwrap()
        {
            (0, 0) => break,
            (count, _) => consumed += count,
        }
        assert!(encoder.shared.block_count() <= 2 * THREADS as usize);
    }
    assert_eq!(consumed, 6000);

    // A block that the caller has got only in part still counts.
    drop(gate);
    let (count, written) = encoder
        .process(&data[consumed..], &mut output, LzmaAction::Run)
        .unwrap();
    assert_eq!((count, written), (0, output.len()));
    encoded.extend_from_slice(&output);
    let result = encoder.process(&data[consumed..], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((0, 0)));

    write(
        &mut encoder,
        &data[consumed..],
        LzmaAction::Finish,
        512,
        &mut encoded,
    );
    assert!(encoded == encode_with_one_thread(&data, &options));
}

#[test]
fn a_call_returns_after_the_timeout() {
    for timeout in [Duration::ZERO, Duration::from_millis(1)] {
        let options = threaded(&options_with(1000), 1).with_timeout(timeout);
        let mut encoder = ThreadedEncoder::new(options).unwrap();
        let gate = hold_blocks(&mut encoder, |_| true);
        let mut output = [0; 512];
        let result = encoder.process(&[7; 1500], &mut output, LzmaAction::FullFlush);
        assert_eq!(result, Ok((1000, 12)));
        let mut encoded = output[..12].to_vec();
        for _ in 0..2 {
            let result = encoder.process(&[7; 500], &mut output, LzmaAction::FullFlush);
            assert_eq!(result, Ok((0, 0)));
            assert!(!encoder.is_flushed());
        }
        // The flush goes on, so its rules still hold.
        let result = encoder.process(&[7; 500], &mut output, LzmaAction::Run);
        assert_eq!(result, Err(Error::Param));

        drop(gate);
        let mut rest = 500;
        while !encoder.is_flushed() {
            let (consumed, written) = encoder
                .process(&vec![7; rest], &mut output, LzmaAction::FullFlush)
                .unwrap();
            rest -= consumed;
            encoded.extend_from_slice(&output[..written]);
        }
        assert_eq!(rest, 0);
        assert_eq!(encoder.progress(), (1500, encoded.len() as u64));
        write(&mut encoder, &[], LzmaAction::Finish, 512, &mut encoded);

        let single = options_with(1000).with_force_write_sizes_in_header(true);
        let mut encoder = Encoder::new(single).unwrap();
        let mut expected = Vec::new();
        for (part, action) in [
            (&[7; 1500][..], LzmaAction::FullFlush),
            (&[], LzmaAction::Finish),
        ] {
            write(&mut encoder, part, action, 512, &mut expected);
        }
        assert!(encoded == expected);
    }
}

#[test]
fn run_waits_only_with_input_left() {
    for timeout in [None, Some(Duration::from_millis(1))] {
        let mut options = threaded(&options_with(1000), 1);
        if let Some(timeout) = timeout {
            options = options.with_timeout(timeout);
        }
        let mut encoder = ThreadedEncoder::new(options).unwrap();
        let gate = hold_blocks(&mut encoder, |_| true);
        let mut output = [0; 512];
        let result = encoder.process(&[7; 1500], &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((1000, 12)));
        // This would hang without a timeout if it waited for the block.
        let result = encoder.process(&[], &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((0, 0)));

        if timeout.is_some() {
            let result = encoder.process(&[7; 500], &mut output, LzmaAction::Run);
            assert_eq!(result, Ok((0, 0)));
            // This is not a flush, so the caller can go on with other input.
            encoder.update(&normal_lzma2(), &[]).unwrap();
        }
        drop(gate);
        // A call may reach the timeout again here, so `write` does not fit.
        let mut rest = &[7; 10][..];
        while !encoder.is_finished() {
            let (consumed, _) = encoder
                .process(rest, &mut output, LzmaAction::Finish)
                .unwrap();
            rest = &rest[consumed..];
        }
        assert_eq!(encoder.total_in(), 1010);
    }
}

/// Encodes with a hook in the workers until the stream ends or fails.
fn encode_with_hook(options: &XzOptions, threads: u32, hook: BlockHook) -> Result<Vec<u8>> {
    let data = mixed(20_000);
    let mut encoder = new_encoder(options, threads);
    encoder.hook = Some(hook);
    let mut encoded = Vec::new();
    let mut output = [0; 4096];
    let mut rest = data.as_slice();
    while !encoder.is_finished() {
        match encoder.process(rest, &mut output, LzmaAction::Finish) {
            Ok((consumed, written)) => {
                rest = &rest[consumed..];
                encoded.extend_from_slice(&output[..written]);
            }
            Err(error) => {
                let progress = encoder.progress();
                for action in [LzmaAction::Run, LzmaAction::Finish] {
                    let result = encoder.process(b"x", &mut output, action);
                    assert_eq!(result, Err(error.clone()));
                }
                let result = encoder.update(&normal_lzma2(), &[]);
                assert_eq!(result, Err(error.clone()));
                assert!(encoder.progress().0 >= progress.0);
                return Err(error);
            }
        }
    }
    Ok(encoded)
}

#[test]
fn a_failed_allocation_in_a_worker_is_an_error() {
    let options = options_with(3000).with_filter(Filter::Delta { distance: 1 });
    let expected = encode_with_one_thread(&mixed(20_000), &options);
    for threads in [1, 3] {
        for failing_block in [0, 2] {
            let mut count = 0;
            loop {
                let hook = move |number| {
                    if number == failing_block {
                        limit_allocations(count);
                    }
                };
                match encode_with_hook(&options, threads, Arc::new(hook)) {
                    Ok(encoded) => {
                        assert!(encoded == expected);
                        break;
                    }
                    Err(error) => assert_eq!(error, Error::Mem),
                }
                count += 1;
            }
            // The first block needs a new encoder. The worker of a later block can have one already,
            // and then it may need only a buffer for the output.
            assert!(count > usize::from(failing_block == 0));
        }
    }
}

#[test]
fn a_panic_in_a_worker_is_an_error() {
    for threads in [1, 3] {
        for failing_block in [0, 1, 6] {
            let hook = move |number| {
                if number == failing_block {
                    // Unlike `panic!` this prints nothing.
                    resume_unwind(Box::new(()));
                }
            };
            let result = encode_with_hook(&options_with(3000), threads, Arc::new(hook));
            assert_eq!(result, Err(Error::Thread));
        }
    }
}

#[test]
fn a_worker_error_during_a_flush_does_not_look_like_the_end() {
    for action in [LzmaAction::FullFlush, LzmaAction::Finish] {
        let mut encoder = new_encoder(&options_with(1000), 1);
        let _gate = hold_blocks(&mut encoder, |_| true);
        let mut output = [0; 4096];
        let result = encoder.process(&[7; 100], &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((100, 12)));

        encoder.late_error = Some(Error::Mem);
        let result = encoder.process(&[], &mut output, action);
        assert_eq!(result, Err(Error::Mem));
        assert!(!encoder.is_flushed() && !encoder.is_finished());
        assert_eq!(encoder.total_out(), 12);
    }
}

#[test]
fn a_worker_error_stops_the_others_before_the_caller_sees_it() {
    let mut encoder = new_encoder(&options_with(1000), 2);
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    encoder.hook = Some(Arc::new(move |number| {
        if number == 1 {
            resume_unwind(Box::new(()));
        }
        worker_gate.wait();
    }));
    let _gate = OpenOnDrop(gate);

    let result = encoder.process(&[7; 1500], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((1500, 0)));
    encoder.shared.wait_for_error();
    assert!(encoder.shared.is_stopped());
    assert_eq!(encoder.shared.block_count(), 0);
    let result = encoder.process(&[], &mut [], LzmaAction::Run);
    assert_eq!(result, Err(Error::Thread));
}

#[test]
fn a_thread_that_does_not_start_is_an_error() {
    let mut encoder = new_encoder(&options_with(10), 2);
    encoder.spawn_fails = true;
    for _ in 0..2 {
        let result = encoder.process(b"data", &mut [], LzmaAction::Run);
        assert_eq!(result, Err(Error::Thread));
    }

    // The error of the second thread stops the first one too.
    let mut encoder = new_encoder(&options_with(10), 2);
    let _gate = hold_blocks(&mut encoder, |_| true);
    assert_eq!(
        encoder.process(b"data", &mut [], LzmaAction::Run),
        Ok((4, 0))
    );
    encoder.spawn_fails = true;
    assert_eq!(
        encoder.process(b"more data", &mut [], LzmaAction::Run),
        Ok((6, 0))
    );
    assert!(encoder.shared.is_stopped());
    assert_eq!(encoder.shared.block_count(), 0);
    let result = encoder.process(b"data", &mut [], LzmaAction::Run);
    assert_eq!(result, Err(Error::Thread));
}

#[test]
fn an_open_block_is_coded_and_can_be_stopped() {
    // A bit more than the encoder needs for a chunk, and much less than a block.
    let data = mixed((1 << 21) + 2 * SEGMENT_SIZE);
    let mut encoder = new_encoder(&options_with(1 << 30), 1);
    write(&mut encoder, &data, LzmaAction::Run, 0, &mut Vec::new());
    encoder.shared.wait_for_progress(0);
    let (input, output) = encoder.progress();
    assert!(input < data.len() as u64);
    assert!(output > 12);
    assert_eq!(encoder.shared.block_count(), 1);

    // With the end of the block the worker can code the rest, which has several chunks.
    let result = encoder.process(&[], &mut [], LzmaAction::FullBarrier);
    assert_eq!(result, Ok((0, 0)));
    encoder.shared.wait_for_progress(input);
    let shared = Arc::clone(&encoder.shared);
    drop(encoder);
    assert_eq!(shared.error(), None);
}

#[test]
fn the_stop_flag_ends_an_encoder() {
    let mut output = [0; 100];
    for has_new_encoder in [false, true] {
        let stop = Arc::new(AtomicBool::new(false));
        let options = options_with(1000);
        let mut encoder = Encoder::for_single_blocks(options, Arc::clone(&stop)).unwrap();
        if has_new_encoder {
            encoder.update(&normal_lzma2(), &[]).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let result = encoder.process(&[7; 100], &mut output, LzmaAction::FullFlush);
        assert_eq!(result, Ok((100, 0)));
        let result = encoder.process(&[], &mut output, LzmaAction::FullFlush);
        assert_eq!(result, Err(Error::Progress));
    }
}

#[test]
fn a_worker_uses_its_encoder_again() {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let hook_sizes = Arc::clone(&sizes);
    let mut encoder = new_encoder(&options_with(1000), 1);
    encoder.hook = Some(Arc::new(move |_| {
        hook_sizes.lock().unwrap().push(allocated_size());
    }));
    write(
        &mut encoder,
        &[7; 2000],
        LzmaAction::FullFlush,
        100,
        &mut Vec::new(),
    );
    let delta = Filter::Delta { distance: 1 };
    encoder.update(&lzma2_from(fast_lzma()), &[delta]).unwrap();
    write(
        &mut encoder,
        &[7; 2000],
        LzmaAction::Finish,
        100,
        &mut Vec::new(),
    );

    let sizes = sizes.lock().unwrap();
    assert_eq!(sizes.len(), 4);
    assert!(sizes[1] > sizes[0]);
    assert!(sizes[1..].iter().all(|size| *size == sizes[1]));
}

#[test]
fn a_large_block_size_does_not_allocate_input_early() {
    let mut encoder = new_encoder(&options_with(1 << 40), 1);
    let result = encoder.process(&[7], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((1, 0)));
    let capacity = encoder.open_block.as_ref().unwrap().segment.capacity();
    assert!(capacity < 2 * SEGMENT_SIZE);
}

#[test]
fn a_failed_allocation_of_the_caller_is_an_error() {
    let data = text(50_000);
    let options = options_with(9000);
    let mut count = 0;
    loop {
        let result = with_allocations(count, || {
            let mut encoder = ThreadedEncoder::new(threaded(&options, 2))?;
            let mut rest = data.as_slice();
            while !encoder.is_finished() {
                let (consumed, _) = encoder.process(rest, &mut [0; 4096], LzmaAction::Finish)?;
                rest = &rest[consumed..];
            }
            Ok(())
        });
        if result.is_ok() {
            break;
        }
        assert_eq!(result, Err(Error::Mem));
        count += 1;
    }
    // Every block needs input.
    assert!(count > 6);
}

#[test]
fn dropping_the_encoder_stops_its_threads() {
    let data = mixed(1 << 20);
    for threads in [1, 4] {
        for block_size in [1000, 200_000, 1 << 30] {
            for len in [0, 1, 1000, 150_000, data.len()] {
                for action in [LzmaAction::Run, LzmaAction::Finish] {
                    let mut encoder = new_encoder(&options_with(block_size), threads);
                    let shared = Arc::clone(&encoder.shared);
                    encoder
                        .process(&data[..len], &mut [0; 100], action)
                        .unwrap();
                    drop(encoder);
                    assert_eq!(Arc::strong_count(&shared), 1);
                    assert_eq!(shared.error(), None);
                }
            }
        }
    }
}

#[test]
fn a_dropped_encoder_does_not_code_the_blocks_that_are_left() {
    let mut encoder = new_encoder(&options_with(1000), 2);
    let gate = hold_blocks(&mut encoder, |_| true);
    encoder
        .process(&[0; 2000], &mut [], LzmaAction::Run)
        .unwrap();
    let shared = Arc::clone(&encoder.shared);
    shared.stop();
    drop(gate);
    drop(encoder);
    assert_eq!(shared.progress().input, 0);
}

#[test]
fn the_memory_limit_lowers_the_number_of_threads() {
    let options = threaded(&options_with(100_000), 5);
    let usage = |threads| {
        threaded(&options_with(100_000), threads)
            .memory_usage()
            .unwrap()
    };
    assert!(usage(1) < usage(2));

    for (limit, threads) in [
        (u64::MAX, 5),
        (usage(5), 5),
        (usage(5) - 1, 4),
        (usage(2), 2),
        (usage(1), 1),
    ] {
        let options = options.clone().with_memory_limit(limit);
        assert_eq!(options.memory_usage(), Ok(usage(5)));
        assert_eq!(ThreadedEncoder::new(options).unwrap().threads(), threads);
    }
    for limit in [0, usage(1) - 1] {
        let options = options.clone().with_memory_limit(limit);
        let required = usage(1);
        assert_eq!(
            ThreadedEncoder::new(options).err(),
            Some(Error::MemoryLimit { required, limit })
        );
    }

    let options = options.with_memory_limit(usage(2));
    let mut encoder = ThreadedEncoder::new(options).unwrap();
    let larger = lzma2_from(fast_lzma().dict_size(1 << 26).unwrap());
    let tree = lzma2_from(fast_lzma().match_finder(MatchFinder::BinaryTree4));
    for lzma2 in [larger, tree] {
        let required = threaded(&options_with(100_000).with_lzma2_options(lzma2.clone()), 2)
            .memory_usage()
            .unwrap();
        let limit = usage(2);
        assert_eq!(
            encoder.update(&lzma2, &[]),
            Err(Error::MemoryLimit { required, limit })
        );
    }
    encoder.update(&lzma2_from(fast_lzma()), &[]).unwrap();

    let huge = threaded(&options_with(1 << 49), u32::MAX);
    assert_eq!(huge.memory_usage(), Ok(u64::MAX));
}

/// Returns options with large blocks and a small encoder, and options with small blocks and a large
/// encoder. The LZMA2 blocks of 8 bytes make the blocks larger.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
fn large_blocks_and_large_encoder() -> [Lzma2Options; 2] {
    let large_encoder = fast_lzma()
        .match_finder(MatchFinder::BinaryTree4)
        .dict_size(1 << 18)
        .unwrap();
    [
        lzma2_from(fast_lzma().dict_size(1 << 12).unwrap()).with_block_size(8),
        lzma2_from(large_encoder),
    ]
}

/// Returns the memory for one thread with the options that need more.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
fn larger_usage(first: &XzOptions, second: &XzOptions) -> u64 {
    let usage = |options| threaded(options, 1).memory_usage().unwrap();
    usage(first).max(usage(second))
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn an_update_counts_the_memory_of_the_old_options() {
    const BLOCK_SIZE: usize = 1 << 17;
    let [large_blocks, large_encoder] = large_blocks_and_large_encoder();
    let data = noise(BLOCK_SIZE);

    for (old, new) in [
        (&large_blocks, &large_encoder),
        (&large_encoder, &large_blocks),
    ] {
        let options = |lzma2: &Lzma2Options| {
            threaded(
                &options_with(BLOCK_SIZE as u64).with_lzma2_options(lzma2.clone()),
                1,
            )
        };
        let usage = |lzma2| options(lzma2).memory_usage().unwrap();
        let limit = usage(old).max(usage(new));

        // Nothing is in memory before the first block.
        let mut encoder = ThreadedEncoder::new(options(old).with_memory_limit(limit)).unwrap();
        encoder.update(new, &[]).unwrap();
        encoder.update(old, &[]).unwrap();

        let mut encoded = Vec::new();
        write(
            &mut encoder,
            &data,
            LzmaAction::FullBarrier,
            0,
            &mut encoded,
        );
        let result = encoder.update(new, &[]);
        let Err(Error::MemoryLimit { required, .. }) = result else {
            panic!("the old block and the new encoder do not fit: {result:?}");
        };
        assert!(required > limit && required < usage(old) + usage(new));

        // The same limit is enough for `required`, and the old options still work.
        let mut roomy = ThreadedEncoder::new(options(old).with_memory_limit(required)).unwrap();
        write(
            &mut roomy,
            &data,
            LzmaAction::FullBarrier,
            0,
            &mut Vec::new(),
        );
        roomy.update(new, &[]).unwrap();
        encoder.update(old, &[]).unwrap();
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn an_update_can_use_the_memory_of_written_blocks() {
    const BLOCK_SIZE: usize = 1 << 17;
    let [large_blocks, large_encoder] = large_blocks_and_large_encoder();
    let data = noise(BLOCK_SIZE);
    let old = options_with(BLOCK_SIZE as u64).with_lzma2_options(large_blocks);
    let new = old.clone().with_lzma2_options(large_encoder.clone());
    let limit = larger_usage(&old, &new);
    let mut encoder = ThreadedEncoder::new(threaded(&old, 1).with_memory_limit(limit)).unwrap();

    let mut encoded = Vec::new();
    write(
        &mut encoder,
        &data,
        LzmaAction::FullBarrier,
        0,
        &mut encoded,
    );
    encoder.shared.wait_until_finished();
    // The block has left the queue, but not all of it is written.
    let (_, written) = encoder
        .process(&[], &mut [0; 100], LzmaAction::Run)
        .unwrap();
    assert_eq!(written, 100);
    assert!(!encoder.shared.has_blocks().unwrap());
    let result = encoder.update(&large_encoder, &[]);
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));

    write(
        &mut encoder,
        &[],
        LzmaAction::FullFlush,
        1 << 16,
        &mut encoded,
    );
    encoder.update(&large_encoder, &[]).unwrap();
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn an_update_counts_the_old_encoder_after_a_full_flush() {
    const BLOCK_SIZE: usize = 1 << 17;
    let [large_blocks, large_encoder] = large_blocks_and_large_encoder();
    let old = options_with(BLOCK_SIZE as u64).with_lzma2_options(large_encoder);
    let new = old.clone().with_lzma2_options(large_blocks.clone());
    let limit = larger_usage(&old, &new);
    let mut encoder = ThreadedEncoder::new(threaded(&old, 1).with_memory_limit(limit)).unwrap();

    write(
        &mut encoder,
        &noise(BLOCK_SIZE),
        LzmaAction::FullFlush,
        1 << 16,
        &mut Vec::new(),
    );
    let result = encoder.update(&large_blocks, &[]);
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn a_second_update_counts_the_blocks_of_the_first() {
    const BLOCK_SIZE: usize = 1 << 17;
    let [large_blocks, large_encoder] = large_blocks_and_large_encoder();
    let small = lzma2_from(fast_lzma().dict_size(1 << 12).unwrap());
    let first = options_with(BLOCK_SIZE as u64).with_lzma2_options(large_blocks.clone());
    let second = first.clone().with_lzma2_options(large_encoder.clone());
    let limit = larger_usage(&first, &second);
    let options = threaded(&first.with_lzma2_options(small), 1).with_memory_limit(limit);
    let mut encoder = ThreadedEncoder::new(options).unwrap();

    encoder.update(&large_blocks, &[]).unwrap();
    write(
        &mut encoder,
        &noise(BLOCK_SIZE),
        LzmaAction::FullBarrier,
        0,
        &mut Vec::new(),
    );
    let result = encoder.update(&large_encoder, &[]);
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));
}

#[test]
fn the_memory_estimate_covers_an_encoder() {
    let data = noise(200_000);
    for finder in [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ] {
        for dict_size in [1 << 12, 1 << 20, (1 << 21) + 1, 1 << 22] {
            let builder = LzmaOptions::builder()
                .match_finder(finder)
                .dict_size(dict_size);
            let block_size = 3 * u64::from(dict_size).max(1 << 20);
            let options = XzOptions::default()
                .with_lzma2_options(lzma2_from(builder.unwrap()))
                .with_block_size(block_size);
            let props = options.to_encoder_props().unwrap();
            let estimate = encoder_memory(props.lzma2) + max_queued_input(block_size);

            let old_size = allocated_size();
            let stop = Arc::new(AtomicBool::new(false));
            let mut encoder = Encoder::for_single_blocks(options, stop).unwrap();
            let mut output = vec![0; 1 << 16];
            let mut rest = data.as_slice();
            while !encoder.is_flushed() {
                let (consumed, _) = encoder
                    .process(rest, &mut output, LzmaAction::FullFlush)
                    .unwrap();
                rest = &rest[consumed..];
            }
            let size = (allocated_size() - old_size + encoder.queued_memory()) as u64;
            let context = format!("{finder:?}, {dict_size}: {size} of {estimate}");
            assert!(size <= estimate, "{context}");
            assert!(estimate <= size + size / 4 + (1 << 20), "{context}");
        }
    }
}

#[test]
fn the_memory_estimate_covers_large_dictionaries() {
    for finder in [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ] {
        for dict_size in [
            1 << 24,
            (1 << 25) + 1,
            1 << 26,
            1 << 28,
            // The SDK reserves less for the window from about here on.
            (1 << 30) - 5120,
            (1 << 30) - 3000,
            1 << 30,
        ] {
            let options = LzmaOptions::builder()
                .match_finder(finder)
                .dict_size(dict_size)
                .unwrap()
                .build();
            let mut variants = vec![options.clone()];
            if cfg!(any(feature = "sdk-23-01", feature = "sdk-26-00")) {
                for bits in [16, 24, 32] {
                    variants.push(options.clone().with_hash_out_bits(bits).unwrap());
                }
            }
            for lzma in variants {
                let lzma2 = Lzma2Options::default().with_lzma_options(lzma);
                let estimate = encoder_memory(lzma2.to_raw_props().unwrap());
                let options = XzOptions::default().with_lzma2_options(lzma2);

                // The SDK allocates the hash table last. It is refused, so that the test does not use
                // the memory. Only this table is larger than two dictionaries.
                let old_size = allocated_size();
                let result = refuse_large_allocations(2 * dict_size as usize, || {
                    Encoder::new(options.clone())
                });
                assert_eq!(result.err(), Some(Error::Mem));
                let size = (allocated_size() - old_size) as u64;
                let context = format!("{options:?}: {size} of {estimate}");
                assert!(size > 4 * u64::from(dict_size), "{context}");
                assert!(size <= estimate, "{context}");
                assert!(estimate <= size + size / 4 + (1 << 21), "{context}");
            }
        }
    }
}

#[test]
fn the_memory_estimate_covers_the_blocks() {
    // The blocks must be much larger than what the estimate has to spare.
    const BLOCK_SIZE: usize = 1 << 21;
    let options = options_with(BLOCK_SIZE as u64);
    let mut encoder = new_encoder(&options, 1);
    let data = noise(2 * BLOCK_SIZE);
    write(&mut encoder, &data, LzmaAction::Run, 0, &mut Vec::new());
    assert_eq!(
        encoder.process(&[0], &mut [], LzmaAction::Run),
        Ok((0, 0)),
        "a third block does not fit"
    );
    encoder.shared.wait_until_finished();

    let props = options.to_encoder_props().unwrap();
    let encoder_size = encoder_memory(props.lzma2) + max_queued_input(BLOCK_SIZE as u64);
    let used = encoder.shared.data_capacity() as u64 + encoder_size;
    let estimate = threaded(&options, 1).memory_usage().unwrap();
    assert!(used <= estimate, "{used} of {estimate}");
    assert!(estimate <= used + (1 << 20), "{used} of {estimate}");
}

/// The blocks are small because the SDK starts every LZMA2 block slowly. So this compares only how much
/// the size and the estimate grow.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn the_memory_estimate_covers_small_lzma2_blocks() {
    const BLOCK_SIZE: usize = 1 << 12;
    let data = noise(BLOCK_SIZE);
    let size_and_estimate = |lzma2: Lzma2Options| {
        let options = options_with(BLOCK_SIZE as u64).with_lzma2_options(lzma2);
        let estimate = threaded(&options, 1).memory_usage().unwrap();
        (
            encode_with_one_thread(&data, &options).len() as u64,
            estimate,
        )
    };

    let (size, estimate) = size_and_estimate(lzma2_from(fast_lzma()));
    for lzma2_block_size in [1, 16, 1000] {
        let lzma2 = lzma2_from(fast_lzma()).with_block_size(lzma2_block_size);
        let (small_size, small_estimate) = size_and_estimate(lzma2);
        // The estimate has two blocks for a thread.
        let growth = 2 * (small_size - size);
        assert!(growth > 0, "LZMA2 blocks of {lzma2_block_size}");
        assert!(
            small_estimate - estimate >= growth,
            "LZMA2 blocks of {lzma2_block_size}: {} for {growth}",
            small_estimate - estimate
        );
    }
}

#[test]
fn options_are_checked_before_a_thread_starts() {
    let lzma = LzmaOptions::builder()
        .literal_context_bits(LiteralContextBits::new(4).unwrap())
        .literal_pos_bits(crate::lzma::LiteralPosBits::new(4).unwrap());
    let options = XzOptions::default().with_lzma2_options(lzma2_from(lzma));
    assert_eq!(check_options(&options), Err(Error::Param));
    assert_eq!(
        ThreadedEncoder::new(threaded(&options, 2)).err(),
        Some(Error::Param)
    );

    let options = XzOptions::default().with_filter(Filter::Delta { distance: 0 });
    let error = ThreadedEncoder::new(threaded(&options, 2)).err();
    assert!(matches!(error, Some(Error::InvalidOption { .. })));
}
