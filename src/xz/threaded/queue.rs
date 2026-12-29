//! The blocks that the caller's thread and the workers share.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::error::{Error, Result};
use crate::xz::container::Index;
use crate::{drain_pending, XzOptions};

/// Size of the pieces in which the data of a block is allocated and passed on.
pub(super) const SEGMENT_SIZE: usize = 1 << 16;

/// Returns how many blocks may be in memory at once. With twice as many blocks as threads the other
/// threads can go on for a while if the first block takes long.
pub(super) fn max_blocks(threads: usize) -> usize {
    threads.saturating_mul(2)
}

/// Returns an empty buffer with room for `size` bytes.
pub(super) fn new_segment(size: usize) -> Result<Vec<u8>> {
    let mut segment = Vec::new();
    let is_reserved = segment.try_reserve_exact(size).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::test_alloc::take_allocation();
    if !is_reserved {
        return Err(Error::Mem);
    }
    Ok(segment)
}

fn push_back<T>(queue: &mut VecDeque<T>, value: T) -> Result<()> {
    queue.try_reserve(1).map_err(|_| Error::Mem)?;
    queue.push_back(value);
    Ok(())
}

/// Encoded data in pieces, which are freed one by one.
pub(super) struct Segments {
    segments: VecDeque<Vec<u8>>,
    /// Number of bytes of the first segment that the caller has got.
    offset: usize,
}

impl Segments {
    pub(super) fn new() -> Self {
        Self {
            segments: VecDeque::new(),
            offset: 0,
        }
    }

    pub(super) fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let segment = match self.segments.back_mut() {
                Some(segment) if segment.len() < segment.capacity() => segment,
                _ => {
                    push_back(&mut self.segments, new_segment(SEGMENT_SIZE)?)?;
                    continue;
                }
            };
            let count = bytes.len().min(segment.capacity() - segment.len());
            segment.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
        }
        Ok(())
    }

    /// Puts `bytes` before the data. Nothing may have been drained yet.
    pub(super) fn push_front(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.segments.try_reserve(1).map_err(|_| Error::Mem)?;
        self.segments.push_front(bytes);
        Ok(())
    }

    /// Moves bytes to `output` and returns their number.
    pub(super) fn drain(&mut self, output: &mut [u8]) -> usize {
        let mut written = 0;
        while let Some(segment) = self.segments.front() {
            written += drain_pending(segment, &mut self.offset, &mut output[written..]);
            if self.offset < segment.len() {
                break;
            }
            self.segments.pop_front();
            self.offset = 0;
        }
        written
    }

    pub(super) fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

/// A complete block.
pub(super) struct FinishedBlock {
    pub(super) data: Segments,
    /// Index with only this block.
    pub(super) index: Index,
}

struct Block {
    options: Arc<XzOptions>,
    /// Input that the worker has not taken yet.
    input: VecDeque<Vec<u8>>,
    is_input_ended: bool,
    finished: Option<FinishedBlock>,
}

/// A piece of the input of a block.
pub(super) struct Input {
    pub(super) bytes: Vec<u8>,
    pub(super) is_last: bool,
}

/// Number of bytes that the workers have coded and written.
#[derive(Clone, Copy, Default)]
pub(super) struct Progress {
    pub(super) input: u64,
    pub(super) output: u64,
}

/// What the caller waits for.
#[derive(Clone, Copy)]
pub(super) struct Wanted {
    /// The start of a new block.
    pub(super) new_block: bool,
    /// The next block of the output.
    pub(super) output: bool,
}

pub(super) enum Waited {
    Ready,
    TimedOut,
    /// The workers cannot do what the caller waits for before the caller takes output.
    Stuck,
}

struct State {
    /// The blocks in the order of the stream. A block leaves the queue when it is finished and the
    /// caller gets to it.
    blocks: VecDeque<Block>,
    /// Number of the first block in `blocks`, counted from the start of the stream.
    first_block: u64,
    /// Number of the next block that no worker has taken.
    next_block: u64,
    /// Number of blocks in `blocks` that are not finished.
    unfinished: usize,
    progress: Progress,
    /// The first error.
    error: Option<Error>,
}

impl State {
    fn block(&mut self, number: u64) -> Option<&mut Block> {
        let position = usize::try_from(number.checked_sub(self.first_block)?).ok()?;
        self.blocks.get_mut(position)
    }

