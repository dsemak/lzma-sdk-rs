//! Incremental raw `LZMA2` decoder.

use std::fmt;
use std::mem::MaybeUninit;

use crate::alloc;
use crate::chain::FilterDecoder;
use crate::decode::{Progress, Step, StepState};
use crate::error::{map_status, Result};
use crate::lzma::{self, FinishMode};
use crate::{fmt_coder, Filter, Lzma2Property, LzmaAction};

/// The largest sum of `lc` and `lp` in `LZMA2` data. The SDK always allocates the probabilities for it.
const ALLOCATED_LC_LP: u32 = 4;

/// Returns the most memory that [`SdkDecoder`] requests for a dictionary of `dict_size` bytes.
pub(crate) fn decoder_memory(dict_size: u32) -> u64 {
    lzma::decoder_memory(ALLOCATED_LC_LP, dict_size)
}

/// Returns the same as [`lzma::stream_decoder_memory`] for `LZMA2` data.
pub(crate) fn stream_decoder_memory(dict_size: u32, filter_count: usize) -> u64 {
    lzma::stream_decoder_memory(ALLOCATED_LC_LP, dict_size, filter_count)
}

/// The decoder of the SDK with its memory. It has none until the first stream starts.
pub(crate) struct SdkDecoder {
    state: lzma_sdk_c_sys::CLzma2Dec,
}

impl SdkDecoder {
    pub(crate) fn new() -> Self {
        // SAFETY: Zero is valid for every field. `Lzma2Dec_Construct` also only sets the pointers to
        // null.
        let state = unsafe { MaybeUninit::<lzma_sdk_c_sys::CLzma2Dec>::zeroed().assume_init() };
        Self { state }
    }

    /// Starts a stream. A dictionary of another size is freed before the new one is allocated.
    pub(crate) fn start(&mut self, property: Lzma2Property) -> Result<()> {
        // SAFETY: The pointers in `state` are null or come from `alloc()`.
        let code =
            unsafe { lzma_sdk_c_sys::Lzma2Dec_Allocate(&mut self.state, property.raw(), alloc()) };
        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }
        self.restart();
        Ok(())
    }

    /// Starts a stream with the same property as the last one, for which [`Self::start`] must have
    /// succeeded.
    fn restart(&mut self) {
        // SAFETY: `state` is initialized. The call only sets fields and does not use the pointers.
        unsafe {
            lzma_sdk_c_sys::Lzma2Dec_Init(&mut self.state);
        }
    }

    /// Makes one SDK call. [`Self::start`] must have succeeded.
    ///
    /// The SDK sets the number of bytes consumed and written even if it fails, but before 23.01 the
    /// first one leaves out the input of the step that failed.
    pub(crate) fn decode(&mut self, input: &[u8], output: &mut [u8]) -> Step {
        assert!(self.is_allocated(), "the decoder has not been started");
        let mut input_consumed = input.len();
        let mut output_written = output.len();
        let mut status = lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_NOT_SPECIFIED;

        // SAFETY: `state` has a dictionary and probabilities, because `start` has allocated them. The
        // buffers are valid for the lengths passed with them, and `status` is a live out-parameter.
        let code = unsafe {
            lzma_sdk_c_sys::Lzma2Dec_DecodeToBuf(
                &mut self.state,
                output.as_mut_ptr(),
                &mut output_written,
                input.as_ptr(),
                &mut input_consumed,
                // `FinishMode::End` fails if the stream does not end within `output`.
                FinishMode::Any.as_raw(),
                &mut status,
            )
        };

        let state = if code != lzma_sdk_c_sys::SZ_OK as i32 {
            StepState::Failed(map_status(code))
        } else if status == lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_FINISHED_WITH_MARK {
            StepState::Finished
        } else {
            StepState::InProgress
        };

        Step {
            consumed: input_consumed,
            written: output_written,
            state,
        }
    }

    /// Returns whether [`Self::start`] has allocated the memory.
    fn is_allocated(&self) -> bool {
        !self.state.decoder.dic.is_null() && !self.state.decoder.probs.is_null()
    }
}

// SAFETY: The decoder owns `state.decoder.probs` and `state.decoder.dic`. They come from `malloc`,
// which lets any thread free them. `state.decoder.buf` may still point to old input or into the state
// after a call, but the SDK sets it again before it reads it. The SDK has no thread-local data.
unsafe impl Send for SdkDecoder {}

impl Drop for SdkDecoder {
    fn drop(&mut self) {
        // SAFETY: Both pointers are null or come from `alloc()`, and nothing uses them after this.
        unsafe {
            lzma_sdk_c_sys::LzmaDec_Free(&mut self.state.decoder, alloc());
        }
    }
}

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
    use crate::lzma2::encoder::compress;
    use crate::test_alloc::without_memory;
    use crate::{Error, Lzma2Options, Lzma2Property, LzmaAction};

    fn sample_payload() -> Vec<u8> {
        b"incremental lzma2 decode".repeat(64)
    }

    fn decode_all(decoder: &mut Decoder, compressed: &[u8], output_chunk_len: usize) -> Vec<u8> {
        let mut restored = Vec::new();
        let mut offset = 0;
        let mut output = vec![0_u8; output_chunk_len];

        while !decoder.is_finished() {
            let action = if offset == compressed.len() {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            let (consumed, written) = decoder
                .process(&compressed[offset..], &mut output, action)
                .unwrap();
            assert!(
                decoder.is_finished() || consumed != 0 || written != 0,
                "decoder made no progress"
            );
            offset += consumed;
            restored.extend_from_slice(&output[..written]);
        }

        restored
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
