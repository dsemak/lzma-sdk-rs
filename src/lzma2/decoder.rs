//! Streaming `LZMA2` decoder.

use std::fmt;

use crate::coder::{fmt_coder, FilterDecoder, Progress};
use crate::error::Result;
use crate::{Filter, Lzma2Property, LzmaAction};

use super::sdk_decoder::SdkDecoder;

/// Streaming `LZMA2` decoder.
pub struct Decoder {
    sdk: SdkDecoder,
    filters: Option<FilterDecoder>,
    progress: Progress,
}

impl Decoder {
    /// Creates a decoder for data with this property byte.
    ///
    /// The byte sets the size of the dictionary, which is allocated here. There is no memory limit,
    /// and byte 40 asks for 4 GiB, so check a byte from untrusted data first.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`](crate::Error::Unsupported) if the property byte is more than
    /// 40, or [`Error::Mem`](crate::Error::Mem) if there is not enough memory.
    pub fn new(property: Lzma2Property) -> Result<Self> {
        Self::with_filters(property, &[])
    }

    /// Creates a decoder for data that was encoded with `filters`, the same list as for
    /// [`Lzma2Encoder::with_filters`](crate::Lzma2Encoder::with_filters).
    ///
    /// If the stream is damaged or truncated, up to 15 decoded bytes that a branch filter could not
    /// convert are left out for each filter.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`](crate::Error::InvalidOption)
    /// if there are more than three filters or a filter has an option that is not valid, or
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version
    /// does not have a filter.
    pub fn with_filters(property: Lzma2Property, filters: &[Filter]) -> Result<Self> {
        let filters = FilterDecoder::new(filters)?;
        let mut sdk = SdkDecoder::new();
        sdk.start(property)?;

        Ok(Self {
            sdk,
            filters,
            progress: Progress::default(),
        })
    }

    /// Starts a new stream with the same property, also after an error.
    pub fn reset(&mut self) {
        self.sdk.restart();
        if let Some(filters) = &mut self.filters {
            filters.reset();
        }
        self.progress.reset(None);
    }

    /// Decodes the next chunk of input, see the [streaming rules](crate#streaming).
    ///
    /// Before damaged data the counts depend on the SDK version. With 9.20 the number of bytes
    /// decoded depends on the buffer sizes. Before 23.01 the input count may leave out the input
    /// used just before the damage. With newer versions it can differ by up to 4 bytes if the first
    /// byte of the `LZMA` data in a chunk is wrong.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most
    /// 273 bytes. The SDK can ask for more input before it writes them.
    ///
    /// # Errors
    ///
    /// With [`LzmaAction::Finish`] a call that can neither consume input nor write output before
    /// the end of the stream fails with [`Error::InputEof`](crate::Error::InputEof) if the stream
    /// is truncated, or with [`Error::OutputEof`](crate::Error::OutputEof) if `output` is empty and
    /// there is more to write. An action that only encoders have fails with
    /// [`Error::Param`](crate::Error::Param). These errors do not change the decoder.
    ///
    /// After any other error, such as one for damaged data, every call returns the same error until
    /// [`Self::reset`] is called.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let sdk = &mut self.sdk;
        let filters = &mut self.filters;
        let mut decode = |input: &[u8], output: &mut [u8]| sdk.decode(input, output);
        self.progress
            .process(input, output, action, |input, output| match filters {
                Some(filters) => filters.decode(input, output, &mut decode),
                None => decode(input, output),
            })
    }

    /// Returns `true` once the stream has ended and all output is written.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns the number of input bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the number of output bytes written so far.
    pub fn total_out(&self) -> u64 {
        self.progress.total_out()
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Lzma2Decoder", totals, self.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use super::Decoder;
    use crate::testing::alloc::without_memory;
    use crate::{Error, Lzma2Property};

    #[test]
    fn only_property_bytes_up_to_40_are_valid() {
        // Without memory no byte allocates a large dictionary, and valid ones fail with another error.
        for byte in 0..=u8::MAX {
            let result = without_memory(|| Decoder::new(Lzma2Property::new(byte)));
            let expected = if byte <= 40 {
                Error::Mem
            } else {
                Error::Unsupported
            };
            assert_eq!(result.err(), Some(expected), "{byte}");
        }
    }
}
