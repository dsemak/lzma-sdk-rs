//! The queue of the encoder.

use std::sync::Arc;
use std::time::Instant;

use crate::error::Result;
use crate::xz::container::Index;
use crate::xz::threaded::queue::{self, max_blocks, State};
use crate::xz::threaded::segments::Segments;
use crate::XzOptions;

/// A complete block.
pub(super) struct FinishedBlock {
    pub(super) data: Segments,
    /// Index with only this block.
    pub(super) index: Index,
}

pub(super) struct Block {
    options: Arc<XzOptions>,
    /// A block leaves the queue when it is finished and the caller gets to it.
    finished: Option<FinishedBlock>,
}

pub(super) type Shared = queue::Shared<Block>;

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

/// How many blocks there may be.
#[derive(Clone, Copy)]
pub(super) struct Room {
    pub(super) threads: usize,
    /// Number of blocks that the caller has taken from the queue and still keeps in memory.
    pub(super) draining: usize,
}

impl Room {
    fn allows_block(self, state: &State<Block, ()>) -> bool {
        state.blocks.len() + self.draining < max_blocks(self.threads)
    }

    /// Whether a new block can start now.
    fn has_block(self, state: &State<Block, ()>) -> bool {
        unfinished(state) < self.threads && self.allows_block(state)
    }
}

fn unfinished(state: &State<Block, ()>) -> usize {
    let blocks = state.blocks.iter();
    blocks.filter(|block| block.data.finished.is_none()).count()
}

fn is_first_finished(state: &State<Block, ()>) -> bool {
    let first = state.blocks.front();
    first.is_some_and(|block| block.data.finished.is_some())
}

impl Shared {
    /// Starts a new block if there is room for it. Returns the number of unfinished blocks then, which
    /// is the number of workers needed.
    pub(super) fn add_block(&self, options: &Arc<XzOptions>, room: Room) -> Result<Option<usize>> {
        let mut state = self.lock();
        state.check()?;
        if !room.has_block(&state) {
            return Ok(None);
        }
        state.add_block(Block {
            options: Arc::clone(options),
            finished: None,
        })?;
        self.block_added.notify_one();
        Ok(Some(unfinished(&state)))
    }

    /// Takes the next block of the stream from the queue if it is finished.
    pub(super) fn take_finished(&self) -> Result<Option<FinishedBlock>> {
        let mut state = self.lock();
        state.check()?;
        if !is_first_finished(&state) {
            return Ok(None);
        }
        Ok(state.pop_block().and_then(|block| block.finished))
    }

    /// Waits until something that the caller wants is there. Returns the error of a worker at once.
    pub(super) fn wait_for_work(
        &self,
        wanted: Wanted,
        room: Room,
        deadline: Option<Instant>,
    ) -> Result<Waited> {
        let waited = self.wait(deadline, |state| {
            if (wanted.output && is_first_finished(state))
                || (wanted.new_block && room.has_block(state))
            {
                return Some(Waited::Ready);
            }
            let can_get_output = wanted.output && !state.blocks.is_empty();
            let can_start_block = wanted.new_block && room.allows_block(state);
            (!can_get_output && !can_start_block).then_some(Waited::Stuck)
        })?;
        Ok(waited.unwrap_or(Waited::TimedOut))
    }

    /// Waits for a block that no worker has taken. Returns `None` if the worker must exit.
    pub(super) fn take_options(&self) -> Option<(u64, Arc<XzOptions>)> {
        self.take_block(|block| Arc::clone(&block.options))
    }

    pub(super) fn finish_block(&self, number: u64, finished: FinishedBlock) {
        let mut state = self.lock();
        if let Some(block) = state.block(number) {
            block.data.finished = Some(finished);
            self.work_done.notify_one();
            #[cfg(test)]
            self.changed.notify_all();
        }
    }
}

/// Lets the tests look at the queue.
#[cfg(test)]
impl Shared {
    /// Waits until all blocks in the queue are finished.
    pub(super) fn wait_until_finished(&self) {
        self.wait_for(|state| unfinished(state) == 0);
    }

    /// Returns the memory for the data of all blocks in the queue.
    pub(super) fn data_capacity(&self) -> usize {
        let state = self.lock();
        let capacities = state.blocks.iter().map(|block| {
            let input: usize = block.input.iter().map(Vec::capacity).sum();
            let finished = block.data.finished.iter();
            input + finished.map(|block| block.data.capacity()).sum::<usize>()
        });
        capacities.sum()
    }
}
