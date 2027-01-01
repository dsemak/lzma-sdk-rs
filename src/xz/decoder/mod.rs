//! Incremental `XZ` decoder.

#[cfg(test)]
mod tests;

use std::fmt;

use crate::coder::{check_memory_limit, fmt_coder, Progress, Step};
use crate::error::Result;
use crate::{CheckNotice, DecoderOptions, LzmaAction};

use super::reader::{Container, Event};

/// Stateful `XZ` decoder for incremental processing.
///
/// It behaves in the same way with every SDK version, which only decodes the `LZMA2` data and the
/// filters.
pub struct Decoder {
    options: DecoderOptions,
    progress: Progress,
    container: Container,
}

impl Decoder {
    /// Creates a new `XZ` decoder with the default options. It accepts several streams.
    ///
    /// # Returns
    ///
    /// A new [`Decoder`] instance.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::with_options`].
    pub fn new() -> Result<Self> {
        Self::with_options(DecoderOptions::default())
    }

    /// Creates a new `XZ` decoder.
    ///
    /// The memory for a block is allocated when its header is read.
    ///
    /// # Arguments
    ///
    /// * `options` - The memory limit and what to do with several streams and with integrity checks.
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

    /// Resets the decoder so it can process a new `XZ` stream, also after an error.
    ///
    /// The options and the last memory limit stay. The memory of the last block is kept for the next
    /// one.
    pub fn reset(&mut self) {
        self.container.reset();
        self.progress.reset(None);
    }

    /// Decodes a chunk of raw `XZ`-encoded input into the provided output buffer.
    ///
    /// Advances the decoder state by processing up to `input.len()` bytes, writing
    /// up to `output.len()` bytes, according to the specified [`LzmaAction`].
    ///
    /// # Arguments
    ///
    /// * `input` - Encoded XZ input bytes to be consumed.
    /// * `output` - Mutable output buffer for decoded bytes.
    /// * `action` - Whether to continue decoding ([`LzmaAction::Run`](crate::LzmaAction::Run)) or
    ///   finish ([`LzmaAction::Finish`](crate::LzmaAction::Finish)).
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`.
    ///
    /// If the options ask for it, the call stops after a stream header, and [`Self::check_notice`]
    /// tells why. The next call goes on.
    ///
    /// # Errors
    ///
    /// Errors in the input are:
    ///
    /// - [`Error::NoArchive`](crate::Error::NoArchive) if the first stream does not start like an
    ///   `.xz` file
    /// - [`Error::Data`](crate::Error::Data) if the input is damaged. This includes other data after
    ///   the first stream, and stream padding that is not a multiple of four bytes
    /// - [`Error::Crc`](crate::Error::Crc) if the integrity check of a block is wrong
    /// - [`Error::Unsupported`](crate::Error::Unsupported) if the file uses an option or a filter that
    ///   is not known, or a filter that the selected SDK version does not have
    /// - [`Error::Mem`](crate::Error::Mem) if an allocation for a block has failed
    ///
    /// After one of them every call returns the same error until [`Self::reset`] is called.
    ///
    /// The errors that follow do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`](crate::Error::MemoryLimit) if the next block needs more memory than
    ///   the limit. Go on after [`Self::set_memory_limit`]
    /// - [`Error::InputEof`](crate::Error::InputEof) with
    ///   [`LzmaAction::Finish`](crate::LzmaAction::Finish) if the input is truncated
    /// - [`Error::OutputEof`](crate::Error::OutputEof) with
    ///   [`LzmaAction::Finish`](crate::LzmaAction::Finish) if `output` is empty and there is more to
    ///   write
    /// - [`Error::Param`](crate::Error::Param) for an action that only encoders have
    ///
    /// If a call uses input or writes output before it finds an error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged `LZMA2` data depends on the buffer
    /// sizes. Before SDK 23.01 the input count may leave out the input used just before such data. With
    /// newer versions it can differ by up to 4 bytes if the first byte of the `LZMA` data in a chunk is
    /// wrong. If a block has filters and its data goes on after the uncompressed size from the header, the
    /// input count can also include input after that place, up to what gives 16 KiB of data.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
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

    /// Returns `true` once the decoder has finished.
    ///
    /// If it accepts several streams, this needs [`LzmaAction::Finish`](crate::LzmaAction::Finish) and
    /// the end of the input after a stream or its padding. Otherwise the decoder is finished after the
    /// first stream. A finished decoder does not consume more input.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns why the last call of [`Self::process`] has stopped after a stream header, or `None` if it
    /// has not. All output of the streams before it is written then.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        let notice = self.container.notice();
        notice.filter(|_| !self.progress.has_held_byte())
    }

    /// Returns the check ID of the current stream, or `None` before the end of the first stream header.
    ///
    /// After the end of a stream this is its check ID until the next header is read. See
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
    /// Returns [`Error::MemoryLimit`](crate::Error::MemoryLimit) if `limit` is less than
    /// [`Self::memory_usage`]. The old limit stays then.
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        check_memory_limit(self.memory_usage(), limit)?;
        self.options.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses for the current block or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`](crate::Error::MemoryLimit) this is the memory that the next block
    /// needs. The same is true after a failed allocation for a block, until [`Self::reset`] is called.
    /// The number is the most that the decoder requests. It does not include the overhead of the
    /// system allocator.
    pub fn memory_usage(&self) -> u64 {
        self.container.memory_usage()
    }

    /// Returns the total number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the total number of decoded bytes produced so far.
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
