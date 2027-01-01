//! The SDK decoder for `LZMA2` data and the memory that it needs.

use std::mem::MaybeUninit;

use crate::coder::{Step, StepState};
use crate::error::{map_status, Result};
use crate::lzma::{self, FinishMode};
use crate::sdk::alloc;
use crate::Lzma2Property;

use super::MAX_LC_LP;

/// Returns the most memory that [`SdkDecoder`] requests for a dictionary of `dict_size` bytes.
pub(crate) fn decoder_memory(dict_size: u32) -> u64 {
    // The SDK always allocates the probabilities for the largest sum of `lc` and `lp`.
    lzma::decoder_memory(MAX_LC_LP, dict_size)
}

/// Returns the same as [`lzma::stream_decoder_memory`] for `LZMA2` data.
pub(crate) fn stream_decoder_memory(dict_size: u32, filter_count: usize) -> u64 {
    lzma::stream_decoder_memory(MAX_LC_LP, dict_size, filter_count)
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
    pub(super) fn restart(&mut self) {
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
