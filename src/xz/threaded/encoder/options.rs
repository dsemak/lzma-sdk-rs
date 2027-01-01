//! Options of the threaded encoder and the estimate of its memory use.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::coder::FilterCoder;
use crate::error::{invalid_option, Error, Result};
use crate::lzma2::{check_props, encoder_memory};
use crate::xz::encoder::{max_encoded_block, max_queued_input};
use crate::xz::threaded::queue::max_blocks;
use crate::xz::threaded::segments::SEGMENT_SIZE;
use crate::XzOptions;

/// Smallest automatic block size.
const MIN_AUTO_BLOCK_SIZE: u64 = 1 << 20;

/// Largest block size, as in liblzma.
const MAX_BLOCK_SIZE: u64 = u64::MAX >> 14;

/// Memory that does not depend on the options or the number of threads.
const BASE_MEMORY: u64 = 1 << 16;

/// Options of a [`ThreadedEncoder`](super::ThreadedEncoder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedOptions {
    xz: XzOptions,
    threads: NonZeroU32,
    memory_limit: Option<u64>,
    timeout: Option<Duration>,
}

impl ThreadedOptions {
    /// Creates options for up to `threads` threads.
    ///
    /// `options` mean the same as for [`Encoder`](crate::Encoder), with two differences: without a
    /// block size it is 3 times the dictionary size, but at least 1 MiB, and every block header has the
    /// sizes of the block. The options for the threads of the SDK have no effect here either.
    pub fn new(options: XzOptions, threads: NonZeroU32) -> Self {
        Self {
            xz: options,
            threads,
            memory_limit: None,
            timeout: None,
        }
    }

    /// Lowers the number of threads until [`Self::memory_usage`] is not more than `limit` bytes.
    pub fn with_memory_limit(mut self, limit: u64) -> Self {
        self.memory_limit = Some(limit);
        self
    }

    /// Sets how long a call of [`ThreadedEncoder::process`](super::ThreadedEncoder::process) may wait
    /// for the threads. Without a timeout it waits until it can use input or write output.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Returns the number of input bytes in a block.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if the block size is too large. This includes `u64::MAX`, which
    /// means one block for the whole stream.
    pub fn block_size(&self) -> Result<u64> {
        let dict_size = u64::from(self.xz.lzma2().lzma().dict_size());
        let auto_size = (3 * dict_size).max(MIN_AUTO_BLOCK_SIZE);
        let block_size = self.xz.block_size().unwrap_or(auto_size);
        if block_size > MAX_BLOCK_SIZE {
            return Err(invalid_option(
                "block_size".into(),
                format!("expected at most {MAX_BLOCK_SIZE} with several threads"),
            ));
        }
        Ok(block_size)
    }

    /// Returns the most memory in bytes that an encoder requests with these options and all threads.
    ///
    /// The number covers the input and the output of the blocks and the SDK encoders. An encoder needs
    /// less for small input, or if the caller takes the output soon. The index, which has a few bytes
    /// for every block, the stacks of the threads and the overhead of the system allocator are not
    /// included, so the process can use somewhat more. The memory limit does not change the result.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::block_size`], or [`Error::UnsupportedFeature`] if the selected SDK
    /// version does not have an option.
    pub fn memory_usage(&self) -> Result<u64> {
        Ok(ThreadMemory::new(&self.resolved_xz()?)?.total(self.threads.get()))
    }

    /// Returns the largest number of threads that fits in the memory limit.
    pub(super) fn allowed_threads(&self, memory: ThreadMemory) -> Result<u32> {
        let threads = self.threads.get();
        let Some(limit) = self.memory_limit else {
            return Ok(threads);
        };
        self.check_memory(memory, 1)?;
        let thread_memory = memory.blocks.saturating_add(memory.encoder);
        let allowed = limit.saturating_sub(BASE_MEMORY) / thread_memory;
        Ok(u32::try_from(allowed).unwrap_or(u32::MAX).min(threads))
    }

    /// Checks that `threads` threads with `memory` each fit in the memory limit.
    pub(super) fn check_memory(&self, memory: ThreadMemory, threads: u32) -> Result<()> {
        let required = memory.total(threads);
        match self.memory_limit {
            Some(limit) if required > limit => Err(Error::MemoryLimit { required, limit }),
            _ => Ok(()),
        }
    }

    /// Returns the options of the stream with the block size filled in.
    pub(super) fn resolved_xz(&self) -> Result<XzOptions> {
        Ok(self.xz.clone().with_block_size(self.block_size()?))
    }

    pub(super) fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
}

/// Checks everything about `options` that a worker would find out only later.
pub(super) fn check_options(options: &XzOptions) -> Result<()> {
    let props = options.to_encoder_props()?;
    FilterCoder::encoder(&props.filters)?;
    check_props(props.lzma2)
}

/// Most memory that one thread needs.
#[derive(Clone, Copy, Default)]
pub(super) struct ThreadMemory {
    /// The share of the blocks.
    blocks: u64,
    encoder: u64,
}

impl ThreadMemory {
    pub(super) fn new(options: &XzOptions) -> Result<Self> {
        let props = options.to_encoder_props()?;

        // The input of a block is freed while its output grows, so a block never needs memory for both.
        // The first and the last segment of a block may be almost empty.
        let block =
            max_encoded_block(options, props.block_size).saturating_add(3 * SEGMENT_SIZE as u64);
        Ok(Self {
            blocks: block.saturating_mul(max_blocks(1) as u64),
            encoder: encoder_memory(props.lzma2) + max_queued_input(props.block_size),
        })
    }

    /// Returns what is enough if the encoder and the blocks can come from different options.
    pub(super) fn max(self, other: Self) -> Self {
        Self {
            blocks: self.blocks.max(other.blocks),
            encoder: self.encoder.max(other.encoder),
        }
    }

    /// Leaves out the blocks.
    pub(super) fn without_blocks(self) -> Self {
        Self { blocks: 0, ..self }
    }

    /// Returns the memory for `threads` threads and everything around them.
    fn total(self, threads: u32) -> u64 {
        self.blocks
            .saturating_add(self.encoder)
            .saturating_mul(threads.into())
            .saturating_add(BASE_MEMORY)
    }
}
