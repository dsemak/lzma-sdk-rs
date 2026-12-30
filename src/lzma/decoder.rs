//! Incremental raw `LZMA` decoder.

use std::fmt;
use std::mem::MaybeUninit;

use crate::alloc;
use crate::chain::FilterDecoder;
use crate::decode::{Progress, Step, StepState};
use crate::error::{map_status, Error, Result};
use crate::lzma::FinishMode;
use crate::{fmt_coder, Filter, LzmaAction, LzmaProps};

/// Outcome reported by raw `LZMA` decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeStatus {
    /// The SDK did not provide a more specific status value.
    NotSpecified,
    /// The stream finished and consumed an explicit end marker.
    FinishedWithMark,
    /// The stream is still in progress.
    NotFinished,
    /// More input is required to continue decoding.
    NeedsMoreInput,
    /// The stream may have finished even though no explicit marker was seen.
    MaybeFinishedWithoutMark,
}

impl DecodeStatus {
    /// Converts a raw `LZMA` status code to a [`DecodeStatus`].
    fn from_raw(status: lzma_sdk_c_sys::ELzmaStatus) -> Self {
        match status {
            value if value == lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_FINISHED_WITH_MARK => {
                Self::FinishedWithMark
            }
            value if value == lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_NOT_FINISHED => {
                Self::NotFinished
            }
            value if value == lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_NEEDS_MORE_INPUT => {
                Self::NeedsMoreInput
            }
            value
                if value == lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_MAYBE_FINISHED_WITHOUT_MARK =>
            {
                Self::MaybeFinishedWithoutMark
            }
            _ => Self::NotSpecified,
        }
    }
}

/// How the end of a raw `LZMA` stream is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamEnd {
    /// The stream ends with a marker, or without one at the end of the input.
    MarkerOrInputEnd,
    /// The stream ends with a marker.
    Marker,
    /// The stream ends after this many decoded bytes. A marker may follow.
    Size(u64),
}

/// Stateful raw `LZMA` decoder for incremental processing.
pub struct Decoder {
    state: lzma_sdk_c_sys::CLzmaDec,
    allocated: bool,
    end: StreamEnd,
    /// Number of bytes decoded by the SDK, with the bytes that the filters and [`Progress`] may hold
    /// back.
    decoded: u64,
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

    /// Creates a new raw `LZMA` decoder for a stream that ends as described by `end`.
    pub(crate) fn with_end(props: &LzmaProps, end: StreamEnd) -> Result<Self> {
        let encoded = props.encode();
        let mut state = MaybeUninit::<lzma_sdk_c_sys::CLzmaDec>::zeroed();

        // SAFETY: `state` is valid storage for the decoder state and `encoded` contains the
        // exact 5-byte properties blob expected by `LzmaDec_Allocate`.
        let code = unsafe {
            lzma_sdk_c_sys::LzmaDec_Allocate(
                state.as_mut_ptr(),
                encoded.as_ptr(),
                encoded.len() as u32,
                alloc(),
            )
        };

        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }

        // SAFETY: `LzmaDec_Allocate` returned success, so the decoder state is initialized.
        let state = unsafe { state.assume_init() };

        let mut decoder = Self {
            state,
            allocated: true,
            end,
            decoded: 0,
            filters: None,
            progress: Progress::default(),
        };

        decoder.reset();

        Ok(decoder)
    }

    /// Resets the decoder so it can process a new raw `LZMA` stream.
    pub fn reset(&mut self) {
        // SAFETY: `self.state` was allocated by `LzmaDec_Allocate` and remains owned by `self`.
        unsafe {
            lzma_sdk_c_sys::LzmaDec_Init(&mut self.state);
        }

        self.decoded = 0;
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
    /// Before SDK 23.01 the input count may leave out the input used just before damaged data.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let state = &mut self.state;
        let decoded = &mut self.decoded;
        let end = self.end;
        let filters = &mut self.filters;
        let mut decode = |input: &[u8], output: &mut [u8]| {
            decode_step(state, decoded, end, input, output, action)
        };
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

// SAFETY: The decoder owns `probs` and `dic`. They come from `malloc`, which lets any thread free
// them. `buf` may still point to old input or into the state after a call, but the SDK sets it again
// before it reads it. The SDK has no thread-local data. The filters are `Send` themselves.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.allocated {
            // SAFETY: `self.state` was initialized by the SDK and has not been freed yet.
            unsafe {
                lzma_sdk_c_sys::LzmaDec_Free(&mut self.state, alloc());
            }
        }
    }
}

