//! State shared by the incremental decoders.

use std::mem;

use crate::error::{Error, Result};
use crate::LzmaAction;

/// Memory that a decoder uses without the memory for the data. It is enough for the decoder itself, if it
/// is on the heap, and for the list of filters in a block header of an `.xz` file.
pub(crate) const BASE_MEMORY: u64 = 1 << 12;

/// Returns an error if `required` is over the limit. `u64::MAX` means no limit.
pub(crate) fn check_memory_limit(required: u64, limit: u64) -> Result<()> {
    if required > limit {
        return Err(Error::MemoryLimit { required, limit });
    }
    Ok(())
}

/// Where the decoder stands after one SDK call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepState {
    /// The stream has ended.
    Finished,
    /// The stream may end here, but the decoder cannot tell it from a stream that goes on.
    MaybeFinished,
    /// The stream needs more input or more room for output.
    InProgress,
    /// The stream needs more room for output, or it ends without any. A decoder that can find the end
    /// without output reports this, so that [`Progress`] looks for the end in every call.
    OutputFull,
    /// The decoder stopped before the end of the input to tell the caller something. The next call
    /// goes on.
    Paused,
    /// The decoder has waited for its threads as long as the caller allows. The next call goes on.
    TimedOut,
    /// The decoder cannot go on until the caller changes its settings. The error is not kept.
    Blocked(Error),
    /// The call failed. It may still have consumed input and written output before that.
    Failed(Error),
    /// Like [`Self::Failed`], but the decoder may hold more output from before the error. It can be
    /// called again without input to get it.
    FailedWithOutput(Error),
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
    /// First error of the SDK. Its state must not be used again until it is reset, except while
    /// `has_more_output` is set. The caller gets the error after all output.
    error: Option<Error>,
    /// The SDK may still hold output from before `error`.
    has_more_output: bool,
    /// The step that has decoded `held` has also stopped with [`StepState::Paused`].
    is_paused: bool,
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

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    /// Returns whether the next call can write a byte without decoding.
    pub(crate) fn has_held_byte(&self) -> bool {
        self.held.is_some()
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
    /// for one more byte. If there is one, it is held back for the next call. The same is done after
    /// [`StepState::FailedWithOutput`], to know if the error comes next, and with every action after
    /// [`StepState::OutputFull`].
    ///
    /// If that byte comes with [`StepState::Paused`], the next call with room for it stops right after it.
    /// Until then [`Self::has_held_byte`] tells the decoder to keep its message to the caller.
    ///
    /// If `decode` fails after it has made progress, this call returns the progress and the next one
    /// returns the error.
    ///
    /// The flushing actions are only for encoders and return [`Error::Param`].
    pub(crate) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
        mut decode: impl FnMut(&[u8], &mut [u8]) -> Step,
    ) -> Result<(usize, usize)> {
        if action.is_flush() {
            return Err(Error::Param);
        }

        let mut consumed = 0;
        let mut written = 0;
        let mut state = StepState::InProgress;

        if let Some(first) = output.first_mut() {
            if let Some(byte) = self.held.take() {
                *first = byte;
                written = 1;
                if mem::take(&mut self.is_paused) {
                    state = StepState::Paused;
                }
            }
        }

        let can_decode = self.held.is_none() && state != StepState::Paused;
        if can_decode && (self.error.is_none() || self.has_more_output) {
            let input = if self.has_more_output { &[] } else { input };
            let step = decode(input, &mut output[written..]);
            consumed += step.consumed;
            written += step.written;
            state = step.state;

            let rest = match &state {
                StepState::InProgress if action.is_finish() => Some(&input[consumed..]),
                StepState::OutputFull => Some(&input[consumed..]),
                StepState::FailedWithOutput(_) => Some(&[][..]),
                _ => None,
            };
            if let Some(rest) = rest.filter(|_| written == output.len()) {
                let mut next = [0_u8];
                let step = decode(rest, &mut next);
                consumed += step.consumed;
                state = step.state;
                self.held = (step.written != 0).then_some(next[0]);
            }

            self.is_paused = self.held.is_some() && state == StepState::Paused;
            self.has_more_output =
                self.held.is_some() && matches!(state, StepState::FailedWithOutput(_));
        }

        self.total_in += consumed as u64;
        self.total_out += written as u64;
        self.finished = state == StepState::Finished && self.held.is_none();
        if let StepState::Failed(error) | StepState::FailedWithOutput(error) = &state {
            self.error.get_or_insert_with(|| error.clone());
        }

        if self.finished || consumed != 0 || written != 0 {
            return Ok((consumed, written));
        }

        if self.held.is_none() {
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
        }

        match state {
            // The byte that is held back comes before the error.
            StepState::Blocked(error) if self.held.is_none() => return Err(error),
            StepState::TimedOut => return Ok((0, 0)),
            _ => {}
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
            self.error = Some(Error::Data);
            return Err(Error::Data);
        }

        if action.is_finish() {
            return Err(Error::InputEof);
        }

        Ok((consumed, written))
    }
}

/// Moves one byte from `input`, or returns `None` if it is empty.
pub(crate) fn take_byte(input: &mut &[u8]) -> Option<u8> {
    let (byte, rest) = input.split_first()?;
    *input = rest;
    Some(*byte)
}

