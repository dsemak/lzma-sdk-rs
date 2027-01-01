//! Incremental raw `LZMA2` decoder.

use std::fmt;

use crate::coder::{fmt_coder, FilterDecoder, Progress};
use crate::error::Result;
use crate::{Filter, Lzma2Property, LzmaAction};

use super::sdk_decoder::SdkDecoder;

/// Stateful `LZMA2` decoder for incremental processing.
pub struct Decoder {
    sdk: SdkDecoder,
    filters: Option<FilterDecoder>,
    progress: Progress,
}

impl Decoder {
    /// Creates a new `LZMA2` decoder for the provided property byte.
    ///
    /// The byte sets the size of the dictionary, which is allocated here. There is no memory limit, and
    /// byte 40 asks for 4 GiB, so check a byte from untrusted data first.
    ///
    /// # Arguments
    ///
    /// * `property` - The property byte to use for the decoding.
    ///
    /// # Returns
    ///
    /// A [`Result`] containing the [`Decoder`] or an [`Error`](crate::error::Error)
    /// if the decoder failed to initialize.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`](crate::Error::Unsupported) if the property byte is more than 40, or
    /// [`Error::Mem`](crate::Error::Mem) if there is not enough memory.
    pub fn new(property: Lzma2Property) -> Result<Self> {
        Self::with_filters(property, &[])
    }

    /// Creates a new `LZMA2` decoder for a stream that was encoded with `filters`.
    ///
    /// If the stream is damaged or truncated, up to 15 decoded bytes that a branch filter could not
    /// convert are left out for each filter.
    ///
    /// # Arguments
    ///
    /// * `property` - The property byte to use for the decoding.
    /// * `filters` - The same list as for
    ///   [`Lzma2Encoder::with_filters`](crate::Lzma2Encoder::with_filters).
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`](crate::Error::InvalidOption) if
    /// there are more than three filters or a filter has an option that is not valid, or
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version does
    /// not have a filter.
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

    /// Resets the decoder so it can process a new `LZMA2` stream.
    pub fn reset(&mut self) {
        self.sdk.restart();
        if let Some(filters) = &mut self.filters {
            filters.reset();
        }
        self.progress.reset(None);
    }

    /// Decodes a chunk of compressed `LZMA2` input data into the provided output buffer.
    ///
    /// Call this method repeatedly to incrementally decode streams; it supports chunked input and output.
    ///
    /// # Arguments
    ///
    /// * `input` - The next slice of compressed bytes to decode.
    /// * `output` - Mutable buffer to receive decompressed bytes.
    /// * `action` - Signals whether to continue or finish decoding (see [`LzmaAction`]).
    ///
    /// # Returns
    ///
    /// Returns a [`Result`] with the number of input bytes consumed and output bytes written,
    /// or an [`Error`](crate::error::Error) if decoding fails.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying SDK reports a failure during decoding.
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
    /// newer versions it can differ by up to 4 bytes if the first byte of the `LZMA` data in a chunk is
    /// wrong.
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
        let mut decode = |input: &[u8], output: &mut [u8]| sdk.decode(input, output);
        self.progress
            .process(input, output, action, |input, output| match filters {
                Some(filters) => filters.decode(input, output, &mut decode),
                None => decode(input, output),
            })
    }

    /// Returns `true` once the decoder has finished the current stream.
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
        fmt_coder(formatter, "Lzma2Decoder", totals, self.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use super::Decoder;
    use crate::lzma2::compress;
    use crate::testing::{self, alloc::without_memory};
    use crate::{Error, Lzma2Options, Lzma2Property};

    fn sample_payload() -> Vec<u8> {
        b"incremental lzma2 decode".repeat(64)
    }

    fn decode_all(decoder: &mut Decoder, compressed: &[u8], output_chunk_len: usize) -> Vec<u8> {
        testing::decode_all(compressed, output_chunk_len, |input, output, action| {
            let result = decoder.process(input, output, action);
            (result, decoder.is_finished())
        })
    }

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

    #[test]
    fn process_round_trips_incrementally_and_tracks_totals() {
        let input = sample_payload();
        let compressed = compress(&input, &Lzma2Options::default()).unwrap();
        let mut decoder = Decoder::new(compressed.property).unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 37);

        assert_eq!(restored, input);
        assert!(decoder.is_finished());
        assert_eq!(decoder.total_in(), compressed.compressed.len() as u64);
        assert_eq!(decoder.total_out(), input.len() as u64);
    }

    #[test]
    fn reset_clears_state_for_a_new_stream() {
        let input = sample_payload();
        let compressed = compress(&input, &Lzma2Options::default()).unwrap();
        let mut decoder = Decoder::new(compressed.property).unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 41);
        assert_eq!(restored, input);

        decoder.reset();
        assert!(!decoder.is_finished());
        assert_eq!(decoder.total_in(), 0);
        assert_eq!(decoder.total_out(), 0);

        let restored = decode_all(&mut decoder, &compressed.compressed, 29);
        assert_eq!(restored, input);
    }
}
