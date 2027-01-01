//! [`Lzma2ChunkCoder`], which writes the chunks of `LZMA2` data, and the memory that it needs.
//!
//! The SDK can only write a whole stream in one call, so the format of the chunks is here.

use std::slice;

use crate::coder::{self, Chunk, ChunkCoder, FilterCoder, LzmaEnc, LOOKAHEAD};
use crate::error::{Error, Result};
use crate::sdk::alloc;
use crate::{Lzma2Property, LzmaAction, LzmaOptions};

use super::sdk_encoder::{normalize, EncoderHandle};
use super::MAX_LC_LP;

/// Largest number of input bytes in a chunk.
const MAX_CHUNK_SIZE: usize = 1 << 21;

/// Largest number of bytes in a chunk without compression.
const MAX_COPY_SIZE: usize = 1 << 16;

/// Largest number of encoded bytes in a chunk.
const MAX_PACKED_SIZE: usize = 1 << 16;

/// Size of the buffer that `Lzma2Enc.c` uses for a chunk with its header.
const CHUNK_BUFFER_SIZE: usize = MAX_PACKED_SIZE + 16;

/// Largest number of input bytes that one chunk may read.
///
/// `LzmaEnc_CodeOneBlock` ends a chunk `kNumOpts + 300` bytes before the limit. That is more than the
/// `kNumOpts + 273` bytes that the optimizer may go on after this check, so the match finder never
/// moves past the limit. In the fast mode the match finder can stay ahead of the encoder, and then
/// the check that `build.rs` adds ends the chunk before a match could cross the limit.
const MAX_CHUNK_INPUT: usize = MAX_CHUNK_SIZE + LOOKAHEAD;

/// Returns the most memory that an encoder uses with `props`, without the input queue.
pub(crate) fn encoder_memory(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> u64 {
    normalize(&mut props);
    coder::encoder_memory(&props.lzmaProps, MAX_CHUNK_SIZE as u64)
}

/// How the SDK encoder has got ready for a flush.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlushState {
    /// The input goes on.
    Off,
    /// The input ends in a flush.
    Flushing,
    /// All input up to the flush is coded.
    Flushed,
}

/// Codes `LZMA2` chunks like `Lzma2EncInt_EncodeSubblock` and `Lzma2Enc_EncodeMt1` in `Lzma2Enc.c`.
pub(crate) struct Lzma2ChunkCoder {
    /// First byte of the LZMA properties, which holds `lc`, `lp` and `pb`.
    lzma_props: u8,
    /// Size of a block, or `u64::MAX` if the stream is one block.
    block_size: u64,
    /// Number of bytes left in the current block.
    block_left: u64,
    /// Whether the SDK has started the current block.
    is_block_started: bool,
    /// Whether the current block has no chunk yet.
    is_first_chunk: bool,
    /// Whether the next compressed chunk must reset the state and set the properties.
    needs_reset: bool,
    flush: FlushState,
    /// Output of the SDK for one chunk.
    packed: Vec<u8>,
}

impl Lzma2ChunkCoder {
    /// Creates a coder with its SDK encoder, and returns the property byte that a decoder needs.
    pub(crate) fn create(
        mut props: lzma_sdk_c_sys::CLzma2EncProps,
        filters: FilterCoder,
    ) -> Result<(LzmaEnc, Self, Lzma2Property)> {
        let property = EncoderHandle::new(&props)?.property();

        normalize(&mut props);
        // SDK 9.20 and 16.04 split the stream into blocks only with several threads.
        #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
        let block_size = u64::MAX;
        // Without threads the SDK turns the automatic size into one block, which is `u64::MAX`.
        #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
        let block_size = props.blockSize;

        let mut enc = LzmaEnc::new(&props.lzmaProps, filters)?;
        let coder = Self::new(&mut enc, block_size)?;
        Ok((enc, coder, property))
    }

    /// Makes the next chunk start a new stream. The input queue must be empty.
    pub(crate) fn restart(&mut self) {
        self.block_left = self.block_size;
        self.is_block_started = false;
    }

