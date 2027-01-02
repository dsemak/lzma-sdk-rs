//! `XZ` decoder that decodes the blocks of a file in several threads.
//!
//! The caller's thread reads the container with the same code as [`Decoder`](crate::Decoder) and passes
//! the blocks to the workers. It decodes blocks itself if they do not have their sizes in the header or
//! need too much memory.

mod blocks;
mod memory;
mod options;
#[cfg(test)]
mod tests;
mod worker;

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use crate::coder::{self, check_memory_limit, fmt_coder, Step, StepState};
use crate::error::Result;
use crate::xz::reader::{required_memory, Container, Event};
#[cfg(test)]
use crate::xz::threaded::testing::BlockHook;
use crate::{CheckNotice, Error, LzmaAction};

use super::queue::{Input, Progress};
use super::segments::{new_segment, Segments, SEGMENT_SIZE};
use super::workers::Workers;

pub use options::ThreadedDecoderOptions;

use blocks::{Block, IdleDecoders, Room, Shared, Taken, Waited, Wanted};
use memory::{input_size, workers_memory, BlockMemory};
use worker::Worker;

/// Stateful `XZ` decoder that uses several threads.
///
/// The output and the errors are the same as those of [`Decoder`](crate::Decoder). Threads can only
/// decode blocks that have their sizes in the header. [`ThreadedEncoder`](crate::ThreadedEncoder) and
/// `xz -T` write such blocks. All other blocks, those that need more memory than
/// [`ThreadedDecoderOptions::with_threading_memory_limit`] allows, and all blocks if there is only one
/// thread are decoded in the direct mode: in the thread of the caller, one after the other, and with the
/// memory of [`Decoder`](crate::Decoder).
///
/// Threads start when there is a block for them, and stay for the blocks and streams that follow. If a
/// thread cannot start, the decoder goes on with those that run, or in the direct mode. Dropping the
/// decoder stops the threads and waits for them. They stop soon, also in the middle of a block.
///
/// # Example
///
/// ```rust
/// use std::num::NonZeroU32;
///
/// use lzma_sdk::{
///     DecoderOptions, LzmaAction, ThreadedDecoder, ThreadedDecoderOptions, XzOptions,
/// };
///
/// let data = b"some data ".repeat(300_000);
/// let options = XzOptions::default()
///     .with_block_size(1 << 20)
///     .with_force_write_sizes_in_header(true);
/// let compressed = lzma_sdk::xz::compress(&data, &options)?.compressed;
///
/// let threads = NonZeroU32::new(4).unwrap();
/// let options = ThreadedDecoderOptions::new(DecoderOptions::new(), threads)
///     .with_threading_memory_limit(1 << 30);
/// let mut decoder = ThreadedDecoder::new(options)?;
///
/// let mut restored = Vec::new();
/// let mut buffer = [0_u8; 4096];
/// let mut offset = 0;
/// while !decoder.is_finished() {
///     let (consumed, written) =
///         decoder.process(&compressed[offset..], &mut buffer, LzmaAction::Finish)?;
///     offset += consumed;
///     restored.extend_from_slice(&buffer[..written]);
/// }
/// assert!(restored == data);
/// assert_eq!(decoder.progress(), (compressed.len() as u64, data.len() as u64));
/// # Ok::<(), lzma_sdk::Error>(())
/// ```
pub struct ThreadedDecoder {
    progress: coder::Progress,
    driver: Driver,
}

impl ThreadedDecoder {
    /// Creates a decoder. It starts no threads yet and allocates no memory for them.
    ///
    /// # Errors
    ///
    /// At present this does not fail. If an allocation for a block fails, [`Self::process`] returns
    /// [`Error::Mem`].
    pub fn new(options: ThreadedDecoderOptions) -> Result<Self> {
        Ok(Self {
            progress: coder::Progress::default(),
            driver: Driver::new(options),
        })
    }

    /// Resets the decoder so it can process a new `XZ` stream, also after an error.
    ///
    /// The options and the last memory limit stay. The threads are stopped, and new ones start when
    /// there is a block for them.
    pub fn reset(&mut self) {
        self.driver.reset();
        self.progress.reset(None);
    }

