//! Incremental raw `LZMA2` decoder.

use std::fmt;
use std::mem::MaybeUninit;

use crate::alloc;
use crate::chain::FilterDecoder;
use crate::decode::{Progress, Step, StepState};
use crate::error::{map_status, Result};
use crate::lzma::FinishMode;
use crate::{fmt_coder, Filter, Lzma2Property, LzmaAction};

/// Stateful `LZMA2` decoder for incremental processing.
pub struct Decoder {
    state: lzma_sdk_c_sys::CLzma2Dec,
    allocated: bool,
    filters: Option<FilterDecoder>,
    progress: Progress,
}

impl Decoder {
    /// Creates a new `LZMA2` decoder for the provided property byte.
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
    /// Returns an error if the decoder failed to initialize.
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
        let mut state = MaybeUninit::<lzma_sdk_c_sys::CLzma2Dec>::zeroed();

        // SAFETY: `state` is valid storage for the decoder state and the property byte is passed
        // exactly as required by the SDK.
        let code = unsafe {
            lzma_sdk_c_sys::Lzma2Dec_Allocate(state.as_mut_ptr(), property.raw(), alloc())
        };

        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }

        // SAFETY: `Lzma2Dec_Allocate` returned success and initialized the decoder state.
        let state = unsafe { state.assume_init() };

        let mut decoder = Self {
            state,
            allocated: true,
            filters,
            progress: Progress::default(),
        };

        decoder.reset();

        Ok(decoder)
    }

    /// Resets the decoder so it can process a new `LZMA2` stream.
    pub fn reset(&mut self) {
        // SAFETY: `self.state` is an initialized decoder allocated by the SDK.
        unsafe {
            lzma_sdk_c_sys::Lzma2Dec_Init(&mut self.state);
        }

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
    /// Before SDK 23.01 the input count may leave out the input used just before damaged data.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let state = &mut self.state;
        let filters = &mut self.filters;
        let mut decode = |input: &[u8], output: &mut [u8]| decode(state, input, output);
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

// SAFETY: The decoder owns `state.decoder.probs` and `state.decoder.dic`. They come from `malloc`,
// which lets any thread free them. `state.decoder.buf` may still point to old input or into the state
// after a call, but the SDK sets it again before it reads it. The SDK has no thread-local data. The
// filters are `Send` themselves.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.allocated {
            // SAFETY: `self.state.decoder` was allocated by the SDK and is freed exactly once here.
            unsafe {
                lzma_sdk_c_sys::LzmaDec_Free(&mut self.state.decoder, alloc());
            }
        }
    }
}

/// Performs a single raw `LZMA2` decode operation into the provided output buffer.
///
/// This function advances the decoder state by consuming bytes from the input and producing
/// decoded output. It handles incremental decoding and may be called repeatedly for streaming.
///
/// # Arguments
///
/// - `state`: Mutable reference to the decoder state allocated by the LZMA SDK.
/// - `input`: Slice of input (compressed) bytes to decode from.
/// - `output`: Mutable slice to receive decoded bytes.
///
/// # Returns
///
/// Returns a [`Step`] with details on how many bytes were consumed from the input and written to the
/// output, as well as the operation status. The SDK sets both numbers even if it fails, but
/// before 23.01 the first one leaves out the input of the step that failed.
fn decode(state: &mut lzma_sdk_c_sys::CLzma2Dec, input: &[u8], output: &mut [u8]) -> Step {
    let mut input_consumed = input.len();
    let mut output_written = output.len();
    let mut status = lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_NOT_SPECIFIED;

    // SAFETY: Decoder state is initialized, input/output buffers are valid for the passed
    // lengths, and `status` is a valid out-parameter for this call.
    let code = unsafe {
        lzma_sdk_c_sys::Lzma2Dec_DecodeToBuf(
            state,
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

#[cfg(test)]
mod tests {
    use super::Decoder;
    use crate::lzma2::encoder::compress;
    use crate::{Lzma2Options, LzmaAction};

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
