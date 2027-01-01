//! Streaming `XZ` encoder.
//!
//! The SDK only codes the `LZMA2` data. Everything around it is written here, because `Xz_Encode`
//! needs all of its input in one call.

#[cfg(test)]
mod tests;

use std::fmt;
use std::mem;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::coder::{self, fmt_coder, Chunk, ChunkCoder, ChunkEncoder, FilterCoder, LzmaEnc, Taken};
use crate::error::{invalid_option, Error, Result};
use crate::lzma2::{check_only_lc_lp_pb_differ, encoder_memory, Lzma2ChunkCoder};
use crate::{Filter, Lzma2Options, Lzma2Property, LzmaAction, XzOptions};

use super::block_check::BlockCheck;
use super::format::{padding_size, MAX_BLOCK_HEADER_SIZE};
use super::header::{block_header, stream_header, BlockSizes, FilterFlags};
use super::index::Index;
use super::Check;

/// Returns the largest number of bytes that a chunk reads with blocks of `block_size` bytes.
fn max_chunk_input(block_size: u64) -> u64 {
    block_size.min(XzChunkCoder::MAX_INPUT as u64)
}

/// Returns the largest number of bytes that the input queue needs for blocks of `block_size` bytes.
pub(super) fn max_queued_input(block_size: u64) -> u64 {
    coder::max_queued_input(max_chunk_input(block_size))
}

/// Returns the largest size of a block with `block_size` bytes of input.
pub(super) fn max_encoded_block(options: &XzOptions, block_size: u64) -> u64 {
    // Data that does not compress grows by 3 bytes for a chunk. No chunk but the last ones is smaller
    // than 32 KiB, unless the LZMA2 blocks are.
    let growth = (block_size >> 12) + 1024;
    block_size
        .saturating_add(growth)
        .saturating_add(small_blocks_growth(options, block_size))
}

/// Returns the growth of a block whose LZMA2 blocks are smaller than a usual chunk. Each of them needs
/// a chunk of its own.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
fn small_blocks_growth(options: &XzOptions, block_size: u64) -> u64 {
    match options.lzma2().block_size() {
        Some(size) if (1..1 << 15).contains(&size) => block_size.div_ceil(size).saturating_mul(3),
        _ => 0,
    }
}

/// These versions do not split the stream into LZMA2 blocks.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
fn small_blocks_growth(_options: &XzOptions, _block_size: u64) -> u64 {
    0
}

/// Returns the most memory that [`Encoder`] uses with `options`, without the index.
pub(super) fn memory_usage(options: &XzOptions) -> Result<u64> {
    let props = options.to_encoder_props()?;
    let memory = encoder_memory(props.lzma2) + max_queued_input(props.block_size);
    if !props.has_sizes_in_header {
        return Ok(memory);
    }
    // The output queue doubles its size when it is full, and needs the old memory until then.
    let held_block = max_encoded_block(options, props.block_size).saturating_mul(3);
    Ok(memory.saturating_add(held_block))
}

/// The block that is being written.
struct Block {
    check: BlockCheck,
    /// Size of the header, once it was written.
    header_size: Option<u64>,
    /// Number of input bytes taken and number of LZMA2 bytes written.
    sizes: BlockSizes,
    is_input_ended: bool,
}

/// How the header of a block is written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderMode {
    /// Before the data, without the sizes.
    WithoutSizes,
    /// Before the data, with the sizes. The output waits until the block is complete.
    WithSizes,
    /// With the sizes to [`XzChunkCoder::header`] and not to the output, which does not wait.
    Separate,
}

/// What the output of an encoder from [`Encoder::for_single_blocks`] does not have.
pub(super) struct BlockEnds {
    /// Header that goes before the output.
    pub(super) header: Vec<u8>,
    /// Index with only this block.
    pub(super) index: Index,
}

/// Codes a stream like `XzEnc_Encode` in `XzEnc.c`.
struct XzChunkCoder {
    lzma2: Lzma2ChunkCoder,
    /// Property byte of the LZMA2 data, which holds the dictionary size.
    property: Lzma2Property,
    check: Check,
    filter_flags: FilterFlags,
    /// Number of input bytes in a block, or `u64::MAX` if the stream is one block.
    block_size: u64,
    header_mode: HeaderMode,
    /// Header of the last block with [`HeaderMode::Separate`].
    header: Vec<u8>,
    /// `None` between blocks. A block starts with its first input byte, so no block is empty.
    block: Option<Block>,
    index: Index,
}

