//! Streaming encoder that codes its input chunk by chunk.
//!
//! The SDK encoder pulls its input through a callback and cannot stop in the middle of a chunk. So it
//! is called for one chunk at a time, and only when all input that the chunk may read is there.

use crate::error::{Error, Result};
use crate::LzmaAction;

use super::action_rules::{Call, CallState};
use super::lzma_enc::LzmaEnc;

/// Result of coding one chunk.
pub(crate) struct Chunk {
    /// Number of input bytes coded.
    pub(crate) coded: usize,
    /// Whether the whole stream is now in the output queue.
    pub(crate) is_last: bool,
}

/// Input that a [`ChunkCoder`] has accepted.
pub(crate) struct Taken {
    /// Number of bytes taken from the caller.
    pub(crate) consumed: usize,
    /// Number of bytes added to the input queue. The filters may keep some bytes for later.
    pub(crate) queued: usize,
}

/// Codes a stream chunk by chunk.
pub(crate) trait ChunkCoder {
    /// Largest number of queued bytes, counted from the last coded one, that a chunk may read.
    const MAX_INPUT: usize;

    /// Number of queued bytes that must be there to code the next chunk before the end of the input.
    /// It is not larger than [`Self::MAX_INPUT`], and 0 if the next chunk needs no more input.
    fn needed_input(&self) -> usize {
        Self::MAX_INPUT
    }

    /// Moves input through the filters to the input queue of `enc`, but not more than `max_size` bytes.
    fn take_input(&mut self, enc: &mut LzmaEnc, input: &[u8], max_size: usize) -> Result<Taken> {
        let count = input.len().min(max_size);
        Ok(Taken {
            consumed: count,
            queued: enc.push_input(&input[..count])?,
        })
    }

    /// Ends the input and returns the number of bytes that this adds to the input queue. May be called
    /// again.
    fn end_input(&mut self, enc: &mut LzmaEnc) -> Result<usize> {
        enc.end_input()
    }

    /// Checks that the coder supports `action`, which is one of the flushing actions.
    fn check_flush(&self, enc: &LzmaEnc, action: LzmaAction) -> Result<()>;

    /// Ends the input for the flush `action` and returns the number of bytes that this adds to the
    /// input queue. May be called again.
    fn flush_input(&mut self, enc: &mut LzmaEnc, _action: LzmaAction) -> Result<usize> {
        enc.flush_input();
        Ok(0)
    }

    /// Whether no chunk is left to code for a flush after [`Self::flush_input`].
    fn is_flushed(&self, available: usize) -> bool {
        available == 0
    }

    /// Codes the next chunk to the output queue of `enc`, which has no bytes for the caller.
    ///
    /// `available` is the number of queued bytes not coded yet. It is less than
    /// [`Self::needed_input`] only at the end of the input or during a flush.
    fn code(&mut self, enc: &mut LzmaEnc, available: usize) -> Result<Chunk>;
}

/// Streaming encoder on top of a [`ChunkCoder`].
pub(crate) struct ChunkEncoder<C> {
    enc: LzmaEnc,
    coder: C,
    /// Number of queued bytes not coded yet. The SDK may have read some of them.
    available: usize,
    /// Whether the whole stream is in the output queue.
    is_coded: bool,
    calls: CallState,
}

impl<C: ChunkCoder> ChunkEncoder<C> {
    pub(crate) fn new(enc: LzmaEnc, coder: C) -> Self {
        Self {
            enc,
            coder,
            available: 0,
            is_coded: false,
            calls: CallState::new(),
        }
    }

    /// Puts bytes before the encoded data.
    pub(crate) fn push_header(&mut self, header: &[u8]) -> Result<()> {
        self.enc.output().push(header)
    }

    pub(crate) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.calls
            .check_call(input, action, || self.coder.check_flush(&self.enc, action))?;