    fn new(enc: &mut LzmaEnc, block_size: u64) -> Result<Self> {
        let mut packed = Vec::new();
        packed
            .try_reserve_exact(CHUNK_BUFFER_SIZE)
            .map_err(|_| Error::Mem)?;
        packed.resize(CHUNK_BUFFER_SIZE, 0);

        let mut coder = Self {
            lzma_props: enc.properties()?[0],
            block_size,
            block_left: block_size,
            is_block_started: false,
            is_first_chunk: true,
            needs_reset: true,
            flush: FlushState::Off,
            packed,
        };
        coder.start_block(enc)?;
        Ok(coder)
    }

    fn start_block(&mut self, enc: &mut LzmaEnc) -> Result<()> {
        enc.input().set_limit(self.block_size);

        // The size changes the hash size of the match finder. `Lzma2Enc.c` sets it for blocks even if
        // the size of the stream is not known, and casts it to `size_t`.
        #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
        if self.block_size != u64::MAX {
            // SAFETY: The encoder is live.
            unsafe {
                lzma_sdk_c_sys::LzmaEnc_SetDataSize(enc.handle(), self.block_size as usize as u64);
            }
        }

        // SAFETY: The encoder has its properties, and its input stream lives as long as it does.
        enc.check(unsafe {
            lzma_sdk_c_sys::LzmaEnc_PrepareForLzma2(
                enc.handle(),
                enc.in_stream(),
                MAX_CHUNK_SIZE as u32,
                alloc(),
                alloc(),
            )
        })?;

        self.block_left = self.block_size;
        self.is_block_started = true;
        self.is_first_chunk = true;
        self.needs_reset = true;
        self.flush = FlushState::Off;
        Ok(())
    }

    /// Changes `lc`, `lp` and `pb` for the chunks that follow. All input must be coded. After an error
    /// the old values stay.
    pub(crate) fn set_lc_lp_pb(&mut self, enc: &mut LzmaEnc, options: &LzmaOptions) -> Result<()> {
        let [lc, lp, pb] = [options.lc().get(), options.lp().get(), options.pb().get()];
        if lc + lp > MAX_LC_LP {
            return Err(Error::Param);
        }
        let lzma_props = ((pb * 5 + lp) * 9 + lc) as u8;
        if lzma_props == self.lzma_props {
            return Ok(());
        }

        // SAFETY: `Self::new` has started a block, all input is coded, and the types of the options
        // and the check above limit the values.
        enc.check(unsafe {
            lzma_sdk_c_sys::LzmaEncFlush_SetLcLpPb(enc.handle(), lc, lp, pb, alloc())
        })?;
        self.lzma_props = lzma_props;
        self.needs_reset = true;
        Ok(())
    }

    /// Gets the SDK encoder ready for a chunk of the current block, before or after a flush.
    fn prepare_flush(&mut self, enc: &LzmaEnc, available: usize) {
        // If the block ends here too, nothing follows that the flush has to prepare for.
        let is_flushing = enc.is_flushing() && (available as u64) < self.block_left;
        match self.flush {
            FlushState::Off if is_flushing => {
                // SAFETY: The block is started. Its input has not ended before, or the state would be
                // `Flushed`.
                unsafe { lzma_sdk_c_sys::LzmaEncFlush_Begin(enc.handle()) };
            }
            FlushState::Flushed => {
                // SAFETY: The state shows that `LzmaEncFlush_Begin` was called for this block and that
                // all input up to the flush is coded.
                unsafe {
                    lzma_sdk_c_sys::LzmaEncFlush_Resume(enc.handle(), is_flushing.into());
                }
            }
            FlushState::Off | FlushState::Flushing => return,
        }
        self.flush = if is_flushing {
            FlushState::Flushing
        } else {
            FlushState::Off
        };
    }

