//! The queue of the decoder and the memory of its blocks.

use std::collections::VecDeque;
use std::mem;
use std::time::Instant;

use crate::check::check_size;
use crate::decode::BASE_MEMORY;
use crate::error::{Error, Result};
use crate::xz::block::DataDecoder;
use crate::xz::container::padding_size;
use crate::xz::index::Record;
use crate::xz::parse::BlockHeader;
use crate::xz::threaded::queue::{self, max_blocks};
use crate::xz::threaded::segments::{Segments, SEGMENT_SIZE};

use super::worker::OutputBuffer;

/// Memory for a block in the queue and what its worker needs for it.
const BLOCK_OVERHEAD: u64 = 1 << 12;

/// Most memory for a started worker without its stack, and for its place in the list of idle decoders.
pub(super) const WORKER_MEMORY: u64 = 1 << 12;

/// Most memory for one segment in a list of segments, also while the list grows.
const SEGMENT_OVERHEAD: u64 = 3 * mem::size_of::<Vec<u8>>() as u64;

/// Most memory that a block needs in a thread.
#[derive(Clone, Copy)]
pub(super) struct BlockMemory {
    decoder: u64,
    input: u64,
    /// The part that stays until the caller has all output.
    output: u64,
}

impl BlockMemory {
    /// Returns `None` if the header does not have both sizes.
    pub(super) fn new(header: &BlockHeader) -> Option<Self> {
        let output_size = header.uncompressed_size()?;
        // The worker may take a segment that is almost empty.
        let input = buffer_memory(input_size(header)?, 1);
        // Four segments may be almost empty: the last ones that the caller and the worker have, and the
        // first and the last one in the queue.
        let output = buffer_memory(output_size, 4);
        Some(Self {
            decoder: DataDecoder::required_memory(header),
            input,
            output: output.saturating_add(BLOCK_OVERHEAD),
        })
    }

    pub(super) fn total(&self) -> u64 {
        self.decoder
            .saturating_add(self.input)
            .saturating_add(self.output)
    }
}

/// Returns the size of the block after its header if the header has the size of the data.
pub(super) fn input_size(header: &BlockHeader) -> Option<u64> {
    let size = header.compressed_size()?;
    let end_size = padding_size(size) + check_size(header.check_id);
    Some(size.saturating_add(end_size as u64))
}

/// Returns the memory for `size` bytes in segments of which `spare` may be almost empty.
fn buffer_memory(size: u64, spare: u64) -> u64 {
    let segment_size = SEGMENT_SIZE as u64;
    let list = (size / segment_size + 1 + spare) * SEGMENT_OVERHEAD;
    size.saturating_add(spare * size.min(segment_size) + list)
}

/// What a worker needs to decode a block.
pub(super) struct Job {
    pub(super) header: BlockHeader,
    pub(super) ignore_check: bool,
    pub(super) data: DataDecoder,
}

pub(super) struct Block {
    /// It is there until a worker takes it.
    job: Option<Job>,
    memory: BlockMemory,
    /// Output that the caller has not taken yet.
    output: Segments,
    /// Number of output bytes that the worker has not given yet, if the size in the header is right.
    output_left: u64,
    /// The result of the block. An error comes after the output, and no block follows after it.
    end: Option<Result<Record>>,
}

impl Block {
    fn used_memory(&self) -> u64 {
        match self.end {
            None => self.memory.total(),
            Some(_) => self.memory.output,
        }
    }

    pub(super) fn has_failed(&self) -> bool {
        matches!(self.end, Some(Err(_)))
    }

    /// Takes the output of the worker, unless the block has already failed.
    pub(super) fn add_output(&mut self, output: &mut OutputBuffer) -> Result<()> {
        if self.end.is_some() {
            return Ok(());
        }
        self.output_left = self
            .output_left
            .saturating_sub(output.move_to(&mut self.output)?);
        Ok(())
    }
}

/// Decoders without a block, which keep their memory for the next one.
#[derive(Default)]
pub(super) struct IdleDecoders(Vec<DataDecoder>);

impl IdleDecoders {
    fn memory_usage(&self) -> u64 {
        self.0.iter().map(DataDecoder::memory_usage).sum()
    }

    fn push(&mut self, decoder: DataDecoder) {
        if self.0.try_reserve(1).is_ok() {
            self.0.push(decoder);
        }
    }