    /// Decodes a chunk of `XZ`-encoded input into the provided output buffer.
    ///
    /// This works like [`Decoder::process`](crate::Decoder::process) with these differences:
    ///
    /// - The decoder takes input for several blocks before it has written their output. A call can use
    ///   all of the input and write nothing. The error for damaged data comes after the output of all
    ///   blocks before it, as in [`Decoder`](crate::Decoder), but more of the input can be used then.
    /// - If a call has no input, has input left that does not fit, or has [`LzmaAction::Finish`], it waits
    ///   for the threads until the output is full or waiting does not help. If the last call has filled
    ///   its output, a call without input waits only for the first bytes. So the caller can pass new
    ///   input only when the output was not filled completely.
    /// - With [`ThreadedDecoderOptions::with_timeout`] a call returns after that time, also with
    ///   `Ok((0, 0))`. It can then be repeated.
    /// - With [`LzmaAction::Run`] the decoder may need one more call to be finished after the last output.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Decoder::process`](crate::Decoder::process) in the same cases, and
    /// [`Error::Thread`] if a thread has panicked. This error and a failed allocation outside of the
    /// blocks can come before output that is not written yet.
    ///
    /// [`Error::MemoryLimit`] is only for the limit of [`Self::set_memory_limit`]. It comes when the
    /// output of all blocks before it is written.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let driver = &mut self.driver;
        // The caller has not seen a notice that came with a held byte.
        if !self.progress.has_held_byte() {
            driver.container.clear_notice();
        }
        let mut deadline = None;
        let has_no_room = output.is_empty();
        let mut is_output_full = self.progress.has_held_byte() && output.len() == 1;
        let result = self
            .progress
            .process(input, output, action, |input, output| {
                let is_last_input = action.is_finish();
                let step =
                    driver.decode(input, output, is_last_input, is_output_full, &mut deadline);
                // A second step only looks for the end of the stream.
                is_output_full = !has_no_room;
                step
            });
        if matches!(result, Err(Error::MemoryLimit { .. })) {
            driver.is_over_limit = true;
        }
        result
    }

    /// Returns `true` once the decoder has finished. See
    /// [`Decoder::is_finished`](crate::Decoder::is_finished).
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns why the last call of [`Self::process`] has stopped after a stream header, or `None` if it
    /// has not. All output of the streams before it is written then.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        let notice = self.driver.container.notice();
        notice.filter(|_| !self.progress.has_held_byte())
    }

    /// Returns the check ID of the current stream, or `None` before the end of the first stream header.
    /// See [`Decoder::check_id`](crate::Decoder::check_id).
    pub fn check_id(&self) -> Option<u8> {
        self.driver.container.check_id()
    }

    /// Returns the memory limit of the [`DecoderOptions`](crate::DecoderOptions) in bytes. `u64::MAX`
    /// means no limit.
    pub fn memory_limit(&self) -> u64 {
        self.driver.options.decoder.memory_limit
    }

    /// Changes the memory limit that [`Self::memory_limit`] returns, at any time. `u64::MAX` means no
    /// limit. The limit for the threads stays, and has no effect above this one.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`] if `limit` is less than [`Self::memory_usage`], which can be too
    /// low for a short time after a block has failed. The old limit stays then.
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        check_memory_limit(self.memory_usage(), limit)?;
        self.driver.options.decoder.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses.
    ///
    /// This is the most that the blocks in work can request, with the sizes from their headers, and what
    /// idle threads keep for the next block, with 4 KiB more for every thread. After
    /// [`Error::MemoryLimit`] it is the memory that the next block needs. See
    /// [`ThreadedDecoderOptions::with_threading_memory_limit`] for what is not included.
    ///
    /// When a block fails, the blocks after it do not count any more, but their threads can keep the
    /// memory for a short time. They have stopped when [`Self::process`] returns the error.
    pub fn memory_usage(&self) -> u64 {
        self.driver.memory_usage()
    }

    /// Returns the number of input bytes decoded and of output bytes made so far.
    ///
    /// Unlike [`Self::total_in`] and [`Self::total_out`] this follows the work of the threads. The
    /// numbers never go down. When the decoder is finished they are the totals.
    pub fn progress(&self) -> (u64, u64) {
        let workers = self.driver.shared.progress();
        let own = self.driver.own_progress;
        (own.input + workers.input, own.output + workers.output)
    }

    /// Returns the total number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the total number of decoded bytes written through [`Self::process`].
    pub fn total_out(&self) -> u64 {
        self.progress.total_out()
    }
}

