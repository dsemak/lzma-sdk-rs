//! State shared by the incremental decoders.

use crate::error::{Error, Result};
use crate::LzmaAction;

/// Where the decoder stands after one SDK call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    /// The stream has ended.
    Finished,
    /// The stream may end here, but the decoder cannot tell it from a stream that goes on.
    MaybeFinished,
    /// The stream needs more input or more room for output.
    InProgress,
}

/// Result of one SDK call.
pub(crate) struct Step {
    /// Number of bytes of input consumed.
    pub(crate) consumed: usize,
    /// Number of bytes of output written.
    pub(crate) written: usize,
    pub(crate) state: StepState,
}

/// Progress of a stream across `process` calls.
#[derive(Default)]
pub(crate) struct Progress {
    /// Byte decoded while looking for the end of the stream, not yet given to the caller.
    held: Option<u8>,
    /// First error of the SDK. Its state must not be used again until it is reset.
    error: Option<Error>,
    finished: bool,
    total_in: u64,
    total_out: u64,
}

impl Progress {
    /// Starts a new stream. With `Some(error)` every call fails until the next reset.
    pub(crate) fn reset(&mut self, error: Option<Error>) {
        *self = Self {
            error,
            ..Self::default()
        };
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.error.is_some()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    pub(crate) fn total_in(&self) -> u64 {
        self.total_in
    }

    pub(crate) fn total_out(&self) -> u64 {
        self.total_out
    }

    /// Runs one `process` call on top of `decode`, which makes one SDK call.
    ///
    /// The SDK does not look past the last byte that fits in the output, so it does not see the end
    /// of a stream that fills the output exactly. With [`LzmaAction::Finish`] this method then asks
    /// for one more byte. If there is one, it is held back for the next call.
    pub(crate) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
        mut decode: impl FnMut(&[u8], &mut [u8]) -> Result<Step>,
    ) -> Result<(usize, usize)> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }

        let mut consumed = 0;
        let mut written = 0;
        let mut state = StepState::InProgress;

        if let Some(first) = output.first_mut() {
            if let Some(byte) = self.held.take() {
                *first = byte;
                written = 1;
            }
        }

        if self.held.is_none() {
            let step = match decode(input, &mut output[written..]) {
                Ok(step) => step,
                Err(error) => return self.fail(error, consumed, written),
            };
            consumed += step.consumed;
            written += step.written;
            state = step.state;

            let output_is_full = written == output.len();
            if action.is_finish() && output_is_full && state == StepState::InProgress {
                let mut next = [0_u8];
                let step = match decode(&input[consumed..], &mut next) {
                    Ok(step) => step,
                    Err(error) => return self.fail(error, consumed, written),
                };
                consumed += step.consumed;
                state = step.state;
                self.held = (step.written != 0).then_some(next[0]);
            }
        }

        self.advance(consumed, written);
        self.finished = state == StepState::Finished && self.held.is_none();

        if self.finished || consumed != 0 || written != 0 {
            return Ok((consumed, written));
        }

        if self.held.is_some() || state == StepState::MaybeFinished {
            return if action.is_finish() {
                Err(Error::OutputEof)
            } else {
                Ok((0, 0))
            };
        }

        // SDK 9.20 and 16.04 report no error when an LZMA2 chunk needs more input than its header
        // says. They stop taking input instead.
        let had_room = action.is_finish() || !output.is_empty();
        if had_room && !input.is_empty() {
            return self.fail(Error::Data, consumed, written);
        }

        if action.is_finish() {
            return Err(Error::InputEof);
        }

        Ok((consumed, written))
    }

    /// Stores `error`. If the call already has output or used input, the next call reports it.
    fn fail(&mut self, error: Error, consumed: usize, written: usize) -> Result<(usize, usize)> {
        self.finished = false;
        self.error = Some(error.clone());
        if consumed == 0 && written == 0 {
            return Err(error);
        }
        self.advance(consumed, written);
        Ok((consumed, written))
    }

    fn advance(&mut self, consumed: usize, written: usize) {
        self.total_in += consumed as u64;
        self.total_out += written as u64;
    }
}
