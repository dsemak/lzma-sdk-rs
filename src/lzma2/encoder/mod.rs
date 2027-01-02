//! Streaming `LZMA2` encoder.

use std::fmt;

use crate::coder::{fmt_coder, max_queued_input, ChunkCoder, ChunkEncoder, FilterCoder};
use crate::error::{invalid_option, Error, Result};
use crate::{Filter, Lzma2Options, Lzma2Property, LzmaAction};

use super::chunk_coder::{encoder_memory, Lzma2ChunkCoder};

/// Returns the most memory that [`Encoder`] uses with `props`.
pub fn memory_usage(props: lzma_sdk_c_sys::CLzma2EncProps) -> u64 {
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
    /// Creates an encoder and allocates its memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::Param`] if the SDK does not accept the options, for example if `lc` and `lp`
    /// together are more than 4, or [`Error::Mem`] if there is not enough memory.
    pub fn new(options: Lzma2Options) -> Result<Self> {
        Self::with_filters(options, &[])
    }

    /// Creates an encoder that passes the input through up to three `filters` first, in the given
    /// order.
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

    /// Encodes the next chunk of input, see the [streaming rules](crate#streaming).
    ///
    /// The encoder collects input until it has enough for the next chunk, so a call may write
    /// nothing. The encoded bytes do not depend on how the input is split. After the end a call
    /// without input returns `Ok((0, 0))`.
    ///
    /// To flush, repeat the call with the same action and the input that is left until
    /// [`Self::is_flushed`] returns `true`. A flush with nothing to write is complete at once.
    ///
    /// # Errors
    ///
    /// These errors do not change the encoder:
    ///
    /// - [`Error::Param`] if input or a flush follows after [`LzmaAction::Finish`] has taken all
    ///   input, or if a flush is not complete and a call has another action or not the input that
    ///   is left
    /// - [`Error::UnsupportedFeature`] for [`LzmaAction::FullFlush`] and
    ///   [`LzmaAction::FullBarrier`], and for [`LzmaAction::SyncFlush`] with a branch filter
    ///
    /// [`Error::OutputEof`] means that a call with any action but [`LzmaAction::Run`] can neither
    /// consume input nor write output, because `output` is empty and there is more to write. The
    /// flush or the end of the stream has started then: repeat the call with the same action and
    /// with room in `output`.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once the stream has ended and all output is written.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Changes `lc`, `lp` and `pb` for the input that follows. The property byte and the dictionary
    /// stay the same.
    ///
    /// This is possible before the first input and after a complete [`LzmaAction::SyncFlush`],
    /// before more input is given.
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

    /// Returns the number of input bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the number of output bytes written so far.
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }

    /// Returns the property byte, which a decoder needs. It is known before the first call of
    /// [`Self::process`].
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
pub fn check_only_lc_lp_pb_differ(old: &Lzma2Options, new: &Lzma2Options) -> Result<()> {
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