/// Collects a field that may arrive in pieces.
pub(crate) struct FieldBuffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FieldBuffer<N> {
    pub(crate) fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Moves bytes from `input` until there are `size` of them, which must be at most `N`. Returns them
    /// if they are complete, and starts a new field with the next call.
    pub(crate) fn fill(&mut self, input: &mut &[u8], size: usize) -> Option<&[u8]> {
        let count = size.saturating_sub(self.len).min(input.len());
        let (taken, rest) = input.split_at(count);
        for (slot, byte) in self.bytes.iter_mut().skip(self.len).zip(taken) {
            *slot = *byte;
        }
        *input = rest;
        self.len += count;
        if self.len < size {
            return None;
        }
        self.len = 0;
        self.bytes.get(..size)
    }
}

#[cfg(test)]
mod tests {
    use super::{take_byte, FieldBuffer, Progress, Step, StepState};
    use crate::error::Error;
    use crate::LzmaAction;

    #[test]
    fn take_byte_moves_the_input_by_one_byte() {
        let mut input = &b"ab"[..];
        assert_eq!(take_byte(&mut input), Some(b'a'));
        assert_eq!(input, b"b");
        assert_eq!(take_byte(&mut input), Some(b'b'));
        assert_eq!(take_byte(&mut input), None);
        assert_eq!(input, b"");
    }

    /// Writes one byte and fails in the same call.
    fn write_and_fail(_: &[u8], output: &mut [u8]) -> Step {
        output[0] = 7;
        Step {
            consumed: 0,
            written: 1,
            state: StepState::Failed(Error::Data),
        }
    }

    #[test]
    fn a_byte_held_back_by_a_failed_call_comes_before_the_error() {
        let mut progress = Progress::default();
        let mut has_run = false;
        let mut decode = |input: &[u8], output: &mut [u8]| {
            if output.is_empty() {
                return Step {
                    consumed: 0,
                    written: 0,
                    state: StepState::InProgress,
                };
            }
            assert!(!has_run, "called again after an error");
            has_run = true;
            write_and_fail(input, output)
        };
        let mut output = [0_u8; 4];

        let result = progress.process(&[], &mut [], LzmaAction::Finish, &mut decode);
        assert_eq!(result, Err(Error::OutputEof));
        let result = progress.process(&[], &mut [], LzmaAction::Run, &mut decode);
        assert_eq!(result, Ok((0, 0)));

        let result = progress.process(&[], &mut output, LzmaAction::Finish, &mut decode);
        assert_eq!(result, Ok((0, 1)));
        assert_eq!(output[0], 7);
        assert_eq!(progress.total_out(), 1);
        assert!(!progress.is_finished());

        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let result = progress.process(&[], &mut output, action, &mut decode);
            assert_eq!(result, Err(Error::Data));
        }
        assert_eq!(progress.total_out(), 1);
    }

    #[test]
    fn a_byte_held_back_comes_before_an_error_that_the_caller_can_fix() {
        let blocked = Error::MemoryLimit {
            required: 2,
            limit: 1,
        };
        let mut progress = Progress::default();
        let mut has_written = false;
        let mut decode = |_: &[u8], output: &mut [u8]| {
            let Some(first) = output.first_mut().filter(|_| !has_written) else {
                let state = if has_written {
                    StepState::Blocked(blocked.clone())
                } else {
                    StepState::InProgress
                };
                return Step {
                    consumed: 0,
                    written: 0,
                    state,
                };
            };
            *first = 7;
            has_written = true;
            Step {
                consumed: 0,
                written: 1,
                state: StepState::Blocked(blocked.clone()),
            }
        };

        for _ in 0..2 {
            let result = progress.process(b"x", &mut [], LzmaAction::Finish, &mut decode);
            assert_eq!(result, Err(Error::OutputEof));
        }
        let result = progress.process(b"x", &mut [], LzmaAction::Run, &mut decode);
        assert_eq!(result, Ok((0, 0)));
        let mut output = [0_u8; 4];
        let result = progress.process(b"x", &mut output, LzmaAction::Finish, &mut decode);
        assert_eq!((result, output[0]), (Ok((0, 1)), 7));
        for output_len in [0, 4] {
            let output = &mut output[..output_len];
            let result = progress.process(b"x", output, LzmaAction::Finish, &mut decode);
            assert_eq!(result, Err(blocked.clone()));
        }
    }

    #[test]
    fn fields_are_collected_from_pieces() {
        let bytes: Vec<u8> = (0..12).collect();
        for piece_len in 1..=12 {
            let mut buffer = FieldBuffer::<12>::new();
            for _ in 0..2 {
                let mut taken = 0;
                loop {
                    let mut input = &bytes[taken..bytes.len().min(taken + piece_len)];
                    let len = input.len();
                    let field = buffer.fill(&mut input, 10).map(<[u8]>::to_vec);
                    taken += len - input.len();
                    if let Some(field) = field {
                        assert_eq!(field, bytes[..10]);
                        break;
                    }
                }
                assert_eq!(taken, 10);
            }
        }
    }
}
