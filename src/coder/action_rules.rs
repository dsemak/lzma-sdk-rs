//! Rules for the order of the calls and actions that an encoder accepts.

use crate::error::{Error, Result};
use crate::LzmaAction;

/// A flush that is not complete yet.
struct PendingFlush {
    action: LzmaAction,
    /// Number of input bytes that the last call has not used.
    input_left: usize,
}

/// Result of one call of `process`.
pub(crate) struct Call {
    pub(crate) consumed: usize,
    pub(crate) written: usize,
    /// Whether the call has completed a flush.
    pub(crate) is_flushed: bool,
    pub(crate) result: Result<()>,
}

/// What an encoder keeps between the calls of `process`, with the rules for these calls.
pub(crate) struct CallState {
    is_input_ended: bool,
    pending_flush: Option<PendingFlush>,
    /// Whether the last flush is complete and nothing follows it yet.
    is_flushed: bool,
    error: Option<Error>,
    total_in: u64,
    total_out: u64,
}

impl CallState {
    pub(crate) fn new() -> Self {
        Self {
            is_input_ended: false,
            pending_flush: None,
            is_flushed: false,
            error: None,
            total_in: 0,
            total_out: 0,
        }
    }

    /// Checks that `process` may be called with these arguments now. `check_flush` tells whether the
    /// encoder supports a flushing action.
    pub(crate) fn check_call(
        &self,
        input: &[u8],
        action: LzmaAction,
        check_flush: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if let Some(flush) = &self.pending_flush {
            if action != flush.action || input.len() != flush.input_left {
                return Err(Error::Param);
            }
            return Ok(());
        }
        if self.is_input_ended && (!input.is_empty() || action.is_flush()) {
            return Err(Error::Param);
        }
        if action.is_flush() {
            check_flush()?;
        }
        Ok(())
    }

    /// Checks that the options may change now, as far as this does not depend on the encoder.
    pub(crate) fn check_update(&self) -> Result<()> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.pending_flush.is_some() || self.is_input_ended {
            return Err(Error::Param);
        }
        Ok(())
    }

    /// Updates the state after a call with `input_len` bytes of input and returns what `process`
    /// returns, as long as the encoder is not stuck.
    pub(crate) fn end_call(
        &mut self,
        input_len: usize,
        action: LzmaAction,
        call: Call,
    ) -> Result<(usize, usize)> {
        let counts = (call.consumed, call.written);
        self.total_in += call.consumed as u64;
        self.total_out += call.written as u64;
        if call.consumed != 0 || action != LzmaAction::Run {
            self.is_flushed = call.is_flushed;
        }
        self.pending_flush = (action.is_flush() && !call.is_flushed).then(|| PendingFlush {
            action,
            input_left: input_len - call.consumed,
        });
        if let Err(error) = call.result {
            self.error = Some(error.clone());
            if counts == (0, 0) {
                return Err(error);
            }
        }
        Ok(counts)
    }

    pub(crate) fn end_input(&mut self) {
        self.is_input_ended = true;
    }

    pub(crate) fn is_input_ended(&self) -> bool {
        self.is_input_ended
    }

    pub(crate) fn has_pending_flush(&self) -> bool {
        self.pending_flush.is_some()
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.error.is_some()
    }

    pub(crate) fn is_flushed(&self) -> bool {
        self.is_flushed
    }

    pub(crate) fn total_in(&self) -> u64 {
        self.total_in
    }

    pub(crate) fn total_out(&self) -> u64 {
        self.total_out
    }
}