/// Step result of a raw `LZMA` decode operation.
struct DecodeStep {
    /// Number of bytes of input consumed.
    input_consumed: usize,
    /// Number of bytes of output written.
    output_written: usize,
    /// Status of the last decode operation, or its error.
    status: Result<DecodeStatus>,
}

/// Decodes up to the end of the stream or of the buffers and checks whether the stream has ended.
///
/// `decoded` is the number of bytes decoded so far and is updated by this call.
fn decode_step(
    state: &mut lzma_sdk_c_sys::CLzmaDec,
    decoded: &mut u64,
    end: StreamEnd,
    input: &[u8],
    output: &mut [u8],
    action: LzmaAction,
) -> Step {
    let mut room = output.len();
    let mut finish_mode = FinishMode::Any;

    if let StreamEnd::Size(size) = end {
        let left = size.saturating_sub(*decoded);
        // If `left` does not fit in `usize`, it does not fit in `output` either.
        if let Some(left) = usize::try_from(left).ok().filter(|left| *left <= room) {
            room = left;
            finish_mode = FinishMode::End;
        }
    }

    let step = decode(state, input, &mut output[..room], finish_mode);
    *decoded += step.output_written as u64;

    let step_state = match (step.status, end) {
        (Err(error), _) => StepState::Failed(error),
        (Ok(DecodeStatus::FinishedWithMark), StreamEnd::Size(size)) if *decoded != size => {
            StepState::Failed(Error::Data)
        }
        (Ok(DecodeStatus::FinishedWithMark), _) => StepState::Finished,
        // The SDK reports this status when the bytes it looks at are all zero. This also happens in
        // the middle of a stream, so it is the end only if nothing else can follow.
        (Ok(DecodeStatus::MaybeFinishedWithoutMark), StreamEnd::Size(size)) if *decoded == size => {
            StepState::Finished
        }
        (Ok(DecodeStatus::MaybeFinishedWithoutMark), StreamEnd::MarkerOrInputEnd) => {
            // The SDK may keep input it reported as consumed in `tempBuf`.
            let input_is_used = step.input_consumed == input.len() && state.tempBufSize == 0;
            if action.is_finish() && input_is_used {
                StepState::Finished
            } else {
                StepState::MaybeFinished
            }
        }
        _ => StepState::InProgress,
    };

    Step {
        consumed: step.input_consumed,
        written: step.output_written,
        state: step_state,
    }
}

/// Performs a single raw LZMA decode operation into the provided output buffer.
///
/// This function advances the decoder state by consuming bytes from the input and producing
/// decoded output. It handles incremental decoding and may be called repeatedly for streaming.
///
/// # Arguments
///
/// * `state` - Mutable reference to the decoder state allocated by the LZMA SDK.
/// * `input` - Slice of input (compressed) bytes to decode from.
/// * `output` - Mutable slice to receive decoded bytes.
/// * `finish_mode` - Indicates the decoding termination behavior (see [`FinishMode`]).
///
/// # Returns
///
/// Returns a [`DecodeStep`] with details on how many bytes were consumed from the input and written
/// to the output, as well as the operation status. The SDK sets both numbers even if it fails,
/// but before 23.01 the first one leaves out the input of the step that failed.
fn decode(
    state: &mut lzma_sdk_c_sys::CLzmaDec,
    input: &[u8],
    output: &mut [u8],
    finish_mode: FinishMode,
) -> DecodeStep {
    let mut input_consumed = input.len();
    let mut output_written = output.len();
    let mut status = lzma_sdk_c_sys::ELzmaStatus_LZMA_STATUS_NOT_SPECIFIED;

    // SAFETY: Decoder state is initialized, buffers are valid for the passed lengths, and
    // `status` is a valid out-parameter until the call returns.
    let code = unsafe {
        lzma_sdk_c_sys::LzmaDec_DecodeToBuf(
            state,
            output.as_mut_ptr(),
            &mut output_written,
            input.as_ptr(),
            &mut input_consumed,
            finish_mode.as_raw(),
            &mut status,
        )
    };

    let status = if code == lzma_sdk_c_sys::SZ_OK as i32 {
        Ok(DecodeStatus::from_raw(status))
    } else {
        Err(map_status(code))
    };

    DecodeStep {
        input_consumed,
        output_written,
        status,
    }
}
