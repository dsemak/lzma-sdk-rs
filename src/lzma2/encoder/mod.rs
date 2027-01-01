//! Streaming `LZMA2` encoder.

use std::fmt;

use crate::coder::{fmt_coder, max_queued_input, ChunkCoder, ChunkEncoder, FilterCoder};
use crate::error::{invalid_option, Error, Result};
use crate::{Filter, Lzma2Options, Lzma2Property, LzmaAction};

use super::chunk_coder::{encoder_memory, Lzma2ChunkCoder};

/// Returns the most memory that [`Encoder`] uses with `props`.
pub(super) fn memory_usage(props: lzma_sdk_c_sys::CLzma2EncProps) -> u64 {
    encoder_memory(props) + max_queued_input(Lzma2ChunkCoder::MAX_INPUT as u64)
}

/// Streaming `LZMA2` encoder.
///
/// It writes output while input arrives. Its memory use depends on the options, mostly on the
/// dictionary size, but not on the size of the input.
pub struct Encoder {
    inner: ChunkEncoder<Lzma2ChunkCoder>,
    /// The first options, to check that an update changes only `lc`, `lp` and `pb`.
    options: Lzma2Options,
    property: Lzma2Property,
}

impl Encoder {
    /// Creates an `LZMA2` encoder and allocates its memory.
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use for the encoder. Thread options do not change the output,
    ///   because the SDK is built in single-thread mode.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::Param`] if the SDK does not accept the options, for example if `lc` and `lp` together are
    /// more than 4, or [`Error::Mem`] if there is not enough memory.
    pub fn new(options: Lzma2Options) -> Result<Self> {
        Self::with_filters(options, &[])
    }

    /// Creates an `LZMA2` encoder that passes the input through `filters` first.
    ///
    /// # Arguments
    ///
    /// * `options` - The options as for [`Self::new`].
    /// * `filters` - Up to three filters in the order in which they are applied.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`] if there are more than three
    /// filters or a filter has an option that is not valid, or [`Error::UnsupportedFeature`] if the
    /// selected SDK version does not have a filter.
    pub fn with_filters(options: Lzma2Options, filters: &[Filter]) -> Result<Self> {
        let filters = FilterCoder::encoder(filters)?;
        let (mut enc, coder, property) = Lzma2ChunkCoder::create(options.to_raw_props()?, filters)?;
        enc.reserve_input(Lzma2ChunkCoder::MAX_INPUT as u64)?;
        Ok(Self {
            inner: ChunkEncoder::new(enc, coder),
            options,
            property,
        })
    }

    /// Processes the next chunk of input and writes encoded bytes into `output`.
    ///
    /// The encoder collects input until it has enough for the next chunk, so a call may write nothing.
    /// A call may also use only a part of the input, or none of it if `output` is full: repeat the
    /// call with the rest. The encoded bytes do not depend on how the input is split.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`. After that a call without input returns `Ok((0, 0))`.
    ///
    /// The flushing actions end like [`LzmaAction::Finish`](crate::LzmaAction::Finish), but the stream
    /// goes on: repeat the call with the same action and the input that is left until
    /// [`Self::is_flushed`] returns `true`. A flush with nothing to write is complete at once.
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`](crate::Error::Param) if input or a flush follows after
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) has taken all input, or if a flush is not
    /// complete and a call has another action or not the input that is left. Returns
    /// [`Error::OutputEof`](crate::Error::OutputEof) if a call with any action but
    /// [`LzmaAction::Run`](crate::LzmaAction::Run) can neither consume input nor write output,
    /// because `output` is empty and there is more to write. The flush or the end of the stream has
    /// started then: repeat the call with the same action and with room in `output`. Returns
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) for
    /// [`LzmaAction::FullFlush`](crate::LzmaAction::FullFlush) and
    /// [`LzmaAction::FullBarrier`](crate::LzmaAction::FullBarrier), and for
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush) with a branch filter. `Param` and
    /// `UnsupportedFeature` do not change the encoder.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error. If a
    /// call uses input or writes output before it finds the error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once the encoded stream has been fully drained.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Changes `lc`, `lp` and `pb` for the input that follows.
    ///
    /// This is possible before the first input and after a complete
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush), before more input is given. The
    /// property byte and the dictionary stay the same.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] at any other time, or if `lc` and `lp` together are more than 4,
    /// [`Error::InvalidOption`] if any other option is different, or [`Error::Mem`] if there is not
    /// enough memory. After an error the encoder goes on with the old options.
    pub fn update_options(&mut self, options: Lzma2Options) -> Result<()> {
        self.inner.check_update()?;
        if self.total_in() != 0 && !self.is_flushed() {
            return Err(Error::Param);
        }
        check_only_lc_lp_pb_differ(&self.options, &options)?;

        let (enc, coder) = self.inner.parts();
        coder.set_lc_lp_pb(enc, options.lzma())
    }

    /// Returns `true` once the last flushing action is complete and all of its output is written.
    ///
    /// It stays `true` until the next call that takes input or finishes the stream.
    pub fn is_flushed(&self) -> bool {
        self.inner.is_flushed()
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`].
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }

    /// Returns the property byte, which a decoder needs.
    pub fn property(&self) -> Lzma2Property {
        self.property
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Lzma2Encoder", totals, self.is_finished())
    }
}

/// Checks that `new` can replace `old` in the middle of an `LZMA2` stream.
pub(crate) fn check_only_lc_lp_pb_differ(old: &Lzma2Options, new: &Lzma2Options) -> Result<()> {
    if new.differs_only_in_lc_lp_pb(old) {
        return Ok(());
    }
    Err(invalid_option(
        "lzma2".into(),
        "only lc, lp and pb can change in the middle of LZMA2 data".into(),
    ))
}

#[cfg(test)]
mod tests;