    /// Returns a decoder that has at most `memory` bytes.
    fn take(&mut self, memory: u64) -> DataDecoder {
        let position = |is_right: &dyn Fn(u64) -> bool| {
            let mut decoders = self.0.iter();
            decoders.position(|decoder| is_right(decoder.memory_usage()))
        };
        // The same size often means the same dictionary, which the SDK uses again.
        let index =
            position(&|usage| usage == memory).or_else(|| position(&|usage| usage < memory));
        index.map_or_else(DataDecoder::new, |index| self.0.swap_remove(index))
    }

    /// Frees the largest decoders until there are at most `count` with at most `limit` bytes.
    fn shrink_to(&mut self, count: usize, limit: u64) {
        while self.0.len() > count || self.memory_usage() > limit {
            let sizes = self.0.iter().map(DataDecoder::memory_usage).enumerate();
            let Some((largest, _)) = sizes.max_by_key(|(_, size)| *size) else {
                return;
            };
            self.0.swap_remove(largest);
        }
    }
}

pub(super) type State = queue::State<Block, IdleDecoders>;
pub(super) type Shared = queue::Shared<Block, IdleDecoders>;

/// How many blocks may be in the queue, and how much memory they may use.
#[derive(Clone, Copy)]
pub(super) struct Room {
    pub(super) threads: usize,
    /// Number of workers that have started.
    pub(super) workers: usize,
    /// The memory limit for the threads and everything else in the decoder.
    pub(super) memory: u64,
}

impl Room {
    /// Whether the block fits if there are no others and only the worker that it needs.
    pub(super) fn can_fit(self, block: &BlockMemory) -> bool {
        self.threads != 0 && self.has_memory(1, 0, block)
    }

    /// Whether the block fits with all workers if there are no others.
    pub(super) fn can_fit_with_workers(self, block: &BlockMemory) -> bool {
        self.has_memory(self.workers.max(1), 0, block)
    }

    /// Returns the memory for blocks and idle decoders if there are this many workers.
    fn block_memory(self, workers: usize) -> u64 {
        let others = BASE_MEMORY.saturating_add(workers_memory(workers));
        self.memory.saturating_sub(others)
    }

    fn has_memory(self, workers: usize, used: u64, block: &BlockMemory) -> bool {
        used.saturating_add(block.total()) <= self.block_memory(workers)
    }

    /// Whether the block can start now. Idle decoders do not count, because they can be freed.
    fn has_block(self, state: &State, block: &BlockMemory) -> bool {
        let needed_workers = unfinished(state) + 1;
        needed_workers <= self.threads
            && state.blocks.len() < max_blocks(self.threads)
            && self.has_memory(self.workers.max(needed_workers), used_memory(state), block)
    }

    /// Whether the block can start when all blocks in the queue are finished, but the caller has not
    /// taken more output.
    fn will_have_block(self, state: &State, block: &BlockMemory) -> bool {
        let output = state.blocks.iter().map(|block| block.data.memory.output);
        state.blocks.len() < max_blocks(self.threads)
            && self.has_memory(
                self.workers.max(1),
                output.fold(0, u64::saturating_add),
                block,
            )
    }
}

pub(super) fn workers_memory(workers: usize) -> u64 {
    (workers as u64).saturating_mul(WORKER_MEMORY)
}

fn unfinished(state: &State) -> usize {
    let blocks = state.blocks.iter();
    blocks.filter(|block| block.data.end.is_none()).count()
}

/// Returns whether a block has failed. Then it is the last one.
fn has_failed(state: &State) -> bool {
    let last = state.blocks.back();
    last.is_some_and(|block| block.data.has_failed())
}

fn used_memory(state: &State) -> u64 {
    let blocks = state.blocks.iter();
    blocks
        .map(|block| block.data.used_memory())
        .fold(0, u64::saturating_add)
}

/// What the caller waits for, besides output.
#[derive(Clone, Copy)]
pub(super) enum Wanted {
    /// Only output.
    Nothing,
    /// Room for this block.
    Room(BlockMemory),
    /// The end of all blocks.
    EmptyQueue,
}

pub(super) enum Waited {
    Ready,
    TimedOut,
    /// The workers cannot do what the caller waits for before it takes output or gives input.
    Stuck,
}