impl fmt::Debug for ThreadedDecoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "ThreadedDecoder", totals, self.is_finished())
    }
}

/// Why the decoder takes no more input.
enum Need {
    Input,
    Work(Wanted),
    /// The call must return.
    Stop(StepState),
}

/// Reads the container and moves the data between the caller and the workers.
struct Driver {
    options: ThreadedDecoderOptions,
    container: Container,
    shared: Arc<Shared>,
    workers: Workers<Block, IdleDecoders>,
    /// Largest number of workers. With zero all blocks are decoded in the direct mode.
    threads: usize,
    /// Number of input bytes that the last block in the queue still needs, if it does not have all.
    open_block: Option<u64>,
    /// Output of the first block that the caller is getting.
    draining: Segments,
    /// An error of the container. The caller gets it after the blocks before it.
    error: Option<Error>,
    /// The caller got [`Error::MemoryLimit`] for the block whose header was read.
    is_over_limit: bool,
    /// The last call has filled its output.
    was_output_filled: bool,
    /// What was read and written without the workers.
    own_progress: Progress,
    #[cfg(test)]
    hook: Option<BlockHook>,
    /// Number of threads that can start before it fails.
    #[cfg(test)]
    spawns_left: usize,
}

impl Driver {
    fn new(options: ThreadedDecoderOptions) -> Self {
        let shared = Arc::new(Shared::new());
        Self {
            container: Container::new(),
            workers: Workers::new(&shared),
            shared,
            threads: max_threads(&options),
            options,
            open_block: None,
            draining: Segments::new(),
            error: None,
            is_over_limit: false,
            was_output_filled: false,
            own_progress: Progress::default(),
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            spawns_left: usize::MAX,
        }
    }

    /// Stops the workers and drops their blocks. New ones can start after this.
    fn stop_workers(&mut self) {
        let done = self.shared.progress();
        self.own_progress.input += done.input;
        self.own_progress.output += done.output;
        self.shared = Arc::new(Shared::new());
        self.workers = Workers::new(&self.shared);
    }

    fn reset(&mut self) {
        self.stop_workers();
        self.threads = max_threads(&self.options);
        self.container.reset();
        self.open_block = None;
        self.draining = Segments::new();
        self.error = None;
        self.is_over_limit = false;
        self.was_output_filled = false;
        self.own_progress = Progress::default();
    }

    fn memory_usage(&self) -> u64 {
        let used = coder::BASE_MEMORY
            .saturating_add(workers_memory(self.workers.len()))
            .saturating_add(self.container.data_memory_usage())
            .saturating_add(self.shared.memory_usage());
        if self.is_over_limit {
            used.max(self.container.memory_usage())
        } else {
            used
        }
    }

    fn room(&self) -> Room {
        Room {
            threads: self.threads,
            workers: self.workers.len(),
            memory: self.options.soft_limit(),
        }
    }

