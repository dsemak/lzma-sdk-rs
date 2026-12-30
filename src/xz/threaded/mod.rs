//! `XZ` encoder that codes the blocks of a stream in several threads.
//!
//! Each block is coded by one worker with an SDK encoder of its own, in the same way as the
//! single-threaded [`Encoder`](super::Encoder) does it. The SDK has no state that the encoders share,
//! apart from the checksum tables, which are set up once before their first use.

mod options;
mod queue;
#[cfg(test)]
mod tests;
mod worker;

use std::fmt;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use crate::encode::{Call, CallState};
use crate::error::{Error, Result};
use crate::stream::OutputQueue;
use crate::{fmt_coder, Filter, Lzma2Options, LzmaAction, XzOptions};

use super::container::{stream_header, Index};

pub use options::ThreadedOptions;

use options::{check_options, ThreadMemory};
use queue::{new_segment, Input, Segments, Shared, Waited, Wanted, SEGMENT_SIZE};

/// The block that takes input. It is the last one in the queue.
struct OpenBlock {
    /// Number of bytes that fit in the block after the ones in `segment`.
    left: u64,
    /// Input that the worker has not got yet.
    segment: Vec<u8>,
}

/// Streaming `XZ` encoder that uses several threads.
///
/// The input is cut into blocks, and each thread codes one block at a time. The output is the same for
/// any number of threads. It is also the same as that of [`Encoder`](crate::Encoder) with the same block
/// size and [`XzOptions::with_force_write_sizes_in_header`].
///
/// Threads start when there is a block for them. The memory use is limited by the options and the
/// number of threads, see [`ThreadedOptions::memory_usage`]. Dropping the encoder stops the threads and
/// waits for them. They stop soon, also in the middle of a block.
///
/// # Example
///
/// ```rust
/// use std::num::NonZeroU32;
///
/// use lzma_sdk::{LzmaAction, ThreadedEncoder, ThreadedOptions, XzOptions};
///
/// let input = b"some data ".repeat(300_000);
/// let options = XzOptions::default().with_block_size(1 << 20);
/// let threads = NonZeroU32::new(4).unwrap();
/// let options = ThreadedOptions::new(options, threads).with_memory_limit(1 << 30);
/// let mut encoder = ThreadedEncoder::new(options)?;
/// assert!(encoder.threads() <= 4);
///
/// let mut compressed = Vec::new();
/// let mut buffer = [0_u8; 4096];
/// let mut offset = 0;
/// while !encoder.is_finished() {
///     let (consumed, written) =
///         encoder.process(&input[offset..], &mut buffer, LzmaAction::Finish)?;
///     offset += consumed;
///     compressed.extend_from_slice(&buffer[..written]);
/// }
/// assert_eq!(encoder.progress(), (input.len() as u64, compressed.len() as u64));
/// # Ok::<(), lzma_sdk::Error>(())
/// ```
pub struct ThreadedEncoder {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    /// Largest number of workers.
    threads: u32,
    options: ThreadedOptions,
    /// Options for the next block, with the block size filled in.
    block_options: Arc<XzOptions>,
    block_size: u64,
    /// Memory for the options of the next block.
    block_memory: ThreadMemory,
    /// Memory for the options of the blocks started so far. A worker keeps its encoder between blocks.
    used_memory: ThreadMemory,
    open_block: Option<OpenBlock>,
    /// The finished block that the caller is getting.
    draining: Segments,
    /// The stream header and the index.
    container: OutputQueue,
    /// Number of bytes that have been put in `container`.
    container_size: u64,
    index: Index,
    is_index_written: bool,
    calls: CallState,
    #[cfg(test)]
    hook: Option<worker::BlockHook>,
    /// Makes the start of every thread fail.
    #[cfg(test)]
    spawn_fails: bool,
    /// Makes a worker fail after the next call has looked for finished blocks.
    #[cfg(test)]
    late_error: Option<Error>,
}