    fn check(&self) -> Result<()> {
        match &self.error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn is_first_finished(&self) -> bool {
        self.blocks
            .front()
            .is_some_and(|block| block.finished.is_some())
    }
}

/// The state with its lock. The workers call the methods with a block number.
pub(super) struct Shared {
    state: Mutex<State>,
    /// Tells the workers to exit. It is set only under the lock, so no waiting worker misses it. The
    /// SDK encoders read it without the lock.
    is_stopped: Arc<AtomicBool>,
    threads: usize,
    /// Workers without a block wait here.
    block_added: Condvar,
    /// The worker of the last block waits here. All other blocks have all of their input.
    input_added: Condvar,
    /// The caller waits here for finished blocks and errors.
    block_finished: Condvar,
    /// A test waits here for the workers.
    #[cfg(test)]
    changed: Condvar,
}

impl Shared {
    pub(super) fn new(threads: u32) -> Self {
        Self {
            state: Mutex::new(State {
                blocks: VecDeque::new(),
                first_block: 0,
                next_block: 0,
                unfinished: 0,
                progress: Progress::default(),
                error: None,
            }),
            is_stopped: Arc::new(AtomicBool::new(false)),
            threads: usize::try_from(threads).unwrap_or(usize::MAX),
            block_added: Condvar::new(),
            input_added: Condvar::new(),
            block_finished: Condvar::new(),
            #[cfg(test)]
            changed: Condvar::new(),
        }
    }

    /// No code that changes the state can panic halfway, so a poisoned lock does no harm.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether there is room for a new block. `draining` is the number of blocks that the caller has
    /// taken from the queue and still keeps in memory.
    fn has_room(&self, state: &State, draining: usize) -> bool {
        state.unfinished < self.threads && state.blocks.len() + draining < max_blocks(self.threads)
    }

    /// Starts a new block if there is room for it. Returns the number of unfinished blocks then, which
    /// is the number of workers needed.
    pub(super) fn add_block(
        &self,
        options: &Arc<XzOptions>,
        draining: usize,
    ) -> Result<Option<usize>> {
        let mut state = self.lock();
        state.check()?;
        if !self.has_room(&state, draining) {
            return Ok(None);
        }
        let block = Block {
            options: Arc::clone(options),
            input: VecDeque::new(),
            is_input_ended: false,
            finished: None,
        };
        push_back(&mut state.blocks, block)?;
        state.unfinished += 1;
        self.block_added.notify_one();
        Ok(Some(state.unfinished))
    }

    /// Passes input to the worker of the last block.
    pub(super) fn add_input(&self, input: Input) -> Result<()> {
        let mut state = self.lock();
        state.check()?;
        if let Some(block) = state.blocks.back_mut() {
            if !input.bytes.is_empty() {
                push_back(&mut block.input, input.bytes)?;
            }
            block.is_input_ended = input.is_last;
        }
        self.input_added.notify_one();
        Ok(())
    }

    /// Takes the next block of the stream from the queue if it is finished.
    pub(super) fn take_finished(&self) -> Result<Option<FinishedBlock>> {
        let mut state = self.lock();
        state.check()?;
        if !state.is_first_finished() {
            return Ok(None);
        }
        state.first_block += 1;
        Ok(state.blocks.pop_front().and_then(|block| block.finished))
    }

    /// Returns whether a block is left that the caller has not taken. An error also empties the queue,
    /// so it is returned here.
    pub(super) fn has_blocks(&self) -> Result<bool> {
        let state = self.lock();
        state.check()?;
        Ok(!state.blocks.is_empty())
    }