impl XzChunkCoder {
    fn start_block(&mut self, enc: &mut LzmaEnc) {
        self.lzma2.restart();
        enc.restart_input();
        self.block = Some(Block {
            check: BlockCheck::new(self.check),
            header_size: None,
            sizes: BlockSizes {
                compressed: 0,
                uncompressed: 0,
            },
            is_input_ended: false,
        });
    }

    /// Ends the input of the current block, if there is one, and returns the number of bytes that this
    /// adds to the input queue.
    fn end_block_input(&mut self, enc: &mut LzmaEnc) -> Result<usize> {
        let Some(block) = &mut self.block else {
            return Ok(0);
        };
        if block.is_input_ended {
            return Ok(0);
        }

        block.is_input_ended = true;
        enc.end_input()
    }

    /// Writes what follows the LZMA2 data of `block` and adds the block to the index.
    fn finish_block(&mut self, enc: &mut LzmaEnc, block: Block) -> Result<()> {
        let output = enc.output();
        output.push(&[0; 3][..padding_size(block.sizes.compressed)])?;
        let check_size = block.check.write(output)?;

        let header_size = match block.header_size {
            Some(header_size) => header_size,
            None => {
                let header = block_header(&self.filter_flags, Some(block.sizes));
                let header_size = header.len() as u64;
                if self.header_mode == HeaderMode::Separate {
                    self.header = header;
                } else {
                    output.release(&header);
                }
                header_size
            }
        };
        let unpadded_size = header_size + block.sizes.compressed + check_size;
        self.index.push(unpadded_size, block.sizes.uncompressed)
    }
}

impl ChunkCoder for XzChunkCoder {
    const MAX_INPUT: usize = Lzma2ChunkCoder::MAX_INPUT;

    fn needed_input(&self) -> usize {
        match &self.block {
            Some(block) if block.is_input_ended => 0,
            Some(_) => self.lzma2.needed_input(),
            None => 1,
        }
    }

    fn take_input(&mut self, enc: &mut LzmaEnc, input: &[u8], max_size: usize) -> Result<Taken> {
        let mut taken = Taken {
            consumed: 0,
            queued: 0,
        };
        if input.is_empty() {
            return Ok(taken);
        }
        if self.block.is_none() {
            self.start_block(enc);
        }
        let Some(block) = self.block.as_mut().filter(|block| !block.is_input_ended) else {
            return Ok(taken);
        };

        let stream_left = self.index.uncompressed_left() - block.sizes.uncompressed;
        if stream_left == 0 {
            return Err(Error::SizeOverflow);
        }
        let left = stream_left.min(self.block_size - block.sizes.uncompressed);
        let count = input
            .len()
            .min(max_size)
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let input = &input[..count];

        block.check.update(input);
        block.sizes.uncompressed += count as u64;
        let is_full = block.sizes.uncompressed == self.block_size;
        taken.consumed = count;
        taken.queued = enc.push_input(input)?;
        if is_full {
            taken.queued += self.end_block_input(enc)?;
        }
        Ok(taken)
    }

    fn end_input(&mut self, enc: &mut LzmaEnc) -> Result<usize> {
        self.end_block_input(enc)
    }

    fn check_flush(&self, enc: &LzmaEnc, action: LzmaAction) -> Result<()> {
        if action != LzmaAction::SyncFlush {
            return Ok(());
        }
        if self.header_mode != HeaderMode::WithoutSizes {
            return Err(Error::UnsupportedFeature(
                "a sync flush does not work with sizes in the block headers".into(),
            ));
        }
        self.lzma2.check_flush(enc, action)
    }

    fn flush_input(&mut self, enc: &mut LzmaEnc, action: LzmaAction) -> Result<usize> {
        if action != LzmaAction::SyncFlush {
            return self.end_block_input(enc);
        }
        // A full block ends anyway.
        if self
            .block
            .as_ref()
            .is_some_and(|block| !block.is_input_ended)
        {
            enc.flush_input();
        }
        Ok(0)
    }

    fn is_flushed(&self, available: usize) -> bool {
        match &self.block {
            Some(block) => !block.is_input_ended && available == 0,
            None => true,
        }
    }

    fn code(&mut self, enc: &mut LzmaEnc, available: usize) -> Result<Chunk> {
        let Some(mut block) = self.block.take() else {
            self.index.write(self.check, enc.output())?;
            return Ok(Chunk {
                coded: 0,
                is_last: true,
            });
        };

        if block.sizes.compressed == 0 {
            match self.header_mode {
                HeaderMode::WithoutSizes => {
                    let header = block_header(&self.filter_flags, None);
                    enc.output().push(&header)?;
                    block.header_size = Some(header.len() as u64);
                }
                HeaderMode::WithSizes => enc.output().hold(MAX_BLOCK_HEADER_SIZE)?,
                HeaderMode::Separate => {}
            }
        }

        let old_len = enc.output().len();
        let mut chunk = self.lzma2.code(enc, available)?;
        block.sizes.compressed += (enc.output().len() - old_len) as u64;
        if chunk.is_last {
            self.finish_block(enc, block)?;
            chunk.is_last = false;
        } else {
            self.block = Some(block);
        }
        Ok(chunk)
    }
}