    /// Decodes until the input or the output ends or the caller must know something.
    ///
    /// `is_output_full` means that the caller has no room for output that is not in `output`. Then this
    /// does not wait for more output.
    fn decode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        is_last_input: bool,
        is_output_full: bool,
        deadline: &mut Option<Instant>,
    ) -> Step {
        let mut rest = input;
        let mut written = 0;
        let result = self.run(
            &mut rest,
            output,
            &mut written,
            is_last_input,
            is_output_full,
            deadline,
        );
        let state = result.unwrap_or_else(StepState::Failed);
        if matches!(state, StepState::Failed(_)) {
            // The caller must not get the error while a worker still has memory that does not count.
            self.stop_workers();
            self.draining = Segments::new();
        }
        self.was_output_filled = is_output_full || written == output.len();
        Step {
            consumed: input.len() - rest.len(),
            written,
            state,
        }
    }

    fn run(
        &mut self,
        input: &mut &[u8],
        output: &mut [u8],
        written: &mut usize,
        is_last_input: bool,
        is_output_full: bool,
        deadline: &mut Option<Instant>,
    ) -> Result<StepState> {
        let input_len = input.len();
        loop {
            self.write_output(output, written)?;
            let wanted = match self.take_input(input, output, written, is_last_input)? {
                Need::Stop(state) => return Ok(state),
                Need::Work(_) if is_output_full => Wanted::Nothing,
                Need::Work(wanted) => wanted,
                Need::Input => {
                    let has_used_input = input.len() != input_len;
                    let is_enough = has_used_input || (self.was_output_filled && *written != 0);
                    if is_enough && !is_last_input {
                        // The caller may have more input, and other threads can work on it.
                        self.write_output(output, written)?;
                        return Ok(StepState::InProgress);
                    }
                    Wanted::Nothing
                }
            };

            let has_output_room = *written < output.len();
            if !has_output_room && (*written != 0 || matches!(wanted, Wanted::Nothing)) {
                return Ok(StepState::InProgress);
            }
            if deadline.is_none() {
                *deadline = self
                    .options
                    .timeout
                    .and_then(|timeout| Instant::now().checked_add(timeout));
            }
            let is_drained = self.draining.is_empty();
            let waited = self.shared.wait_for_work(
                wanted,
                self.room(),
                is_drained,
                has_output_room && !is_output_full,
                *deadline,
            )?;
            match waited {
                Waited::Ready => {}
                Waited::TimedOut => return Ok(StepState::TimedOut),
                Waited::Stuck => return Ok(StepState::InProgress),
            }
        }
    }

    /// Writes the output that is ready to `output` after the first `written` bytes. Returns the error
    /// of a block when all output before it is written.
    fn write_output(&mut self, output: &mut [u8], written: &mut usize) -> Result<()> {
        loop {
            *written += self.draining.drain(&mut output[*written..]);
            if !self.draining.is_empty() {
                return Ok(());
            }
            match self.shared.take_output()? {
                Taken::Output(segments) => self.draining = segments,
                Taken::End(record) => {
                    // The empty list keeps its memory, which does not count without the block.
                    self.draining = Segments::new();
                    self.container.add_block(record)?;
                }
                Taken::Nothing => return Ok(()),
            }
        }
    }

    /// Takes input until something is missing. Blocks in the direct mode also write output here.
    fn take_input(
        &mut self,
        input: &mut &[u8],
        output: &mut [u8],
        written: &mut usize,
        is_last_input: bool,
    ) -> Result<Need> {
        loop {
            if let Some(left) = self.open_block {
                if input.is_empty() {
                    return Ok(Need::Input);
                }
                self.open_block = match self.add_block_input(input, left) {
                    Ok(left) => left,
                    Err(error) => {
                        self.shared.fail_last_block(error);
                        None
                    }
                };
                continue;
            }

            let is_queue_empty = !self.shared.has_blocks()?;
            if self.shared.has_failed_block()? {
                return Ok(Need::Work(Wanted::EmptyQueue));
            }
            if let Some(error) = &self.error {
                return Ok(if is_queue_empty {
                    Need::Stop(StepState::Failed(error.clone()))
                } else {
                    Need::Work(Wanted::EmptyQueue)
                });
            }
            if self.container.block_header().is_some() {
                match self.start_block(is_queue_empty) {
                    Ok(None) => continue,
                    Ok(Some(need)) => return Ok(need),
                    Err(error) => {
                        self.error = Some(error);
                        continue;
                    }
                }
            }
            if self.container.is_at_index() && !is_queue_empty {
                return Ok(Need::Work(Wanted::EmptyQueue));
            }

            let (input_len, old_written) = (input.len(), *written);
            let options = &self.options.decoder;
            let event = self
                .container
                .next(options, input, output, written, is_last_input);
            self.own_progress.input += (input_len - input.len()) as u64;
            self.own_progress.output += (*written - old_written) as u64;
            match event {
                Event::Block | Event::Index => {}
                Event::Stopped(StepState::InProgress) => return Ok(Need::Input),
                Event::Stopped(StepState::Failed(error)) => self.error = Some(error),
                Event::Stopped(state) => return Ok(Need::Stop(state)),
            }
        }
    }

    /// Passes up to one segment of input to the last block, which needs `left` bytes. Returns how much
    /// it needs after that, or `None` if it takes no more.
    fn add_block_input(&mut self, input: &mut &[u8], left: u64) -> Result<Option<u64>> {
        let bytes =
            &input[..usize::try_from(left).map_or(input.len(), |left| left.min(input.len()))];
        let Some(mut len) = self.shared.fill_input(bytes, left)? else {
            return Ok(None);
        };
        if len == 0 {
            let size = usize::try_from(left).unwrap_or(usize::MAX);
            let mut segment = new_segment(size.min(SEGMENT_SIZE))?;
            len = bytes.len().min(SEGMENT_SIZE);
            segment.extend_from_slice(&bytes[..len]);
            self.shared.add_input(Input {
                bytes: segment,
                is_last: len as u64 == left,
            })?;
        }
        *input = &input[len..];
        let left = left - len as u64;
        Ok((left != 0).then_some(left))
    }

    /// Starts the block whose header was read, in a thread or in the direct mode. Returns what it needs
    /// if it cannot start now.
    fn start_block(&mut self, is_queue_empty: bool) -> Result<Option<Need>> {
        let Some(header) = self.container.block_header() else {
            return Ok(None);
        };
        self.is_over_limit = false;
        let room = self.room();
        let sizes = BlockMemory::new(header).zip(input_size(header));
        let Some((memory, input_size)) = sizes.filter(|(memory, _)| room.can_fit(memory)) else {
            if !is_queue_empty {
                return Ok(Some(Need::Work(Wanted::EmptyQueue)));
            }
            let idle_limit = room.memory.saturating_sub(required_memory(header));
            if idle_limit < workers_memory(self.workers.len()) {
                self.stop_workers();
            }
            let decoder_limit = idle_limit - workers_memory(self.workers.len());
            self.shared.free_memory(decoder_limit);
            let result = self.container.start_block(&self.options.decoder);
            return Ok(result.err().map(Need::Stop));
        };

        if !room.can_fit_with_workers(&memory) {
            if !is_queue_empty {
                return Ok(Some(Need::Work(Wanted::EmptyQueue)));
            }
            self.stop_workers();
            return Ok(None);
        }
        let Some(needed_workers) = self.shared.needed_workers(room, &memory)? else {
            return Ok(Some(Need::Work(Wanted::Room(memory))));
        };
        self.container.free_data();
        if needed_workers > self.workers.len() && self.start_worker().is_err() {
            // Go on with the threads that run. The next attempt looks for room again.
            self.threads = self.workers.len();
            return Ok(None);
        }
        if let Some(header) = self.container.take_block() {
            let ignore_check = self.options.decoder.ignore_check;
            // There may be one more worker now.
            let room = self.room();
            self.shared.add_block(header, ignore_check, memory, room)?;
            self.open_block = Some(input_size);
        }
        Ok(None)
    }

    fn start_worker(&mut self) -> Result<()> {
        #[cfg(test)]
        let hook = self.hook.clone();
        #[cfg(test)]
        {
            self.spawns_left = self.spawns_left.checked_sub(1).ok_or(Error::Thread)?;
        }
        self.workers.start("xz-decoder", |shared| {
            let worker = Worker::new(
                shared,
                #[cfg(test)]
                hook,
            );
            worker.run()
        })
    }
}

/// Most workers. The caller goes through the whole queue for every block, which takes too long if there
/// are many more.
const MAX_THREADS: usize = 256;

/// Returns the largest number of workers. One worker is not faster than the caller's thread.
fn max_threads(options: &ThreadedDecoderOptions) -> usize {
    match options.threads.get() {
        1 => 0,
        threads => usize::try_from(threads).map_or(MAX_THREADS, |threads| threads.min(MAX_THREADS)),
    }
}
