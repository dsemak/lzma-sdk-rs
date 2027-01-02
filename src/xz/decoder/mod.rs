//! Streaming `.xz` decoder.

#[cfg(test)]
mod tests;

use std::fmt;

use crate::coder::{check_memory_limit, fmt_coder, Progress, Step};
use crate::error::Result;
use crate::{CheckNotice, DecoderOptions, LzmaAction};

use super::reader::{Container, Event};

/// Streaming `XZ` decoder.
///
/// It behaves in the same way with every SDK version, which only decodes the `LZMA2` data and the
/// filters. Only the filters that it has and the counts before damaged data differ, see
/// [`Self::process`].
pub struct Decoder {
    options: DecoderOptions,
    progress: Progress,
    container: Container,
}

impl Decoder {
    /// Creates a decoder with the default options. It accepts several streams.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::with_options`].
    pub fn new() -> Result<Self> {
        Self::with_options(DecoderOptions::default())
    }

    /// Creates a decoder. The memory for a block is allocated when its header is read.
    ///
    /// # Errors
    ///
    /// At present this does not fail. If an allocation for a block fails, [`Self::process`] returns
    /// [`Error::Mem`](crate::Error::Mem).
    pub fn with_options(options: DecoderOptions) -> Result<Self> {
        Ok(Self {
            options,
            progress: Progress::default(),
            container: Container::new(),
        })
    }

    /// Prepares the decoder for a new file, also after an error.
    ///
    /// The options and the last memory limit stay. The memory of the last block is kept for the next
    /// one.
    pub fn reset(&mut self) {
        self.container.reset();
        self.progress.reset(None);
    }

    /// Decodes a part of an `.xz` file, see the [streaming rules](crate#streaming).
    ///
    /// If the options ask for it, the call stops after a stream header, and [`Self::check_notice`]
    /// tells why. The next call goes on.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
    ///
    /// The counts before damaged `LZMA2` data depend on the SDK version. With 9.20 the number of
    /// decoded bytes depends on the buffer sizes. Before 23.01 the input count may leave out the input
    /// used just before such data. With newer versions it can differ by up to 4 bytes if the first byte
    /// of the `LZMA` data in a chunk is wrong. If a block has filters and its data goes on after the
    /// uncompressed size from the header, the input count can also include input after that place, up
    /// to what gives 16 KiB of data.
    ///
    /// # Errors
    ///
    /// After one of these errors every call returns the same error until [`Self::reset`] is called:
    ///
    /// - [`Error::NoArchive`](crate::Error::NoArchive) if the first stream does not start like an `.xz`
    ///   file
    /// - [`Error::Data`](crate::Error::Data) if the input is damaged. This includes other data after
    ///   the first stream, and stream padding that is not a multiple of four bytes
    /// - [`Error::Crc`](crate::Error::Crc) if the integrity check of a block is wrong
    /// - [`Error::Unsupported`](crate::Error::Unsupported) if the file uses an option or a filter that
    ///   is not known, or a filter that the selected SDK version does not have
    /// - [`Error::Mem`](crate::Error::Mem) if an allocation for a block has failed
    ///
    /// These errors do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`](crate::Error::MemoryLimit) if the next block needs more memory than the
    ///   limit. Go on after [`Self::set_memory_limit`]
    /// - [`Error::InputEof`](crate::Error::InputEof) with [`LzmaAction::Finish`] if the input is
    ///   truncated
    /// - [`Error::OutputEof`](crate::Error::OutputEof) with [`LzmaAction::Finish`] if `output` is empty
    ///   and there is more to write
    /// - [`Error::Param`](crate::Error::Param) for an action that only encoders have
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let container = &mut self.container;
        let options = &self.options;
        // The caller has not seen a notice that came with a held byte.
        if !self.progress.has_held_byte() {
            container.clear_notice();
        }
        self.progress
            .process(input, output, action, |input, output| {
                decode(container, options, input, output, action.is_finish())
            })
    }

    /// Returns `true` once the decoder has finished. It does not consume more input then.
    ///
    /// If it accepts several streams, this needs [`LzmaAction::Finish`] and the end of the input after
    /// a stream or its padding. Otherwise it is after the first stream.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns why the last call of [`Self::process`] has stopped after a stream header, or `None` if
    /// it has not. All output of the streams before it is written then.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        let notice = self.container.notice();
        notice.filter(|_| !self.progress.has_held_byte())
    }

    /// Returns the check ID of the last stream header, or `None` before the end of the first one. See
    /// [`Check::from_id`](super::Check::from_id).
    pub fn check_id(&self) -> Option<u8> {
        self.container.check_id()
    }

    /// Returns the memory limit in bytes. `u64::MAX` means no limit.
    pub fn memory_limit(&self) -> u64 {
        self.options.memory_limit
    }

    /// Changes the memory limit, at any time. `u64::MAX` means no limit.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`](crate::Error::MemoryLimit) and keeps the old limit if `limit` is
    /// less than [`Self::memory_usage`].
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        check_memory_limit(self.memory_usage(), limit)?;
        self.options.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses for the current block or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`](crate::Error::MemoryLimit), and after a failed allocation until
    /// [`Self::reset`] is called, this is the memory that the next block needs. The number is the most
    /// that the decoder requests, without the overhead of the system allocator.
    pub fn memory_usage(&self) -> u64 {
        self.container.memory_usage()
    }

    /// Returns the number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the number of decoded bytes written so far.
    pub fn total_out(&self) -> u64 {
        self.progress.total_out()
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Decoder", totals, self.is_finished())
    }
}

/// Decodes until the input or the output ends or the caller must know something.
fn decode(
    container: &mut Container,
    options: &DecoderOptions,
    input: &[u8],
    output: &mut [u8],
    is_last_input: bool,
) -> Step {
    let mut rest = input;
    let mut written = 0;
    let state = loop {
        match container.next(options, &mut rest, output, &mut written, is_last_input) {
            Event::Block => {
                if let Err(state) = container.start_block(options) {
                    break state;
                }
            }
            // All blocks before it are decoded.
            Event::Index => {}
            Event::Stopped(state) => break state,
        }
    };
    Step {
        consumed: input.len() - rest.len(),
        written,
        state,
    }
}