/// Streaming `XZ` encoder.
///
/// It writes output while input arrives. Its memory use depends on the options, mostly on the
/// dictionary size, but not on the size of the input. There are two exceptions: the index takes a few
/// bytes for every block, and with sizes in the block headers each compressed block stays in memory
/// until it is complete.
///
/// The encoder uses one thread. [`ThreadedEncoder`](crate::ThreadedEncoder) uses several.
///
/// Input that ends exactly at the end of a block does not add an empty block. Empty input gives a
/// stream without blocks.
pub struct Encoder {
    inner: ChunkEncoder<XzChunkCoder>,
    /// The current options. The block size is the resolved one.
    options: XzOptions,
}

impl Encoder {
    /// Creates an `XZ` encoder and allocates its memory.
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use for the encoder. Thread options do not change the output,
    ///   because the SDK is built in single-thread mode.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::InvalidOption`] if there are more than three filters, or if a delta distance or a start
    /// offset is not valid, [`Error::Param`] if the SDK does not accept the options, for example if
    /// `lc` and `lp` together are more than 4, or [`Error::Mem`] if there is not enough memory.
    pub fn new(options: XzOptions) -> Result<Self> {
        let mut encoder = Self::without_stream_header(options)?;
        let header = stream_header(encoder.options.check());
        encoder.inner.push_header(&header)?;
        Ok(encoder)
    }

    /// Creates an encoder for blocks that other threads put together to a stream.
    ///
    /// Its output has no stream header and no block headers. After each complete full flush
    /// [`Self::take_block_ends`] returns the rest of the block. When `stop` is set, the encoder fails
    /// with [`Error::Progress`] soon, even in the middle of a chunk.
    pub(super) fn for_single_blocks(options: XzOptions, stop: Arc<AtomicBool>) -> Result<Self> {
        let mut encoder = Self::without_stream_header(options)?;
        let (enc, coder) = encoder.inner.parts();
        coder.header_mode = HeaderMode::Separate;
        enc.set_stop_flag(stop);
        Ok(encoder)
    }

    fn without_stream_header(options: XzOptions) -> Result<Self> {
        let props = options.to_encoder_props()?;
        let filters = FilterCoder::encoder(&props.filters)?;
        let (mut enc, lzma2, property) = Lzma2ChunkCoder::create(props.lzma2, filters)?;
        enc.reserve_input(max_chunk_input(props.block_size))?;
        let coder = XzChunkCoder {
            lzma2,
            property,
            check: props.check,
            filter_flags: FilterFlags::new(&props.filters, property),
            block_size: props.block_size,
            header_mode: if props.has_sizes_in_header {
                HeaderMode::WithSizes
            } else {
                HeaderMode::WithoutSizes
            },
            header: Vec::new(),
            block: None,
            index: Index::new(),
        };
        Ok(Self {
            inner: ChunkEncoder::new(enc, coder),
            options: options.with_block_size(props.block_size),
        })
    }

    /// Returns the parts of the last block that are not in the output.
    pub(super) fn take_block_ends(&mut self) -> BlockEnds {
        let (_, coder) = self.inner.parts();
        BlockEnds {
            header: mem::take(&mut coder.header),
            index: mem::replace(&mut coder.index, Index::new()),
        }
    }

    /// Returns the number of input bytes coded so far. It can be a few bytes too large, because it
    /// does not know what the filters keep for later.
    pub(super) fn coded_in(&self) -> u64 {
        self.total_in()
            .saturating_sub(self.inner.queued_input() as u64)
    }

    pub(super) fn options(&self) -> &XzOptions {
        &self.options
    }

    /// Returns the memory used by the queues.
    #[cfg(test)]
    pub(super) fn queued_memory(&mut self) -> usize {
        self.inner.queued_memory()
    }

