//! The blocks that the caller's thread and the workers share.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::error::{Error, Result};

use super::segments::push_back;

/// Returns how many blocks may be in memory at once. With twice as many blocks as threads the other
/// threads can go on for a while if the first block takes long.
pub fn max_blocks(threads: usize) -> usize {
    threads.saturating_mul(2)
}

/// A block in the queue. `T` is what only the encoder or only the decoder needs.
pub struct Block<T> {
    /// Input that the worker has not taken yet.
    input: VecDeque<Vec<u8>>,
    is_input_ended: bool,
    /// The worker has used all input so far and waits for more.
    is_starved: bool,
    pub data: T,
}

impl<T> Block<T> {
    /// Copies input to the last piece in the queue, if it has room. `left` is the size of the input that
    /// the block does not have yet. Returns the number of bytes copied.
    pub fn fill_input(&mut self, input: &[u8], left: u64) -> usize {
        let Some(bytes) = self.input.back_mut() else {
            return 0;
        };
        let len = input.len().min(bytes.capacity() - bytes.len());
        if len != 0 {
            bytes.extend_from_slice(&input[..len]);
            self.is_input_ended = len as u64 == left;
        }
        len
    }

    /// Makes the worker stop after the input in the queue.
    pub fn end_input(&mut self) {
        self.is_input_ended = true;
    }

    /// Frees the input that the worker has not taken.
    pub fn drop_input(&mut self) {
        self.input = VecDeque::new();
    }

    pub fn is_starved(&self) -> bool {
        self.is_starved
    }

    /// Lets the tests look at the memory of the input.
    #[cfg(test)]
    pub fn input(&self) -> &VecDeque<Vec<u8>> {
        &self.input
    }
}

/// A piece of the input of a block.
pub struct Input {
    pub bytes: Vec<u8>,
    pub is_last: bool,
}

/// Number of bytes that the workers have coded and written.
#[derive(Clone, Copy, Default)]
pub struct Progress {
    pub input: u64,
    pub output: u64,
}

pub struct State<T, E> {
    /// The blocks in the order of the stream.
    pub blocks: VecDeque<Block<T>>,
    /// Number of the first block in `blocks`, counted from the start.
    first_block: u64,
    /// Number of the next block that no worker has taken.
    next_block: u64,
    progress: Progress,
    /// The first error that ends all work.
    error: Option<Error>,
    /// What does not belong to one block.
    pub extra: E,
}

impl<T, E> State<T, E> {
    /// Returns the block with this number if it is still in the queue.
    pub fn block(&mut self, number: u64) -> Option<&mut Block<T>> {
        let position = self.position(number)?;
        self.blocks.get_mut(position)
    }

    /// Returns the place of a block in the queue. It can be after the end.
    pub fn position(&self, number: u64) -> Option<usize> {
        usize::try_from(number.checked_sub(self.first_block)?).ok()
    }

    pub fn add_block(&mut self, data: T) -> Result<()> {
        let block = Block {
            input: VecDeque::new(),
            is_input_ended: false,
            is_starved: false,
            data,
        };
        push_back(&mut self.blocks, block)
    }

    pub fn pop_block(&mut self) -> Option<T> {
        let block = self.blocks.pop_front()?;
        self.first_block += 1;
        Some(block.data)
    }

    pub fn check(&self) -> Result<()> {
        match &self.error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// The state with its lock. The workers call the methods with a block number.
pub struct Shared<T, E = ()> {
    state: Mutex<State<T, E>>,
    /// Tells the workers to exit. It is set only under the lock, so no waiting worker misses it. The
    /// workers and the SDK encoders also read it without the lock.
    is_stopped: Arc<AtomicBool>,
    /// Workers without a block wait here.
    block_added: Condvar,
    /// The worker of the last block waits here. All other blocks have all of their input.
    input_added: Condvar,
    /// The caller waits here for output, finished blocks and errors.
    work_done: Condvar,
    /// A test waits here for the workers.
    #[cfg(test)]
    changed: Condvar,
}

impl<T, E: Default> Shared<T, E> {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                blocks: VecDeque::new(),
                first_block: 0,
                next_block: 0,
                progress: Progress::default(),
                error: None,
                extra: E::default(),
            }),
            is_stopped: Arc::new(AtomicBool::new(false)),
            block_added: Condvar::new(),
            input_added: Condvar::new(),
            work_done: Condvar::new(),
            #[cfg(test)]
            changed: Condvar::new(),
        }
    }
}

impl<T, E> Shared<T, E> {
    /// No code that changes the state can panic halfway, so a poisoned lock does no harm.
    pub fn lock(&self) -> MutexGuard<'_, State<T, E>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Passes input to the worker of the last block.
    pub fn add_input(&self, input: Input) -> Result<()> {
        let mut state = self.lock();
        state.check()?;
        if let Some(block) = state.blocks.back_mut() {
            if !input.bytes.is_empty() {
                push_back(&mut block.input, input.bytes)?;
            }
            block.is_input_ended = input.is_last;
            block.is_starved = false;
        }
        self.input_added.notify_one();
        Ok(())
    }