impl ThreadedEncoder {
    /// Creates an encoder. It starts no threads yet and allocates no memory for them.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`] if not even one thread fits in the memory limit,
    /// [`Error::InvalidOption`] if the block size is too large, or the errors of
    /// [`Encoder::new`](crate::Encoder::new).
    pub fn new(options: ThreadedOptions) -> Result<Self> {
        let block_options = options.resolved_xz()?;
        check_options(&block_options)?;
        let block_memory = ThreadMemory::new(&block_options)?;
        let threads = options.allowed_threads(block_memory)?;

        let mut container = OutputQueue::new();
        container.push(&stream_header(block_options.check()))?;
        Ok(Self {
            shared: Arc::new(Shared::new(threads)),
            workers: Vec::new(),
            threads,
            block_size: options.block_size()?,
            options,
            block_options: Arc::new(block_options),
            block_memory,
            used_memory: ThreadMemory::default(),
            open_block: None,
            draining: Segments::new(),
            container_size: container.len() as u64,
            container,
            index: Index::new(),
            is_index_written: false,
            calls: CallState::new(),
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            spawn_fails: false,
            #[cfg(test)]
            late_error: None,
        })
    }

    /// Processes the next chunk of input and writes encoded bytes into `output`.
    ///
    /// This works like [`Encoder::process`](crate::Encoder::process) with these differences:
    ///
    /// - If the call can neither use input nor write output, it waits for the threads. With
    ///   [`ThreadedOptions::with_timeout`] it returns `Ok((0, 0))` after that time. The call can then
    ///   be repeated. With [`LzmaAction::Run`] and no input it never waits.
    /// - [`LzmaAction::FullBarrier`] is complete when the threads have all input. The output of the
    ///   blocks before it follows in later calls. [`LzmaAction::FullFlush`] is complete when all output
    ///   is written.
    /// - [`LzmaAction::SyncFlush`] is not supported.
    ///
    /// If the caller takes no output, the encoder stops using input when it has two blocks for every
    /// thread.
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] and [`Error::OutputEof`] in the same cases as
    /// [`Encoder::process`](crate::Encoder::process), and [`Error::UnsupportedFeature`] for
    /// [`LzmaAction::SyncFlush`]. These errors do not end the stream.
    ///
    /// After any other error every call returns the same error, and the threads stop. This is
    /// [`Error::Mem`] if an allocation has failed, or [`Error::Thread`] if a thread did not start or has
    /// panicked. If a call uses input or writes output before it finds the error, it returns `Ok` with
    /// the counts, and the next call returns the error.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.calls.check_call(input, action, || match action {
            LzmaAction::SyncFlush => Err(Error::UnsupportedFeature(
                "a sync flush does not work with several threads".into(),
            )),
            _ => Ok(()),
        })?;

        let mut call = Call {
            consumed: 0,
            written: 0,
            is_flushed: false,
            result: Ok(()),
        };
        let mut is_timed_out = false;
        call.result = self.run(input, output, action, &mut call, &mut is_timed_out);
        if let Err(error) = &call.result {
            self.shared.fail(error.clone());
            self.container.clear();
            self.draining = Segments::new();
            self.open_block = None;
        }

        let counts = self.calls.end_call(input.len(), action, call)?;
        let is_unfinished = action.is_finish() && !self.is_finished();
        if counts == (0, 0) && !is_timed_out && (is_unfinished || self.calls.has_pending_flush()) {
            return Err(Error::OutputEof);
        }
        Ok(counts)
    }

    /// Does the work of [`Self::process`] and counts it in `call`.
    fn run(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
        call: &mut Call,
        is_timed_out: &mut bool,
    ) -> Result<()> {
        let mut deadline = None;
        loop {
            self.write_output(output, &mut call.written)?;
            self.take_input(input, &mut call.consumed)?;

            let is_input_used = call.consumed == input.len();
            if is_input_used && action != LzmaAction::Run {
                self.end_block()?;
            }
            if is_input_used && action.is_finish() {
                self.calls.end_input();
            }
            if is_input_used && action == LzmaAction::FullBarrier {
                call.is_flushed = true;
                return Ok(());
            }

            #[cfg(test)]
            if let Some(error) = self.late_error.take() {
                self.shared.fail(error);
            }
            let is_drained = !self.shared.has_blocks()? && self.draining.is_empty();
            if self.calls.is_input_ended() && is_drained && !self.is_index_written {
                let old_len = self.container.len();
                self.index
                    .write(self.block_options.check(), &mut self.container)?;
                self.container_size += (self.container.len() - old_len) as u64;
                self.is_index_written = true;
                self.write_output(output, &mut call.written)?;
            }
            if is_input_used && action == LzmaAction::FullFlush {
                call.is_flushed = is_drained && self.container.is_empty();
            }

            let has_progress = call.consumed != 0 || call.written != 0;
            if has_progress || call.is_flushed || (is_input_used && action == LzmaAction::Run) {
                return Ok(());
            }

            let wanted = Wanted {
                new_block: !is_input_used,
                output: !output.is_empty(),
            };
            if deadline.is_none() {
                deadline = self
                    .options
                    .timeout()
                    .and_then(|timeout| Instant::now().checked_add(timeout));
            }
            match self.shared.wait(wanted, self.draining_count(), deadline)? {
                Waited::Ready => {}
                Waited::TimedOut => {
                    *is_timed_out = true;
                    return Ok(());
                }
                Waited::Stuck => return Ok(()),
            }
        }
    }

    /// Returns the number of blocks that have left the queue but not the memory.
    fn draining_count(&self) -> usize {
        usize::from(!self.draining.is_empty())
    }

    /// Writes as much as possible to `output` after the first `written` bytes.
    fn write_output(&mut self, output: &mut [u8], written: &mut usize) -> Result<()> {
        loop {
            // The index is written only when no block is left, so this keeps the order.
            *written += self.container.drain(&mut output[*written..]);
            *written += self.draining.drain(&mut output[*written..]);
            if !self.container.is_empty() || !self.draining.is_empty() {
                return Ok(());
            }
            let Some(block) = self.shared.take_finished()? else {
                return Ok(());
            };
            self.index.append(&block.index)?;
            self.draining = block.data;
        }
    }

    /// Passes input after the first `consumed` bytes to the workers until there is no room for it.
    fn take_input(&mut self, input: &[u8], consumed: &mut usize) -> Result<()> {
        while *consumed < input.len() {
            if self.open_block.is_none() && !self.start_block()? {
                return Ok(());
            }
            let Some(block) = &mut self.open_block else {
                return Ok(());
            };
            if block.segment.capacity() == 0 {
                let size = usize::try_from(block.left).unwrap_or(usize::MAX);
                block.segment = new_segment(size.min(SEGMENT_SIZE))?;
            }

            let rest = &input[*consumed..];
            let block_left = usize::try_from(block.left).unwrap_or(usize::MAX);
            let count = rest
                .len()
                .min(block_left)
                .min(SEGMENT_SIZE - block.segment.len());
            block.segment.extend_from_slice(&rest[..count]);
            block.left -= count as u64;
            *consumed += count;

            if block.left == 0 {
                self.end_block()?;
            } else if block.segment.len() == SEGMENT_SIZE {
                let bytes = std::mem::take(&mut block.segment);
                self.shared.add_input(Input {
                    bytes,
                    is_last: false,
                })?;
            }
        }
        Ok(())
    }

    /// Starts a block, and a worker if all others have a block. Returns whether there was room.
    fn start_block(&mut self) -> Result<bool> {
        let draining = self.draining_count();
        let Some(needed_workers) = self.shared.add_block(&self.block_options, draining)? else {
            return Ok(false);
        };
        self.used_memory = self.used_memory.max(self.block_memory);
        self.open_block = Some(OpenBlock {
            left: self.block_size,
            segment: Vec::new(),
        });

        if needed_workers > self.workers.len() {
            #[cfg(test)]
            if self.spawn_fails {
                return Err(Error::Thread);
            }
            self.workers.try_reserve(1).map_err(|_| Error::Mem)?;
            self.workers.push(worker::spawn(
                &self.shared,
                #[cfg(test)]
                self.hook.clone(),
            )?);
        }
        Ok(true)
    }

    /// Ends the open block, if there is one.
    fn end_block(&mut self) -> Result<()> {
        match self.open_block.take() {
            Some(block) => self.shared.add_input(Input {
                bytes: block.segment,
                is_last: true,
            }),
            None => Ok(()),
        }
    }

    /// Returns `true` once the encoded stream has been fully drained.
    pub fn is_finished(&self) -> bool {
        !self.calls.has_failed() && self.is_index_written && self.container.is_empty()
    }

    /// Returns `true` once the last flushing action is complete.
    ///
    /// It stays `true` until the next call that takes input or finishes the stream.
    pub fn is_flushed(&self) -> bool {
        self.calls.is_flushed()
    }

    /// Sets the `LZMA2` options and the filters for the blocks that follow.
    ///
    /// This is possible while no block is open: before the first input, after a complete
    /// [`LzmaAction::FullFlush`] or [`LzmaAction::FullBarrier`], and when the input so far ends exactly
    /// at the end of a block. The blocks that the threads already have keep their options. The check
    /// and the block size of the stream stay the same.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] at any other time, [`Error::MemoryLimit`] if the limit does not allow the
    /// options for [`Self::threads`] threads, or the errors of [`Self::new`]. After an error the encoder
    /// goes on with the old options and filters.
    ///
    /// The threads keep their old encoders until they get a new block, and blocks with the old options can
    /// still be in memory, so the memory limit counts them too. After a complete
    /// [`LzmaAction::FullFlush`] no block is left, and options that did not fit before may fit then.
    pub fn update_filters(&mut self, lzma2: Lzma2Options, filters: &[Filter]) -> Result<()> {
        self.calls.check_update()?;
        if self.open_block.is_some() {
            return Err(Error::Param);
        }
        let options = XzOptions::clone(&self.block_options)
            .with_lzma2_options(lzma2)
            .with_filters(filters);
        check_options(&options)?;

        // After an error of a thread the queue is empty, and the next call of `process` returns the error.
        let has_blocks = self.shared.has_blocks().unwrap_or(false) || !self.draining.is_empty();
        if !has_blocks {
            self.used_memory = self.used_memory.without_blocks();
        }
        let block_memory = ThreadMemory::new(&options)?;
        self.options
            .check_memory(self.used_memory.max(block_memory), self.threads)?;
        self.block_memory = block_memory;
        self.block_options = Arc::new(options);
        Ok(())
    }

    /// Returns the largest number of threads that the encoder uses. It is less than the number in the
    /// options if the memory limit does not allow more.
    pub fn threads(&self) -> u32 {
        self.threads
    }

    /// Returns the number of input bytes coded and of output bytes made so far.
    ///
    /// Unlike [`Self::total_in`] and [`Self::total_out`] this follows the work of the threads, with the
    /// blocks that are not finished. The numbers never go down. At the end of the stream they are the
    /// totals.
    pub fn progress(&self) -> (u64, u64) {
        let progress = self.shared.progress();
        (progress.input, self.container_size + progress.output)
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.calls.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`].
    pub fn total_out(&self) -> u64 {
        self.calls.total_out()
    }
}

impl fmt::Debug for ThreadedEncoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "ThreadedEncoder", totals, self.is_finished())
    }
}

impl Drop for ThreadedEncoder {
    fn drop(&mut self) {
        self.shared.stop();
        for worker in self.workers.drain(..) {
            // The worker catches its panics, so there is no error to report.
            let _ = worker.join();
        }
    }
}
