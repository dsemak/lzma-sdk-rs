//! The SDK decoder for raw `LZMA` data and the memory that it needs.

use std::mem::MaybeUninit;

use crate::coder::{FilterDecoder, Step, StepState, BASE_MEMORY};
use crate::error::{map_status, Error, Result};
use crate::sdk::alloc;
use crate::{LzmaAction, LzmaOptions, LzmaProps};

use super::round_dict_size;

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

/// Finish mode used by decode operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishMode {
    /// Decode as much as possible without requiring the stream to end.
    Any,
    /// Require the current call to finish the stream.
    End,
}

impl FinishMode {
    pub(crate) fn as_raw(self) -> lzma_sdk_c_sys::ELzmaFinishMode {
        match self {
            Self::Any => lzma_sdk_c_sys::ELzmaFinishMode_LZMA_FINISH_ANY,
            Self::End => lzma_sdk_c_sys::ELzmaFinishMode_LZMA_FINISH_END,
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

/// Returns the most memory that [`SdkDecoder`] requests for a dictionary of `dict_size` bytes and this
/// sum of `lc` and `lp`.
pub(crate) fn decoder_memory(lc_lp: u32, dict_size: u32) -> u64 {
    // `LzmaDec_Allocate` rounds the size up to these units since SDK 16.04.
    let unit = match dict_size {
        0..0x40_0000 => 1 << 12,
        0x40_0000..0x4000_0000 => 1 << 20,
        0x4000_0000.. => 1 << 22,
    };
    // The largest number of probabilities in all SDK versions, two bytes each.
    let probs = 1984 + (0x300 << lc_lp);
    u64::from(dict_size).next_multiple_of(unit) + 2 * probs
}

/// Returns the most memory that a decoder of a file or a raw stream needs if the encoder has used a
/// dictionary of `dict_size` bytes, this sum of `lc` and `lp` and `filter_count` filters.
///
/// The encoders round the dictionary size up when they write it.
pub(crate) fn stream_decoder_memory(lc_lp: u32, dict_size: u32, filter_count: usize) -> u64 {
    let dict_size = round_dict_size(dict_size.max(LzmaOptions::MIN_DICT_SIZE));
    BASE_MEMORY + decoder_memory(lc_lp, dict_size) + FilterDecoder::memory_usage(filter_count)
}

/// The decoder of the SDK with its memory. It has none until the first stream starts.
pub(crate) struct SdkDecoder {
    state: lzma_sdk_c_sys::CLzmaDec,
    /// The properties for which `state` has memory.
    props: Option<LzmaProps>,
    end: StreamEnd,
    /// Number of bytes decoded from the current stream.
    decoded: u64,
}

impl SdkDecoder {
    pub(crate) fn new() -> Self {
        // SAFETY: Zero is valid for every field. `LzmaDec_Construct` also only sets the pointers to
        // null.
        let state = unsafe { MaybeUninit::<lzma_sdk_c_sys::CLzmaDec>::zeroed().assume_init() };
        Self {
            state,
            props: None,
            end: StreamEnd::MarkerOrInputEnd,
            decoded: 0,
        }
    }

    /// Starts a stream that ends as described by `end`.
    ///
    /// The memory for other properties is freed before the new one is allocated. After an error the
    /// decoder holds no memory.
    pub(crate) fn start(&mut self, props: &LzmaProps, end: StreamEnd) -> Result<()> {
        if self.props.as_ref() != Some(props) {
            *self = Self::new();
            let encoded = props.encode();
            // SAFETY: The pointers in `state` are null, and `encoded` has the 5 bytes that the call
            // reads.
            let code = unsafe {
                lzma_sdk_c_sys::LzmaDec_Allocate(
                    &mut self.state,
                    encoded.as_ptr(),
                    lzma_sdk_c_sys::LZMA_PROPS_SIZE,
                    alloc(),
                )
            };
            // The SDK frees what it has allocated before it fails.
            if code != lzma_sdk_c_sys::SZ_OK as i32 {
                return Err(map_status(code));
            }
            self.props = Some(*props);
        }
        self.end = end;
        self.restart();
        Ok(())
    }

    /// Starts a stream with the same properties and the same kind of end as the last one, for which
    /// [`Self::start`] must have succeeded.
    pub(super) fn restart(&mut self) {
        // SAFETY: `state` is initialized. The call only sets fields and does not use the pointers.
        unsafe {
            lzma_sdk_c_sys::LzmaDec_Init(&mut self.state);
        }
        self.decoded = 0;
    }

    /// Returns the most memory that a decoder requests for a stream with these properties.
    pub(crate) fn required_memory(props: &LzmaProps) -> u64 {
        decoder_memory(props.lc().get() + props.lp().get(), props.dict_size())
    }

    /// Returns the memory that the decoder holds, as [`Self::required_memory`] counts it.
    pub(crate) fn memory_usage(&self) -> u64 {
        self.props.as_ref().map_or(0, Self::required_memory)
    }

    /// Decodes up to the end of the stream or of the buffers and checks whether the stream has ended.
    /// [`Self::start`] must have succeeded.
    ///
    /// `action` matters only for a stream with [`StreamEnd::MarkerOrInputEnd`].
    pub(crate) fn decode(&mut self, input: &[u8], output: &mut [u8], action: LzmaAction) -> Step {
        assert!(self.props.is_some(), "the decoder has not been started");
        decode_step(
            &mut self.state,
            &mut self.decoded,
            self.end,
            input,
            output,
            action,
        )
    }
}

// SAFETY: The decoder owns `state.probs` and `state.dic`. They come from `malloc`, which lets any thread
// free them. `state.buf` may still point to old input or into the state after a call, but the SDK sets it
// again before it reads it. The SDK has no thread-local data.
unsafe impl Send for SdkDecoder {}

impl Drop for SdkDecoder {
    fn drop(&mut self) {
        // SAFETY: Both pointers are null or come from `alloc()`, and nothing uses them after this.
        unsafe {
            lzma_sdk_c_sys::LzmaDec_Free(&mut self.state, alloc());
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

#[cfg(test)]
mod tests {
    use super::decoder_memory;

    #[test]
    fn the_dictionary_is_rounded_up_like_in_the_sdk() {
        for (dict_size, expected) in [
            (1 << 12, 1 << 12),
            ((1 << 12) + 1, 2 << 12),
            ((1 << 22) - 1, 1 << 22),
            (1 << 22, 1 << 22),
            ((1 << 22) + 1, 5 << 20),
            ((1 << 30) - 1, 1 << 30),
            (1 << 30, 1 << 30),
            ((1 << 30) + 1, (1 << 30) + (1 << 22)),
            (u32::MAX, 1 << 32),
        ] {
            let dictionary = decoder_memory(0, dict_size) - decoder_memory(0, 0);
            assert_eq!(dictionary, expected, "{dict_size}");
        }
    }
}
