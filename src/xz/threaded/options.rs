//! Options of the threaded encoder and the estimate of its memory use.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::chain::FilterChain;
use crate::error::{invalid_option, Error, Result};
use crate::lzma2::{check_props, encoder_memory};
use crate::XzOptions;

use super::queue::{max_blocks, SEGMENT_SIZE};
use crate::xz::encoder::max_queued_input;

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
        Ok(memory_usage(
            thread_memory(&self.resolved_xz()?)?,
            self.threads.get(),
        ))
    }

    /// Returns the largest number of threads that fits in the memory limit.
    pub(super) fn allowed_threads(&self) -> Result<u32> {
        let threads = self.threads.get();
        let Some(limit) = self.memory_limit else {
            return Ok(threads);
        };
        let thread_memory = thread_memory(&self.resolved_xz()?)?;
        let allowed = limit.saturating_sub(BASE_MEMORY) / thread_memory;
        match u32::try_from(allowed).unwrap_or(u32::MAX).min(threads) {
            0 => Err(Error::Mem),
            threads => Ok(threads),
        }
    }

    /// Checks that `threads` threads can use `xz` within the memory limit.
    pub(super) fn check_memory(&self, xz: &XzOptions, threads: u32) -> Result<()> {
        match self.memory_limit {
            Some(limit) if memory_usage(thread_memory(xz)?, threads) > limit => Err(Error::Mem),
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
    FilterChain::encoder(&props.filters)?;
    check_props(props.lzma2)
}

fn memory_usage(thread_memory: u64, threads: u32) -> u64 {
    thread_memory
        .saturating_mul(threads.into())
        .saturating_add(BASE_MEMORY)
}

/// Returns the growth of a block whose LZMA2 blocks are smaller than a usual chunk. Each of them needs
/// a chunk of its own.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
fn small_blocks_growth(options: &XzOptions, block_size: u64) -> u64 {
    match options.lzma2().block_size() {
        Some(size) if (1..1 << 15).contains(&size) => block_size.div_ceil(size).saturating_mul(3),
        _ => 0,
    }
}

/// These versions do not split the stream into LZMA2 blocks.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
fn small_blocks_growth(_options: &XzOptions, _block_size: u64) -> u64 {
    0
}

/// Returns the memory for one thread: its encoder and its share of the blocks.
fn thread_memory(options: &XzOptions) -> Result<u64> {
    let props = options.to_encoder_props()?;

    // Data that does not compress grows by 3 bytes for a chunk. No chunk but the last ones is smaller
    // than 32 KiB, unless the LZMA2 blocks are. The input of a block is freed while its output grows,
    // so a block never needs memory for both. The first and the last segment of a block may be almost
    // empty.
    let growth = (props.block_size >> 12) + 1024 + small_blocks_growth(options, props.block_size);
    let segments = 3 * SEGMENT_SIZE as u64;
    let block = props
        .block_size
        .saturating_add(growth.saturating_add(segments));

    let encoder = encoder_memory(props.lzma2) + max_queued_input(props.block_size);
    Ok(block
        .saturating_mul(max_blocks(1) as u64)
        .saturating_add(encoder))
}