/// What the caller gets from the first block.
pub(super) enum Taken {
    Output(Segments),
    /// The block has ended and is not in the queue any more.
    End(Record),
    /// The block has nothing yet, or there is no block.
    Nothing,
}

/// The methods for the caller.
impl Shared {
    /// Returns the number of workers needed with one more block, or `None` if there is no room for the
    /// block now.
    pub(super) fn needed_workers(&self, room: Room, block: &BlockMemory) -> Result<Option<usize>> {
        let state = self.lock();
        state.check()?;
        let has_room = room.has_block(&state, block);
        Ok(has_room.then(|| unfinished(&state) + 1))
    }

    /// Adds a block for which there is room and a worker. Nothing is added after a block that has failed.
    pub(super) fn add_block(
        &self,
        header: BlockHeader,
        ignore_check: bool,
        memory: BlockMemory,
        room: Room,
    ) -> Result<()> {
        let output_left = header.uncompressed_size().unwrap_or(0);
        let mut state = self.lock();
        state.check()?;
        // It can fail at any time after the caller has looked.
        if has_failed(&state) {
            return Ok(());
        }
        let data = state.extra.take(memory.decoder);
        let used = used_memory(&state).saturating_add(memory.total());
        let limit = room.block_memory(room.workers).saturating_sub(used);
        // Without this a worker could leave decoders behind that are too large for its next blocks.
        let count = room.workers.saturating_sub(unfinished(&state) + 1);
        state.extra.shrink_to(count, limit);
        // `BLOCK_OVERHEAD` is enough for four places in the queue.
        let len = state.blocks.len() + 1;
        if state.blocks.capacity() > 4 * len {
            state.blocks.shrink_to(2 * len);
        }
        state.add_block(Block {
            job: Some(Job {
                header,
                ignore_check,
                data,
            }),
            memory,
            output: Segments::new(),
            output_left,
            end: None,
        })?;
        self.block_added.notify_one();
        Ok(())
    }

    /// Copies input of the last block to its last segment. `left` is the size of the input that the
    /// block does not have yet. Returns the number of bytes copied, or `None` if a block has failed.
    pub(super) fn fill_input(&self, input: &[u8], left: u64) -> Result<Option<usize>> {
        let mut state = self.lock();
        state.check()?;
        let Some(block) = state.blocks.back_mut() else {
            return Ok(None);
        };
        if block.data.end.is_some() {
            return Ok(None);
        }
        let Some(segment) = block.input.back_mut() else {
            return Ok(Some(0));
        };
        let len = input.len().min(segment.capacity() - segment.len());
        if len != 0 {
            segment.extend_from_slice(&input[..len]);
            block.is_input_ended = len as u64 == left;
        }
        Ok(Some(len))
    }

    /// Ends the last block with an error of the caller.
    pub(super) fn fail_last_block(&self, error: Error) {
        let mut state = self.lock();
        if let Some(block) = state.blocks.back_mut() {
            block.data.end.get_or_insert(Err(error));
            // A worker that comes now must not allocate a decoder, which does not count any more.
            block.data.job = None;
            // The worker must not wait for the rest.
            block.is_input_ended = true;
        }
        self.input_added.notify_all();
    }

    /// Returns whether a block has failed. Then it is the last one.
    pub(super) fn has_failed_block(&self) -> Result<bool> {
        let state = self.lock();
        state.check()?;
        Ok(has_failed(&state))
    }

    /// Takes output from the first block, or takes the block from the queue if there is no more. The
    /// caller must have freed the output that it got before. Returns the error of the block after its
    /// output.
    pub(super) fn take_output(&self) -> Result<Taken> {
        let mut state = self.lock();
        state.check()?;
        let Some(block) = state.blocks.front_mut() else {
            return Ok(Taken::Nothing);
        };
        if !block.data.output.is_empty() {
            let output = mem::replace(&mut block.data.output, Segments::new());
            return Ok(Taken::Output(output));
        }
        let Some(end) = &block.data.end else {
            return Ok(Taken::Nothing);
        };
        let record = end.clone()?;
        state.pop_block();
        Ok(Taken::End(record))
    }