    /// Processes the next chunk of input and writes encoded bytes into `output`.
    ///
    /// The encoder collects input until it has enough for the next chunk, so a call may write nothing.
    /// A call may also use only a part of the input, or none of it if `output` is full: repeat the
    /// call with the rest. The encoded bytes do not depend on how the input is split.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`. After that a call without input returns `Ok((0, 0))`.
    ///
    /// The flushing actions end like [`LzmaAction::Finish`](crate::LzmaAction::Finish), but the stream
    /// goes on: repeat the call with the same action and the input that is left until
    /// [`Self::is_flushed`] returns `true`. A flush with nothing to write is complete at once.
    /// [`LzmaAction::FullFlush`](crate::LzmaAction::FullFlush) and
    /// [`LzmaAction::FullBarrier`](crate::LzmaAction::FullBarrier) end the current block, and the block
    /// size counts from the start of the next one.
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`](crate::Error::Param) if input or a flush follows after
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) has taken all input, or if a flush is not
    /// complete and a call has another action or not the input that is left. Returns
    /// [`Error::OutputEof`](crate::Error::OutputEof) if a call with any action but
    /// [`LzmaAction::Run`](crate::LzmaAction::Run) can neither consume input nor write output,
    /// because `output` is empty and there is more to write. The flush or the end of the stream has
    /// started then: repeat the call with the same action and with room in `output`. Returns
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) for
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush) with a branch filter, or with sizes in
    /// the block headers, because such a block is written only when it is complete. `Param` and
    /// `UnsupportedFeature` do not change the encoder.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error. If a
    /// call uses input or writes output before it finds the error, it returns `Ok` with the counts,
    /// and the next call returns the error. [`Error::SizeOverflow`] means that the stream would be
    /// larger than the format allows.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once the encoded stream has been fully drained.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Sets the `LZMA2` options and the filters for the input that follows.
    ///
    /// Everything may change while no block is open: before the first input, after a complete
    /// [`LzmaAction::FullFlush`](crate::LzmaAction::FullFlush) or
    /// [`LzmaAction::FullBarrier`](crate::LzmaAction::FullBarrier), and when the input so far ends
    /// exactly at the end of a block and that block has been coded. After a complete
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush) only `lc`, `lp` and `pb` may change.
    /// The call must come before more input. The check and the block size of the stream stay the same.
    ///
    /// A full block is coded only when `output` has room, and until then the call returns
    /// [`Error::Param`]. To be sure, repeat [`Self::process`] with
    /// [`LzmaAction::Run`](crate::LzmaAction::Run) and no input until it writes nothing, or use
    /// [`LzmaAction::FullFlush`](crate::LzmaAction::FullFlush).
    ///
    /// If more than `lc`, `lp` and `pb` changes in `lzma2`, the call needs memory for a second encoder
    /// until it returns.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] at any other time, [`Error::InvalidOption`] if an option is different
    /// that cannot change in the middle of a block, or the errors of [`Self::new`]. After an error the
    /// encoder goes on with the old options and filters.
    pub fn update_filters(&mut self, lzma2: Lzma2Options, filters: &[Filter]) -> Result<()> {
        self.inner.check_update()?;
        let options = self
            .options
            .clone()
            .with_lzma2_options(lzma2)
            .with_filters(filters);
        let is_flushed = self.is_flushed();
        let (enc, coder) = self.inner.parts();

        if coder.block.is_some() {
            if !is_flushed {
                return Err(Error::Param);
            }
            check_only_lc_lp_pb_differ(self.options.lzma2(), options.lzma2())?;
            if options.filters() != self.options.filters() {
                return Err(invalid_option(
                    "filters".into(),
                    "the filters cannot change in the middle of a block".into(),
                ));
            }
            coder.lzma2.set_lc_lp_pb(enc, options.lzma2().lzma())?;
        } else {
            let props = options.to_encoder_props()?;
            let chain = FilterCoder::encoder(&props.filters)?;
            if options
                .lzma2()
                .differs_only_in_lc_lp_pb(self.options.lzma2())
            {
                coder.lzma2.set_lc_lp_pb(enc, options.lzma2().lzma())?;
                enc.set_filters(chain);
                coder.filter_flags = FilterFlags::new(&props.filters, coder.property);
            } else {
                let (mut enc, lzma2, property) = Lzma2ChunkCoder::create(props.lzma2, chain)?;
                enc.reserve_input(max_chunk_input(props.block_size))?;
                coder.lzma2 = lzma2;
                coder.property = property;
                coder.filter_flags = FilterFlags::new(&props.filters, property);
                self.inner.replace_enc(enc);
            }
        }
        self.options = options;
        Ok(())
    }

    /// Returns `true` once the last flushing action is complete and all of its output is written.
    ///
    /// It stays `true` until the next call that takes input or finishes the stream.
    pub fn is_flushed(&self) -> bool {
        self.inner.is_flushed()
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`].
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Encoder", totals, self.is_finished())
    }
}
