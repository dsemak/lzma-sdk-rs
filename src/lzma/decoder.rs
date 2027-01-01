//! Incremental raw `LZMA` decoder.

use std::fmt;

use crate::coder::{fmt_coder, FilterDecoder, Progress};
use crate::error::Result;
use crate::{Filter, LzmaAction, LzmaProps};

use super::sdk_decoder::{SdkDecoder, StreamEnd};

/// Stateful raw `LZMA` decoder for incremental processing.
pub struct Decoder {
    sdk: SdkDecoder,
    filters: Option<FilterDecoder>,
    progress: Progress,
}

impl Decoder {
    /// Creates a new raw `LZMA` decoder for the provided property set.
    ///
    /// # Arguments
    ///
    /// * `props` - The properties to use for the decoding.
    ///
    /// # Returns
    ///
    /// A [`Result`] containing the decoder or an [`Error`](crate::error::Error) if the decoder failed to initialize.
    ///
    /// # Errors
    ///
    /// Returns an error if the SDK cannot allocate or initialize the decoder.
    pub fn new(props: &LzmaProps) -> Result<Self> {
        Self::with_end(props, StreamEnd::MarkerOrInputEnd)
    }

    /// Creates a new raw `LZMA` decoder for a stream that was encoded with `filters`.
    ///
    /// Unlike with [`Self::new`], the end of the stream must be known, because the last bytes of the
    /// data are not converted by a branch filter.
    ///
    /// If the stream is damaged or truncated, up to 15 decoded bytes that a branch filter could not
    /// convert are left out for each filter.
    ///
    /// # Arguments
    ///
    /// * `props` - The properties to use for the decoding.
    /// * `filters` - The same list as for [`RawEncoder::with_filters`](crate::RawEncoder::with_filters).
    /// * `size` - The size of the decoded data, or `None` if the stream has an end marker. A stream of
    ///   known size may have a marker too.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`](crate::Error::InvalidOption) if
    /// there are more than three filters or a filter has an option that is not valid, or
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version does
    /// not have a filter.
    pub fn with_filters(props: &LzmaProps, filters: &[Filter], size: Option<u64>) -> Result<Self> {
        let filters = FilterDecoder::new(filters)?;
        let mut decoder = Self::with_end(props, size.map_or(StreamEnd::Marker, StreamEnd::Size))?;
        decoder.filters = filters;
        Ok(decoder)
    }

    fn with_end(props: &LzmaProps, end: StreamEnd) -> Result<Self> {
        let mut sdk = SdkDecoder::new();
        sdk.start(props, end)?;
        Ok(Self {
            sdk,
            filters: None,
            progress: Progress::default(),
        })
    }

    /// Resets the decoder so it can process a new raw `LZMA` stream.
    pub fn reset(&mut self) {
        self.sdk.restart();
        if let Some(filters) = &mut self.filters {
            filters.reset();
        }
        self.progress.reset(None);
    }

    /// Decodes a chunk of raw `LZMA`-encoded input into the provided output buffer.
    ///
    /// Advances the decoder state by processing up to `input.len()` bytes, writing
    /// up to `output.len()` bytes, according to the specified [`LzmaAction`].
    ///
    /// # Arguments
    ///
    /// * `input` - Encoded LZMA input bytes to be consumed.
    /// * `output` - Mutable output buffer for decoded bytes.
    /// * `action` - Whether to continue decoding ([`LzmaAction::Run`](crate::LzmaAction::Run)) or
    ///   finish ([`LzmaAction::Finish`](crate::LzmaAction::Finish)) the stream.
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
    /// With [`Self::new`] the decoder does not know where a stream without an end marker ends. It
    /// counts as finished when all input is used with
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish), `output` is full, and the data may end
    /// there. This has two effects:
    ///
    /// * If `output` has room left after the last byte, the data is written, but the next call fails
    ///   with [`Error::InputEof`](crate::error::Error::InputEof). So does a call with room in
    ///   `output` after the stream has finished.
    /// * If `output` is smaller than the data, [`Self::is_finished`] may return `true` while bytes
    ///   are still missing.
    ///
    /// If the size is known, do not pass a larger `output` than the data needs, and repeat the call
    /// until [`Self::total_out`] reaches the size.
    ///
    /// # Errors
    ///
    /// Returns an error if the decode operation cannot proceed or the stream is corrupted.
    ///
    /// With [`LzmaAction::Finish`](crate::LzmaAction::Finish) a call that can neither consume input
    /// nor write output before the end of the stream fails with
    /// [`Error::InputEof`](crate::error::Error::InputEof) if the stream is truncated, or with
    /// [`Error::OutputEof`](crate::error::Error::OutputEof) if `output` is empty and there is more
    /// to write. These two errors do not change the decoder.
    ///
    /// After any other error every call returns the same error until [`Self::reset`] is called. If
    /// a call uses input or writes output before it finds the error, it returns `Ok` with the
    /// counts, and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged data depends on the buffer sizes.
    /// Before SDK 23.01 the input count may leave out the input used just before damaged data. With
    /// newer versions it can differ by up to 4 bytes if the first byte of the `LZMA` data is wrong.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let sdk = &mut self.sdk;
        let filters = &mut self.filters;
        let mut decode = |input: &[u8], output: &mut [u8]| sdk.decode(input, output, action);
        self.progress
            .process(input, output, action, |input, output| match filters {
                Some(filters) => filters.decode(input, output, &mut decode),
                None => decode(input, output),
            })
    }

    /// Returns `true` once the decoder has finished the current stream.
    ///
    /// For a stream without an end marker this may be too early, see [`Self::process`].
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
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
        fmt_coder(formatter, "RawDecoder", totals, self.is_finished())
    }
}
