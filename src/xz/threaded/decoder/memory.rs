//! Estimates of the memory that the blocks and the workers need.

use std::mem;

use crate::check::check_size;
use crate::xz::block::DataDecoder;
use crate::xz::format::padding_size;
use crate::xz::header::BlockHeader;
use crate::xz::threaded::segments::SEGMENT_SIZE;

/// Memory for a block in the queue and what its worker needs for it.
const BLOCK_OVERHEAD: u64 = 1 << 12;

/// Most memory for a started worker without its stack, and for its place in the list of idle decoders.
const WORKER_MEMORY: u64 = 1 << 12;

/// Most memory for one segment in a list of segments, also while the list grows.
const SEGMENT_OVERHEAD: u64 = 3 * mem::size_of::<Vec<u8>>() as u64;

/// Most memory that a block needs in a thread.
#[derive(Clone, Copy)]
pub(super) struct BlockMemory {
    pub(super) decoder: u64,
    input: u64,
    /// The part that stays until the caller has all output.
    pub(super) output: u64,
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

pub(super) fn workers_memory(workers: usize) -> u64 {
    (workers as u64).saturating_mul(WORKER_MEMORY)
}
