//! The threads that code the blocks.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

use crate::error::{Error, Result};
use crate::xz::encoder::{BlockEnds, Encoder};
use crate::{LzmaAction, XzOptions};

use super::queue::{new_segment, FinishedBlock, Progress, Segments, Shared, SEGMENT_SIZE};

/// Lets a test wait, panic or make allocations fail in a worker before it codes a block. It gets the
/// number of the block.
#[cfg(test)]
pub(super) type BlockHook = Arc<dyn Fn(u64) + Send + Sync>;

/// Starts a worker that runs until the queue is stopped.
pub(super) fn spawn(
    shared: &Arc<Shared>,
    #[cfg(test)] hook: Option<BlockHook>,
) -> Result<JoinHandle<()>> {
    let shared = Arc::clone(shared);
    let run = move || {
        let mut worker = Worker {
            shared: &shared,
            encoder: None,
            buffer: Vec::new(),
            #[cfg(test)]
            hook,
        };
        // The worker is not used after a panic, and the lock of the queue is never held then.
        let result = catch_unwind(AssertUnwindSafe(|| worker.run()));
        if let Err(error) = result.unwrap_or(Err(Error::Thread)) {
            shared.fail(error);
        }
    };
    Builder::new()
        .name("xz-encoder".into())
        .spawn(run)
        .map_err(|_| Error::Thread)
}

struct Worker<'a> {
    shared: &'a Shared,
    /// The encoder of the last block. The next block uses it again if it can.
    encoder: Option<Encoder>,
    /// Output of one call of the encoder.
    buffer: Vec<u8>,
    #[cfg(test)]
    hook: Option<BlockHook>,
}

impl Worker<'_> {
    fn run(&mut self) -> Result<()> {
        self.buffer = new_segment(SEGMENT_SIZE)?;
        self.buffer.resize(SEGMENT_SIZE, 0);

        while let Some((number, options)) = self.shared.take_block() {
            #[cfg(test)]
            if let Some(hook) = &self.hook {
                hook(number);
            }
            let Some(finished) = self.code_block(number, &options)? else {
                break;
            };
            self.shared.finish_block(number, finished);
        }
        Ok(())
    }

    /// Returns `None` if the worker must exit.
    fn code_block(&mut self, number: u64, options: &XzOptions) -> Result<Option<FinishedBlock>> {
        let encoder = prepare_encoder(&mut self.encoder, options, self.shared)?;
        let start = encoder.coded_in();
        let mut coded = 0;
        let mut data = Segments::new();

        loop {
            let Some(input) = self.shared.take_input(number) else {
                return Ok(None);
            };
            let action = if input.is_last {
                LzmaAction::FullFlush
            } else {
                LzmaAction::Run
            };

            let mut rest = input.bytes.as_slice();
            loop {
                let result = encoder.process(rest, &mut self.buffer, action);
                // A stop makes the encoder fail, which is not an error to report.
                if self.shared.is_stopped() {
                    return Ok(None);
                }
                let (consumed, written) = result?;
                rest = &rest[consumed..];
                data.push(&self.buffer[..written])?;

                let now_coded = coded.max(encoder.coded_in() - start);
                self.shared.add_progress(Progress {
                    input: now_coded - coded,
                    output: written as u64,
                });
                coded = now_coded;
                if rest.is_empty() && (!input.is_last || encoder.is_flushed()) {
                    break;
                }
            }

            if input.is_last {
                let BlockEnds { header, index } = encoder.take_block_ends();
                self.shared.add_progress(Progress {
                    input: 0,
                    output: header.len() as u64,
                });
                data.push_front(header)?;
                return Ok(Some(FinishedBlock { data, index }));
            }
        }
    }
}

/// Returns an encoder with `options`, which is the old one if only small things change.
fn prepare_encoder<'a>(
    slot: &'a mut Option<Encoder>,
    options: &XzOptions,
    shared: &Shared,
) -> Result<&'a mut Encoder> {
    let old = slot.take().filter(|encoder| {
        options
            .lzma2()
            .differs_only_in_lc_lp_pb(encoder.options().lzma2())
    });
    let encoder = match old {
        Some(mut encoder) => {
            if encoder.options() != options {
                encoder.update_filters(options.lzma2().clone(), options.filters())?;
            }
            encoder
        }
        None => Encoder::for_single_blocks(options.clone(), shared.stop_flag())?,
    };
    Ok(slot.insert(encoder))
}
