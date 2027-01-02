//! The threads that decode the blocks.

use crate::coder::StepState;
use crate::error::{Error, Result};
use crate::xz::block::{BlockDecoder, DataDecoder};
use crate::xz::index::Record;
use crate::xz::threaded::queue::Progress;
#[cfg(test)]
use crate::xz::threaded::testing::BlockHook;

use super::blocks::{Job, OutputBuffer, Shared};

pub struct Worker<'a> {
    shared: &'a Shared,
    #[cfg(test)]
    hook: Option<BlockHook>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Shared, #[cfg(test)] hook: Option<BlockHook>) -> Self {
        Self {
            shared,
            #[cfg(test)]
            hook,
        }
    }

    /// Runs until the queue is stopped.
    pub fn run(self) -> Result<()> {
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