    /// Writes the last `size` bytes of input that the SDK has coded as chunks without compression.
    fn write_copy_chunks(&mut self, enc: &mut LzmaEnc, size: usize) -> Result<()> {
        // SAFETY: The SDK has just coded `size` bytes. It keeps at least `MAX_CHUNK_SIZE` bytes before
        // the current position, and `size` is not larger. No SDK call that moves them runs while
        // `data` is used.
        let data = unsafe {
            let end = lzma_sdk_c_sys::LzmaEnc_GetCurBuf(enc.handle());
            slice::from_raw_parts(end.sub(size), size)
        };

        for part in data.chunks(MAX_COPY_SIZE) {
            let control = if self.is_first_chunk { 1 } else { 2 };
            let [high, low] = ((part.len() - 1) as u16).to_be_bytes();
            enc.output().push(&[control, high, low])?;
            enc.output().push(part)?;
            self.is_first_chunk = false;
        }

        // SAFETY: The state was saved before the chunk was coded.
        unsafe { lzma_sdk_c_sys::LzmaEnc_RestoreState(enc.handle()) };
        Ok(())
    }

    /// Writes a compressed chunk with `size` bytes of input and `packed_size` bytes in `packed`.
    fn write_lzma_chunk(
        &mut self,
        enc: &mut LzmaEnc,
        size: usize,
        packed_size: usize,
    ) -> Result<()> {
        let mode = match (self.is_first_chunk, self.needs_reset) {
            (true, _) => 3,
            (false, true) => 2,
            (false, false) => 0,
        };
        let [_, size_high, size_middle, size_low] = ((size - 1) as u32).to_be_bytes();
        let [packed_high, packed_low] = ((packed_size - 1) as u16).to_be_bytes();
        enc.output().push(&[
            0x80 | (mode << 5) | size_high,
            size_middle,
            size_low,
            packed_high,
            packed_low,
        ])?;
        if self.needs_reset {
            enc.output().push(&[self.lzma_props])?;
        }
        enc.output().push(&self.packed[..packed_size])?;

        self.is_first_chunk = false;
        self.needs_reset = false;
        Ok(())
    }
}

impl ChunkCoder for Lzma2ChunkCoder {
    const MAX_INPUT: usize = MAX_CHUNK_INPUT;

    fn needed_input(&self) -> usize {
        usize::try_from(self.block_left)
            .unwrap_or(usize::MAX)
            .min(Self::MAX_INPUT)
    }

    fn check_flush(&self, enc: &LzmaEnc, action: LzmaAction) -> Result<()> {
        if action != LzmaAction::SyncFlush {
            return Err(Error::UnsupportedFeature(
                "LZMA2 streams have no blocks for a full flush".into(),
            ));
        }
        if !enc.filters().supports_sync_flush() {
            return Err(Error::UnsupportedFeature(
                "branch filters do not support a sync flush".into(),
            ));
        }
        Ok(())
    }

