//! The threads that decode the blocks.

use std::mem;

use crate::decode::StepState;
use crate::error::{Error, Result};
use crate::xz::block::{BlockDecoder, DataDecoder};
use crate::xz::index::Record;
use crate::xz::threaded::queue::Progress;
use crate::xz::threaded::segments::{new_segment, Segments, SEGMENT_SIZE};
#[cfg(test)]
use crate::xz::threaded::testing::BlockHook;

use super::blocks::{Job, Shared};

/// Output that the worker has not given to the caller yet.
///
/// It never goes over a multiple of the segment size in the block. So what is added after a part of a
/// segment fits in that segment, and only a few segments are not full.
pub(super) struct OutputBuffer {
    buffer: Vec<u8>,
    /// Number of bytes in `buffer` that are decoded.
    len: usize,
    /// Number of bytes decoded in the block.
    total: u64,
    /// Number of bytes that follow if the size in the header is right.
    left: u64,
}

impl OutputBuffer {
    fn new(size: u64) -> Self {
        Self {
            buffer: Vec::new(),
            len: 0,
            total: 0,
            left: size,
        }
    }

    /// Returns the part to decode into. It is empty if the buffer is full or the block is complete.
    fn room(&mut self) -> Result<&mut [u8]> {
        let left = usize::try_from(self.left).unwrap_or(usize::MAX);
        if self.buffer.is_empty() && left != 0 {
            let size = left.min(SEGMENT_SIZE);
            self.buffer = new_segment(size)?;
            self.buffer.resize(size, 0);
        }
        let segment_left = SEGMENT_SIZE - (self.total % SEGMENT_SIZE as u64) as usize;
        let is_segment_full = self.len != 0 && segment_left == SEGMENT_SIZE;
        let room = &mut self.buffer[self.len..];
        let len = if is_segment_full {
            0
        } else {
            room.len().min(segment_left).min(left)
        };
        Ok(&mut room[..len])
    }

    fn add(&mut self, len: usize) {
        self.len += len;
        self.total += len as u64;
        self.left -= len as u64;
    }

    /// Moves the output to `segments` and returns its size.
    pub(super) fn move_to(&mut self, segments: &mut Segments) -> Result<u64> {
        let len = mem::take(&mut self.len);
        if len != 0 {
            segments.push_buffer(&mut self.buffer, len)?;
        }
        Ok(len as u64)
    }
}

pub(super) struct Worker<'a> {
    pub(super) shared: &'a Shared,
    #[cfg(test)]
    pub(super) hook: Option<BlockHook>,
}

impl Worker<'_> {
    /// Runs until the queue is stopped.
    pub(super) fn run(self) -> Result<()> {
        while let Some((number, job)) = self.shared.take_job() {
            #[cfg(test)]
            if let Some(hook) = &self.hook {
                hook(number);
            }
            let Some(job) = job else {
                continue;
            };
            let mut output = OutputBuffer::new(job.header.uncompressed_size().unwrap_or(0));
            if let Some(result) = self.decode_block(number, job, &mut output).transpose() {
                self.shared.end_block(number, output, result);
            }
        }
        Ok(())
    }

    /// Returns `None` if the block is not wanted any more.
    fn decode_block(
        &self,
        number: u64,
        job: Job,
        output: &mut OutputBuffer,
    ) -> Result<Option<(Record, DataDecoder)>> {
        let mut data = job.data;
        let mut block = BlockDecoder::new(&job.header, job.ignore_check, &mut data)?;
        loop {
            let input = self
                .shared
                .take_input(number, |block| block.add_output(output))?;
            let Some(input) = input else {
                return Ok(None);
            };
            let mut rest = input.bytes.as_slice();
            loop {
                let step = block.decode(&mut data, rest, output.room()?);
                rest = &rest[step.consumed..];
                output.add(step.written);
                // The caller must not get output that is not counted yet.
                self.shared.add_progress(Progress {
                    input: step.consumed as u64,
                    output: step.written as u64,
                });
                match step.state {
                    StepState::Finished if rest.is_empty() && input.is_last => {
                        return Ok(Some((block.record(), data)));
                    }
                    StepState::InProgress if rest.is_empty() && !input.is_last => break,
                    StepState::OutputFull => {}
                    // The next call goes on with the output that is left.
                    StepState::FailedWithOutput(_) => rest = &[],
                    StepState::Failed(error) => return Err(error),
                    // The block does not end where its header says.
                    _ => return Err(Error::Data),
                }
                if !self.shared.add_output(number, output)? {
                    return Ok(None);
                }
            }
        }
    }
}
