//! Options of the threaded decoder.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::DecoderOptions;

/// Options of a [`ThreadedDecoder`](super::ThreadedDecoder).
///
/// There are two memory limits:
///
/// - [`DecoderOptions::with_memory_limit`] is the hard one. The decoder never requests more, and a block
///   that needs more is [`Error::MemoryLimit`](crate::Error::MemoryLimit).
/// - [`Self::with_threading_memory_limit`] is the soft one. It never makes decoding fail. The decoder
///   only uses fewer threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedDecoderOptions {
    pub(super) decoder: DecoderOptions,
    pub(super) threads: NonZeroU32,
    pub(super) threading_memory_limit: u64,
    pub(super) timeout: Option<Duration>,
}

impl ThreadedDecoderOptions {
    /// Creates options for up to `threads` threads. `options` mean the same as for
    /// [`Decoder`](crate::Decoder). The decoder never uses more than 256 threads.
    ///
    /// By default there is no limit for the memory of the threads. Set one with
    /// [`Self::with_threading_memory_limit`]: the memory use depends on the block sizes, which the file
    /// decides, and all threads together can need several gigabytes.
    pub fn new(options: DecoderOptions, threads: NonZeroU32) -> Self {
        Self {
            decoder: options,
            threads,
            threading_memory_limit: u64::MAX,
            timeout: None,
        }
    }

    /// Sets how many bytes the decoder may request to decode blocks in threads. `u64::MAX` means no
    /// limit.
    ///
    /// The limit is for everything together: the input and the output of the blocks, and the
    /// dictionaries and filters of all threads. The stacks of the threads, what the system needs for a
    /// thread and the overhead of the system allocator are not included. If the next block does not
    /// fit, the decoder waits until other blocks are finished. A block that can never fit is decoded
    /// without threads. It then needs the same memory as in [`Decoder`](crate::Decoder), which may be
    /// more than this limit, but not more than that of [`DecoderOptions::with_memory_limit`].
    ///
    /// A limit above the one of [`DecoderOptions::with_memory_limit`] has the same effect as that one.
    pub fn with_threading_memory_limit(mut self, limit: u64) -> Self {
        self.threading_memory_limit = limit;
        self
    }

    /// Sets how long a call of [`ThreadedDecoder::process`](super::ThreadedDecoder::process) may wait
    /// for the threads. Without a timeout it waits as long as that can help. Blocks that are decoded
    /// without threads do not look at the timeout. A call that finds an error also waits until the
    /// threads have stopped, however long the timeout is.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Returns the limit for blocks in threads.
    pub(super) fn soft_limit(&self) -> u64 {
        self.threading_memory_limit.min(self.decoder.memory_limit)
    }
}