        let mut consumed = 0;
        let mut written = 0;
        let mut is_flushed = false;
        let result = loop {
            match self.take_input(&input[consumed..]) {
                Ok(taken) => consumed += taken,
                Err(error) => break Err(error),
            }
            let is_flushing = action.is_flush() && consumed == input.len();
            if action.is_finish() && consumed == input.len() {
                self.calls.end_input();
                match self.coder.end_input(&mut self.enc) {
                    Ok(queued) => self.available += queued,
                    Err(error) => break Err(error),
                }
            } else if is_flushing {
                match self.coder.flush_input(&mut self.enc, action) {
                    Ok(queued) => self.available += queued,
                    Err(error) => break Err(error),
                }
            }

            written += self.enc.output().drain(&mut output[written..]);

            let is_ready = self.calls.is_input_ended()
                || is_flushing
                || self.available >= self.coder.needed_input();
            if self.enc.has_output() || self.is_coded || !is_ready {
                break Ok(());
            }
            if is_flushing && self.coder.is_flushed(self.available) {
                self.enc.resume_input();
                is_flushed = true;
                break Ok(());
            }
            if let Err(error) = self.code_chunk() {
                break Err(error);
            }
        };

        if result.is_err() {
            self.enc.input().clear();
            self.enc.output().clear();
        }
        let call = Call {
            consumed,
            written,
            is_flushed,
            result,
        };
        let counts = self.calls.end_call(input.len(), action, call)?;
        let is_unfinished = action.is_finish() && !self.is_finished();
        if counts == (0, 0) && (is_unfinished || self.calls.has_pending_flush()) {
            return Err(Error::OutputEof);
        }
        Ok(counts)
    }

    /// Checks that the options may change now, as far as this does not depend on the coder.
    pub(crate) fn check_update(&self) -> Result<()> {
        self.calls.check_update()
    }

    /// Returns the coder and its SDK encoder to change their options.
    pub(crate) fn parts(&mut self) -> (&mut LzmaEnc, &mut C) {
        (&mut self.enc, &mut self.coder)
    }

    /// Replaces the SDK encoder and its filters. All input must be coded. The caller still gets the
    /// output of the old encoder.
    pub(crate) fn replace_enc(&mut self, mut enc: LzmaEnc) {
        debug_assert_eq!(self.available, 0);
        enc.take_over(&mut self.enc);
        self.enc = enc;
    }

    /// Accepts as much of `input` as the next chunk may need and returns the number of bytes.
    fn take_input(&mut self, input: &[u8]) -> Result<usize> {
        // The last bytes from the filters can exceed the limit.
        let max_size = C::MAX_INPUT.saturating_sub(self.available);
        let taken = self.coder.take_input(&mut self.enc, input, max_size)?;
        self.available += taken.queued;
        Ok(taken.consumed)
    }

    fn code_chunk(&mut self) -> Result<()> {
        let chunk = self.coder.code(&mut self.enc, self.available)?;
        self.available = self.available.checked_sub(chunk.coded).ok_or(Error::Fail)?;
        self.is_coded = chunk.is_last;
        if self.is_coded {
            self.enc.input().clear();
        }
        Ok(())
    }

    pub(crate) fn is_finished(&self) -> bool {
        !self.calls.has_failed() && self.is_coded && !self.enc.has_output()
    }

    pub(crate) fn is_flushed(&self) -> bool {
        self.calls.is_flushed()
    }

    pub(crate) fn total_in(&self) -> u64 {
        self.calls.total_in()
    }

    pub(crate) fn total_out(&self) -> u64 {
        self.calls.total_out()
    }

    /// Returns the number of input bytes that are taken but not coded yet.
    pub(crate) fn queued_input(&self) -> usize {
        self.available
    }
}

#[cfg(test)]
impl<C: ChunkCoder> ChunkEncoder<C> {
    /// Makes the encoder code a chunk after `count` more bytes, before all of its input is there.
    pub(crate) fn code_too_early_after(&mut self, count: usize) {
        self.available = self.coder.needed_input() - count;
    }

    /// Makes every write to the output queue fail, or work again.
    pub(crate) fn set_output_fails(&mut self, fails: bool) {
        self.enc.output().fails = fails;
    }

    pub(crate) fn coder(&mut self) -> &mut C {
        &mut self.coder
    }

    /// Returns the memory used by the queues.
    pub(crate) fn queued_memory(&mut self) -> usize {
        self.enc.input().capacity() + self.enc.output().capacity()
    }
}