    /// Waits until something that the caller wants is there. Returns the error of a worker at once.
    pub(super) fn wait(
        &self,
        wanted: Wanted,
        draining: usize,
        deadline: Option<Instant>,
    ) -> Result<Waited> {
        let mut state = self.lock();
        loop {
            state.check()?;
            if (wanted.output && state.is_first_finished())
                || (wanted.new_block && self.has_room(&state, draining))
            {
                return Ok(Waited::Ready);
            }
            let has_block_room = state.blocks.len() + draining < max_blocks(self.threads);
            let can_get_output = wanted.output && !state.blocks.is_empty();
            if !can_get_output && !(wanted.new_block && has_block_room) {
                return Ok(Waited::Stuck);
            }

            state = match deadline {
                None => self
                    .block_finished
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(Waited::TimedOut);
                    }
                    let (state, _) = self
                        .block_finished
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    state
                }
            };
        }
    }

    pub(super) fn progress(&self) -> Progress {
        self.lock().progress
    }

    /// Makes all workers exit and frees the blocks.
    pub(super) fn stop(&self) {
        self.stop_locked(&mut self.lock());
    }

    fn stop_locked(&self, state: &mut State) {
        self.is_stopped.store(true, Ordering::Relaxed);
        state.blocks.clear();
        self.block_added.notify_all();
        self.input_added.notify_all();
        self.block_finished.notify_all();
        #[cfg(test)]
        self.changed.notify_all();
    }

    /// Reports an error to the caller and stops the other workers.
    pub(super) fn fail(&self, error: Error) {
        let mut state = self.lock();
        state.error.get_or_insert(error);
        self.stop_locked(&mut state);
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Relaxed)
    }

    /// Returns the flag that stops the encoder of a worker.
    pub(super) fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_stopped)
    }

    /// Waits for a block that no worker has taken. Returns `None` if the worker must exit.
    pub(super) fn take_block(&self) -> Option<(u64, Arc<XzOptions>)> {
        let mut state = self.lock();
        loop {
            if self.is_stopped() {
                return None;
            }
            let number = state.next_block;
            if let Some(block) = state.block(number) {
                let options = Arc::clone(&block.options);
                state.next_block += 1;
                return Some((number, options));
            }
            state = self
                .block_added
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits for more input of a block. Returns `None` if the worker must exit.
    pub(super) fn take_input(&self, number: u64) -> Option<Input> {
        let mut state = self.lock();
        loop {
            if self.is_stopped() {
                return None;
            }
            let block = state.block(number)?;
            let bytes = block.input.pop_front();
            if bytes.is_some() || block.is_input_ended {
                return Some(Input {
                    bytes: bytes.unwrap_or_default(),
                    is_last: block.is_input_ended && block.input.is_empty(),
                });
            }
            state = self
                .input_added
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(super) fn add_progress(&self, added: Progress) {
        let mut state = self.lock();
        state.progress.input += added.input;
        state.progress.output += added.output;
        #[cfg(test)]
        self.changed.notify_all();
    }

    pub(super) fn finish_block(&self, number: u64, finished: FinishedBlock) {
        let mut state = self.lock();
        if let Some(block) = state.block(number) {
            block.finished = Some(finished);
            state.unfinished -= 1;
            self.block_finished.notify_one();
            #[cfg(test)]
            self.changed.notify_all();
        }
    }
}

/// Lets the tests look at the queue.
#[cfg(test)]
impl Shared {
    /// Returns the number of blocks in the queue.
    pub(super) fn block_count(&self) -> usize {
        self.lock().blocks.len()
    }

    pub(super) fn error(&self) -> Option<Error> {
        self.lock().error.clone()
    }

    /// Waits until all blocks in the queue are finished.
    pub(super) fn wait_until_finished(&self) {
        self.wait_for(|state| state.unfinished == 0);
    }

    /// Waits until the workers have coded more than `count` bytes of input.
    pub(super) fn wait_for_progress(&self, count: u64) {
        self.wait_for(|state| state.progress.input > count);
    }

    pub(super) fn wait_for_error(&self) {
        self.wait_for(|state| state.error.is_some());
    }

    /// Fails the test after a long time, so that it does not hang.
    fn wait_for(&self, is_reached: impl Fn(&State) -> bool) {
        let timeout = std::time::Duration::from_secs(120);
        let (_state, result) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |state| !is_reached(state))
            .unwrap_or_else(PoisonError::into_inner);
        assert!(!result.timed_out(), "the workers do not go on");
    }

    /// Returns the memory for the data of all blocks in the queue.
    pub(super) fn data_capacity(&self) -> usize {
        let state = self.lock();
        let segments = state.blocks.iter().flat_map(|block| {
            let output = block.finished.iter().flat_map(|block| &block.data.segments);
            block.input.iter().chain(output)
        });
        segments.map(Vec::capacity).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{Segments, SEGMENT_SIZE};

    #[test]
    fn segments_keep_the_order_and_free_what_is_drained() {
        let data: Vec<u8> = (0..3 * SEGMENT_SIZE + 5).map(|i| (i / 7) as u8).collect();
        let mut segments = Segments::new();
        for part in data.chunks(40_000) {
            segments.push(part).unwrap();
        }
        segments.push_front(b"head".to_vec()).unwrap();
        assert_eq!(segments.segments.len(), 5);

        let mut output = vec![0; data.len() + 100];
        assert_eq!(segments.drain(&mut []), 0);
        assert_eq!(segments.drain(&mut output[..4]), 4);
        assert_eq!(&output[..4], b"head");
        assert_eq!(segments.segments.len(), 4);
        assert_eq!(segments.drain(&mut output), data.len());
        assert!(output[..data.len()] == data);
        assert!(segments.is_empty());
    }
}