    /// Returns whether a block is left that the caller has not taken. An error also empties the queue,
    /// so it is returned here.
    pub fn has_blocks(&self) -> Result<bool> {
        let state = self.lock();
        state.check()?;
        Ok(!state.blocks.is_empty())
    }

    /// Waits until `check` returns something. Returns `None` after the deadline, and the error of a
    /// worker at once.
    pub fn wait<R>(
        &self,
        deadline: Option<Instant>,
        check: impl Fn(&State<T, E>) -> Option<R>,
    ) -> Result<Option<R>> {
        let mut state = self.lock();
        loop {
            state.check()?;
            let result = check(&state);
            if result.is_some() {
                return Ok(result);
            }

            state = match deadline {
                None => self
                    .work_done
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    let (state, _) = self
                        .work_done
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    state
                }
            };
        }
    }

    pub fn progress(&self) -> Progress {
        self.lock().progress
    }

    /// Makes all workers exit and frees the blocks.
    pub fn stop(&self) {
        self.stop_locked(&mut self.lock());
    }

    fn stop_locked(&self, state: &mut State<T, E>) {
        self.is_stopped.store(true, Ordering::Relaxed);
        state.blocks.clear();
        self.block_added.notify_all();
        self.input_added.notify_all();
        self.work_done.notify_all();
        #[cfg(test)]
        self.changed.notify_all();
    }

    /// Reports an error to the caller and stops the other workers.
    pub fn fail(&self, error: Error) {
        let mut state = self.lock();
        state.error.get_or_insert(error);
        self.stop_locked(&mut state);
    }

    pub fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Relaxed)
    }

    /// Returns the flag that stops the encoder of a worker.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_stopped)
    }

    /// Wakes a worker for a new block.
    pub fn notify_block_added(&self) {
        self.block_added.notify_one();
    }

    /// Wakes the workers that wait for input that will not come.
    pub fn notify_input_ended(&self) {
        self.input_added.notify_all();
    }

    /// Wakes the caller for output.
    pub fn notify_output_added(&self) {
        self.work_done.notify_one();
    }

    /// Wakes the caller for a block that has ended.
    pub fn notify_block_ended(&self) {
        self.work_done.notify_one();
        #[cfg(test)]
        self.changed.notify_all();
    }

    /// Waits for a block that no worker has taken, and returns its number and what `take` gets from it.
    /// Returns `None` if the worker must exit.
    pub fn take_block<R>(&self, take: impl Fn(&mut T) -> R) -> Option<(u64, R)> {
        let mut state = self.lock();
        loop {
            if self.is_stopped() {
                return None;
            }
            let number = state.next_block;
            if let Some(block) = state.block(number) {
                let taken = take(&mut block.data);
                state.next_block += 1;
                #[cfg(test)]
                self.changed.notify_all();
                return Some((number, taken));
            }
            state = self
                .block_added
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits for more input of a block. Returns `None` if the worker must leave the block.
    ///
    /// `before_wait` runs before every wait.
    pub fn take_input(
        &self,
        number: u64,
        mut before_wait: impl FnMut(&mut T) -> Result<()>,
    ) -> Result<Option<Input>> {
        let mut state = self.lock();
        loop {
            if self.is_stopped() {
                return Ok(None);
            }
            let Some(block) = state.block(number) else {
                return Ok(None);
            };
            let bytes = block.input.pop_front();
            if bytes.is_some() || block.is_input_ended {
                return Ok(Some(Input {
                    bytes: bytes.unwrap_or_default(),
                    is_last: block.is_input_ended && block.input.is_empty(),
                }));
            }
            before_wait(&mut block.data)?;
            block.is_starved = true;
            self.work_done.notify_one();
            #[cfg(test)]
            self.changed.notify_all();
            state = self
                .input_added
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn add_progress(&self, added: Progress) {
        let mut state = self.lock();
        state.progress.input += added.input;
        state.progress.output += added.output;
        #[cfg(test)]
        self.changed.notify_all();
    }
}

/// Lets the tests look at the queue.
#[cfg(test)]
impl<T, E> Shared<T, E> {
    /// Returns the number of blocks in the queue.
    pub fn block_count(&self) -> usize {
        self.lock().blocks.len()
    }

    pub fn error(&self) -> Option<Error> {
        self.lock().error.clone()
    }

    /// Waits until the workers have coded more than `count` bytes of input.
    pub fn wait_for_progress(&self, count: u64) {
        self.wait_for(|state| state.progress.input > count);
    }

    pub fn wait_for_error(&self) {
        self.wait_for(|state| state.error.is_some());
    }

    /// Fails the test after a long time, so that it does not hang.
    pub fn wait_for(&self, is_reached: impl Fn(&State<T, E>) -> bool) {
        let timeout = std::time::Duration::from_secs(120);
        let (_state, result) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |state| !is_reached(state))
            .unwrap_or_else(PoisonError::into_inner);
        assert!(!result.timed_out(), "the workers do not go on");
    }
}