    fn code(&mut self, enc: &mut LzmaEnc, available: usize) -> Result<Chunk> {
        if available == 0 {
            enc.output().push(&[0])?;
            return Ok(Chunk {
                coded: 0,
                is_last: true,
            });
        }

        if !self.is_block_started {
            self.start_block(enc)?;
        }
        self.prepare_flush(enc, available);

        // The SDK leaves room for the header, so the size of the buffer decides when a chunk is too
        // large.
        let header_size = if self.needs_reset { 6 } else { 5 };
        let mut packed_size = CHUNK_BUFFER_SIZE - header_size;
        let mut size = MAX_CHUNK_SIZE as u32;
        // SAFETY: The block was started. `packed` has room for `packed_size` bytes, and both sizes are
        // live.
        let code = unsafe {
            lzma_sdk_c_sys::LzmaEnc_SaveState(enc.handle());
            lzma_sdk_c_sys::LzmaEnc_CodeOneMemBlock(
                enc.handle(),
                self.needs_reset.into(),
                self.packed.as_mut_ptr(),
                &mut packed_size,
                MAX_PACKED_SIZE as u32,
                &mut size,
            )
        };
        // The SDK reports an overflow instead of a stop if both happen.
        enc.check_stop()?;
        let is_overflow = code == lzma_sdk_c_sys::SZ_ERROR_OUTPUT_EOF as i32;
        if !is_overflow {
            enc.check(code)?;
        }

        let size = size as usize;
        if size == 0 || size > MAX_CHUNK_SIZE {
            return Err(Error::Fail);
        }
        if is_overflow || packed_size + 2 >= size || packed_size > MAX_PACKED_SIZE {
            self.write_copy_chunks(enc, size)?;
        } else {
            self.write_lzma_chunk(enc, size, packed_size)?;
        }

        if self.flush == FlushState::Flushing && size == available {
            self.flush = FlushState::Flushed;
        }
        if self.block_size != u64::MAX {
            self.block_left = self
                .block_left
                .checked_sub(size as u64)
                .ok_or(Error::Fail)?;
            if self.block_left == 0 {
                self.block_left = self.block_size;
                self.is_block_started = false;
            }
        }
        Ok(Chunk {
            coded: size,
            is_last: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::{Lzma2ChunkCoder, MAX_CHUNK_SIZE};
    use crate::coder::{ChunkCoder, FilterCoder, LzmaEnc};
    use crate::lzma2::testing::{decode, fast_options, normal_options};
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    use crate::testing::noise;
    use crate::testing::{better_matches, text};
    use crate::{Error, Lzma2Options};

    #[test]
    fn a_chunk_that_resets_the_state_can_follow_a_cut_run() {
        let data = better_matches(70_000, 9_000);
        let filters = FilterCoder::encoder(&[]).unwrap();
        let mut enc =
            LzmaEnc::new(&fast_options().to_raw_props().unwrap().lzmaProps, filters).unwrap();
        let mut coder = Lzma2ChunkCoder::new(&mut enc, u64::MAX).unwrap();
        enc.input().push(&data).unwrap();
        enc.input().end();

        let mut coded = 0;
        while coded < data.len() {
            // The smallest limit for all versions is `kNumOpts + 300`, which is 4396.
            let mut size = 5000;
            let mut packed_size = coder.packed.len();
            // SAFETY: `Lzma2ChunkCoder::new` has started the block, and `packed` has room for
            // `packed_size` bytes.
            let code = unsafe {
                lzma_sdk_c_sys::LzmaEnc_CodeOneMemBlock(
                    enc.handle(),
                    1,
                    coder.packed.as_mut_ptr(),
                    &mut packed_size,
                    1 << 16,
                    &mut size,
                )
            };
            assert_eq!(code, 0);
            assert!((1..=5000).contains(&size));
            coder.needs_reset = true;
            coder
                .write_lzma_chunk(&mut enc, size as usize, packed_size)
                .unwrap();
            coded += size as usize;
        }

        enc.output().push(&[0]).unwrap();
        let mut encoded = vec![0_u8; 1 << 20];
        let written = enc.output().drain(&mut encoded);
        assert!(decode(&encoded[..written], &fast_options()) == data);
    }

    /// Counts the positions that the encoder still looks at before it has to stop.
    unsafe extern "C" fn stop_after_count(data: *const c_void) -> c_int {
        // SAFETY: The test passes a live `Cell`.
        let left = unsafe { &*data.cast::<Cell<usize>>() };
        let is_stopped = left.get() == 0;
        left.set(left.get().saturating_sub(1));
        is_stopped.into()
    }

    /// Codes one chunk that has to stop after `count` positions. Returns the status of the SDK and the
    /// number of bytes coded.
    fn code_until_stop(data: &[u8], options: &Lzma2Options, count: usize) -> (i32, usize) {
        let left = Cell::new(count);
        let filters = FilterCoder::encoder(&[]).unwrap();
        let props = options.to_raw_props().unwrap().lzmaProps;
        let mut enc = LzmaEnc::new(&props, filters).unwrap();
        let mut coder = Lzma2ChunkCoder::new(&mut enc, u64::MAX).unwrap();
        enc.input().push(data).unwrap();
        enc.input().end();

        let mut size = MAX_CHUNK_SIZE as u32;
        let mut packed_size = coder.packed.len();
        // SAFETY: `left` lives longer than `enc`. `Lzma2ChunkCoder::new` has started the block, and
        // `packed` has room for `packed_size` bytes.
        let code = unsafe {
            lzma_sdk_c_sys::LzmaEncStop_Set(
                enc.handle(),
                Some(stop_after_count),
                (&raw const left).cast(),
            );
            lzma_sdk_c_sys::LzmaEnc_CodeOneMemBlock(
                enc.handle(),
                1,
                coder.packed.as_mut_ptr(),
                &mut packed_size,
                1 << 16,
                &mut size,
            )
        };
        (code, size as usize)
    }

    #[test]
    fn a_stop_ends_a_chunk_early() {
        /// More than the optimizer looks ahead.
        const MAX_AHEAD: usize = 5000;
        // The output of a chunk is limited, so the data must compress well.
        let data = text(1 << 19);
        for options in [fast_options(), normal_options(1 << 16)] {
            let (code, size) = code_until_stop(&data, &options, usize::MAX);
            assert_eq!(code, 0);
            assert!(size > 1 << 18, "{size}");
            for count in [0, 1, 300] {
                let (code, size) = code_until_stop(&data, &options, count);
                assert_eq!(code, lzma_sdk_c_sys::SZ_ERROR_PROGRESS as i32);
                // The encoder skips the positions inside a match.
                let max_size = (count + 1) * 273 + MAX_AHEAD;
                assert!(size <= max_size, "{size} for {count}");
            }
        }
    }

    // The older versions ask only after the search at a position, so the effect starts later there.
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    #[test]
    fn a_stop_makes_the_search_short() {
        // The nearest matches for the bytes at 2000 are short. A long one is behind them.
        let mut data = noise(3000);
        for target in [400, 800, 1200, 1600] {
            data.copy_within(0..4, target);
        }
        data.copy_within(0..200, 2000);

        // The size shows where the encoder was when it stopped. It skips some positions inside the
        // short matches, so the count for the position 2000 is a bit smaller than that.
        let sizes: Vec<usize> = (1900..2001)
            .map(|count| code_until_stop(&data, &fast_options(), count).1)
            .collect();
        let last_before = sizes.iter().rposition(|size| *size <= 2000).unwrap();
        assert_eq!(sizes[last_before], 2000);
        // The next count stops the encoder when it looks for the match.
        assert!(sizes[last_before + 1] < 2100);
    }

    /// Sets the flag, but lets the encoder go on.
    unsafe extern "C" fn stop_too_late(data: *const c_void) -> c_int {
        // SAFETY: The test passes a live flag.
        unsafe { &*data.cast::<AtomicBool>() }.store(true, Ordering::Relaxed);
        0
    }

    #[test]
    fn a_stopped_encoder_writes_no_chunk() {
        let data = text(1000);
        for is_late in [false, true] {
            let props = fast_options().to_raw_props().unwrap();
            let filters = FilterCoder::encoder(&[]).unwrap();
            let (mut enc, mut coder, _) = Lzma2ChunkCoder::create(props, filters).unwrap();
            let stop = Arc::new(AtomicBool::new(!is_late));
            enc.set_stop_flag(Arc::clone(&stop));
            if is_late {
                // SAFETY: `enc` keeps the flag alive.
                unsafe {
                    lzma_sdk_c_sys::LzmaEncStop_Set(
                        enc.handle(),
                        Some(stop_too_late),
                        Arc::as_ptr(&stop).cast(),
                    );
                }
            }
            enc.input().push(&data).unwrap();
            enc.input().end();

            let result = coder.code(&mut enc, data.len());
            assert!(matches!(result, Err(Error::Progress)));
            assert!(stop.load(Ordering::Relaxed) && !enc.has_output());
        }
    }
}