    /// Waits until something that the caller wants is there.
    ///
    /// `is_drained` means that the caller has written all output that it has taken, and
    /// `has_output_room` that it can write more.
    pub(super) fn wait_for_work(
        &self,
        wanted: Wanted,
        room: Room,
        is_drained: bool,
        has_output_room: bool,
        deadline: Option<Instant>,
    ) -> Result<Waited> {
        let waited = self.wait(deadline, |state| {
            let mut can_wait = false;
            if let Some(first) = state.blocks.front().filter(|_| is_drained) {
                let has_output = !first.data.output.is_empty();
                let has_ended = first.data.end.is_some();
                if (has_output && has_output_room) || (!has_output && has_ended) {
                    return Some(Waited::Ready);
                }
                // Without room for output only the end of the block helps.
                let can_use_more = has_output_room || first.data.output_left == 0;
                can_wait = !has_output && !first.is_starved && can_use_more;
            }
            if let Wanted::Room(block) = &wanted {
                if room.has_block(state, block) {
                    return Some(Waited::Ready);
                }
                can_wait |= room.will_have_block(state, block);
            }
            (!can_wait).then_some(Waited::Stuck)
        })?;
        Ok(waited.unwrap_or(Waited::TimedOut))
    }

    /// Returns the memory of the blocks and of the idle decoders.
    pub(super) fn memory_usage(&self) -> u64 {
        let state = self.lock();
        used_memory(&state).saturating_add(state.extra.memory_usage())
    }

    /// Frees the largest idle decoders until they have at most `limit` bytes, and the empty queue.
    pub(super) fn free_memory(&self, limit: u64) {
        let mut state = self.lock();
        state.extra.shrink_to(usize::MAX, limit);
        state.blocks.shrink_to_fit();
    }
}

/// The methods for the workers.
impl Shared {
    /// Waits for a block that no worker has taken. Returns `None` if the worker must exit.
    pub(super) fn take_job(&self) -> Option<(u64, Option<Job>)> {
        self.take_block(|block| block.job.take())
    }

    /// Gives output to the caller. Returns `false` if the block is not wanted any more.
    pub(super) fn add_output(&self, number: u64, output: &mut OutputBuffer) -> Result<bool> {
        let mut state = self.lock();
        let is_first = state.position(number) == Some(0);
        let Some(block) = state.block(number).filter(|block| block.data.end.is_none()) else {
            return Ok(false);
        };
        block.data.add_output(output)?;
        if is_first {
            self.work_done.notify_one();
        }
        Ok(true)
    }

    /// Ends a block with the output that is left. After an error the blocks behind it are not wanted
    /// any more.
    pub(super) fn end_block(
        &self,
        number: u64,
        mut output: OutputBuffer,
        result: Result<(Record, DataDecoder)>,
    ) {
        let mut state = self.lock();
        let Some(block) = state.block(number).filter(|block| block.data.end.is_none()) else {
            return;
        };
        let moved = block.data.add_output(&mut output);
        drop(output);
        block.input = VecDeque::new();
        match moved.and(result) {
            Ok((record, decoder)) => {
                block.data.end = Some(Ok(record));
                state.extra.push(decoder);
            }
            Err(error) => {
                block.data.end = Some(Err(error));
                let count = state.position(number).map_or(0, |position| position + 1);
                state.blocks.truncate(count);
                self.input_added.notify_all();
            }
        }
        self.work_done.notify_one();
        #[cfg(test)]
        self.changed.notify_all();
    }
}

/// Lets the tests look at the queue.
#[cfg(test)]
impl Shared {
    /// Waits until all blocks in the queue except `count` have ended.
    pub(super) fn wait_until_unfinished(&self, count: usize) {
        self.wait_for(|state| unfinished(state) == count);
    }

    /// Waits until all blocks in the queue have ended or need input.
    pub(super) fn wait_until_idle(&self) {
        self.wait_for(|state| {
            let mut blocks = state.blocks.iter();
            blocks.all(|block| block.data.end.is_some() || block.is_starved)
        });
    }

    /// Waits until workers have taken all blocks in the queue.
    pub(super) fn wait_until_taken(&self) {
        self.wait_for(|state| {
            let mut blocks = state.blocks.iter();
            blocks.all(|block| block.data.job.is_none())
        });
    }

    /// Returns the memory for the data of all blocks in the queue.
    pub(super) fn data_capacity(&self) -> usize {
        let state = self.lock();
        let capacities = state.blocks.iter().map(|block| {
            let input: usize = block.input.iter().map(Vec::capacity).sum();
            input + block.data.output.capacity()
        });
        capacities.sum()
    }
}
