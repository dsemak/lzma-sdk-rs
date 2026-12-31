//! Streaming `LZMA2` encoder and one-shot compression.

use std::fmt;
use std::ptr;
use std::slice;

use crate::chain::FilterChain;
use crate::encode::{self, max_queued_input, Chunk, ChunkCoder, ChunkEncoder, LzmaEnc, LOOKAHEAD};
use crate::error::{invalid_option, map_status, Error, Result};
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
use crate::stream::SliceInStream;
use crate::stream::VecOutStream;
use crate::{alloc, fmt_coder, Filter, Lzma2Options, Lzma2Property, LzmaAction, LzmaOptions};

/// Slack added to the input length to allocate the output buffer.
const ENCODE_OUTPUT_CAPACITY_SLACK: usize = 1024;

/// Output of an `LZMA2` encode operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedData {
    /// One-byte `LZMA2` property header required for decompression.
    pub property: Lzma2Property,
    /// Number of bytes in the original uncompressed payload.
    pub uncompressed_len: usize,
    /// Encoded `LZMA2` payload bytes.
    pub compressed: Vec<u8>,
}

/// Wrapper for the `LZMA2` encoder handle.
struct EncoderHandle {
    handle: lzma_sdk_c_sys::CLzma2EncHandle,
}

impl EncoderHandle {
    /// Creates a new `LZMA2` encoder handle with the given options.
    ///
    /// # Errors
    ///
    /// Returns an error if there is not enough memory or the SDK does not accept the options.
    fn new(props: &lzma_sdk_c_sys::CLzma2EncProps) -> Result<Self> {
        // SAFETY: The allocator pointers come from the SDK and remain valid for the process lifetime.
        let handle = unsafe { lzma_sdk_c_sys::Lzma2Enc_Create(alloc(), alloc()) };

        if handle.is_null() {
            return Err(Error::Mem);
        }

        let encoder = Self { handle };
        // SAFETY: `handle` is a live SDK encoder and `props` points to a valid props struct.
        let code = unsafe { lzma_sdk_c_sys::Lzma2Enc_SetProps(handle, props) };
        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }

        Ok(encoder)
    }

    /// Returns the property byte for the options of the encoder.
    fn property(&self) -> Lzma2Property {
        // SAFETY: `self.handle` is a live SDK encoder that has its properties.
        Lzma2Property::new(unsafe { lzma_sdk_c_sys::Lzma2Enc_WriteProperties(self.handle) })
    }
}

impl Drop for EncoderHandle {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was created by `Lzma2Enc_Create` and is owned by this wrapper.
        unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Destroy(self.handle);
        }
    }
}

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

/// Largest sum of `lc` and `lp` in `LZMA2` data.
const MAX_LC_LP: u32 = 4;

/// Fills in the automatic values.
fn normalize(props: &mut lzma_sdk_c_sys::CLzma2EncProps) {
    // SAFETY: `props` is a valid props struct.
    unsafe { lzma_sdk_c_sys::Lzma2EncProps_Normalize(props) };
}

/// Checks that the SDK accepts `props`. This needs much less memory than an encoder.
pub(crate) fn check_props(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> Result<()> {
    EncoderHandle::new(&props)?;
    normalize(&mut props);
    LzmaEnc::new(&props.lzmaProps, FilterChain::encoder(&[])?)?;
    Ok(())
}

/// Returns the dictionary size that the encoder uses with `props`. A size hint can change it.
pub(crate) fn effective_dict_size(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> u32 {
    normalize(&mut props);
    // SAFETY: `props` is a valid props struct.
    unsafe { lzma_sdk_c_sys::LzmaEncProps_GetDictSize(&props.lzmaProps) }
}

/// Returns the most memory that an encoder uses with `props`, without the input queue.
pub(crate) fn encoder_memory(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> u64 {
    normalize(&mut props);
    encode::encoder_memory(&props.lzmaProps, MAX_CHUNK_SIZE as u64)
}

/// Returns the most memory that [`Encoder`] uses with `props`.
pub(super) fn memory_usage(props: lzma_sdk_c_sys::CLzma2EncProps) -> u64 {
    encoder_memory(props) + max_queued_input(MAX_CHUNK_INPUT as u64)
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
        filters: FilterChain,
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

/// Streaming `LZMA2` encoder.
///
/// It writes output while input arrives. Its memory use depends on the options, mostly on the
/// dictionary size, but not on the size of the input.
pub struct Encoder {
    inner: ChunkEncoder<Lzma2ChunkCoder>,
    /// The first options, to check that an update changes only `lc`, `lp` and `pb`.
    options: Lzma2Options,
    property: Lzma2Property,
}

impl Encoder {
    /// Creates an `LZMA2` encoder and allocates its memory.
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use for the encoder. Thread options do not change the output,
    ///   because the SDK is built in single-thread mode.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::Param`] if the SDK does not accept the options, for example if `lc` and `lp` together are
    /// more than 4, or [`Error::Mem`] if there is not enough memory.
    pub fn new(options: Lzma2Options) -> Result<Self> {
        Self::with_filters(options, &[])
    }

    /// Creates an `LZMA2` encoder that passes the input through `filters` first.
    ///
    /// # Arguments
    ///
    /// * `options` - The options as for [`Self::new`].
    /// * `filters` - Up to three filters in the order in which they are applied.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`] if there are more than three
    /// filters or a filter has an option that is not valid, or [`Error::UnsupportedFeature`] if the
    /// selected SDK version does not have a filter.
    pub fn with_filters(options: Lzma2Options, filters: &[Filter]) -> Result<Self> {
        let filters = FilterChain::encoder(filters)?;
        let (mut enc, coder, property) = Lzma2ChunkCoder::create(options.to_raw_props()?, filters)?;
        enc.reserve_input(MAX_CHUNK_INPUT as u64)?;
        Ok(Self {
            inner: ChunkEncoder::new(enc, coder),
            options,
            property,
        })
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
    /// [`LzmaAction::FullFlush`](crate::LzmaAction::FullFlush) and
    /// [`LzmaAction::FullBarrier`](crate::LzmaAction::FullBarrier), and for
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush) with a branch filter. `Param` and
    /// `UnsupportedFeature` do not change the encoder.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error. If a
    /// call uses input or writes output before it finds the error, it returns `Ok` with the counts,
    /// and the next call returns the error.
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

    /// Changes `lc`, `lp` and `pb` for the input that follows.
    ///
    /// This is possible before the first input and after a complete
    /// [`LzmaAction::SyncFlush`](crate::LzmaAction::SyncFlush), before more input is given. The
    /// property byte and the dictionary stay the same.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] at any other time, or if `lc` and `lp` together are more than 4,
    /// [`Error::InvalidOption`] if any other option is different, or [`Error::Mem`] if there is not
    /// enough memory. After an error the encoder goes on with the old options.
    pub fn update_options(&mut self, options: Lzma2Options) -> Result<()> {
        self.inner.check_update()?;
        if self.total_in() != 0 && !self.is_flushed() {
            return Err(Error::Param);
        }
        check_only_lc_lp_pb_differ(&self.options, &options)?;

        let (enc, coder) = self.inner.parts();
        coder.set_lc_lp_pb(enc, options.lzma())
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

    /// Returns the property byte, which a decoder needs.
    pub fn property(&self) -> Lzma2Property {
        self.property
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Lzma2Encoder", totals, self.is_finished())
    }
}

/// Checks that `new` can replace `old` in the middle of an `LZMA2` stream.
pub(crate) fn check_only_lc_lp_pb_differ(old: &Lzma2Options, new: &Lzma2Options) -> Result<()> {
    if new.differs_only_in_lc_lp_pb(old) {
        return Ok(());
    }
    Err(invalid_option(
        "lzma2".into(),
        "only lc, lp and pb can change in the middle of LZMA2 data".into(),
    ))
}

/// Compresses a slice of raw input data with the specified `LZMA2` compression options.
///
/// The property byte, which a decoder needs, is in [`CompressedData::property`]. It is not a part of
/// [`CompressedData::compressed`].
///
/// # Arguments
///
/// * `input` - The raw data to be compressed.
/// * `options` - Compression settings to use.
///
/// # Errors
///
/// Returns the errors of [`Encoder::new`], or [`Error::Mem`] if there is not enough memory for the
/// output.
///
/// # Returns
///
/// [`CompressedData`] with the property byte, the encoded output and the length of the input.
pub fn compress(input: &[u8], options: &Lzma2Options) -> Result<CompressedData> {
    let encoder = EncoderHandle::new(&options.to_raw_props()?)?;

    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    // SAFETY: The encoder handle is valid and the provided size describes the in-memory input slice.
    unsafe {
        lzma_sdk_c_sys::Lzma2Enc_SetDataSize(encoder.handle, input.len() as u64);
    }

    let property = encoder.property();

    let mut compressed = Vec::new();
    compressed
        .try_reserve_exact(input.len().saturating_add(ENCODE_OUTPUT_CAPACITY_SLACK))
        .map_err(|_| Error::Mem)?;

    let mut out_stream = VecOutStream::new(&mut compressed);

    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let code = {
        let mut input_stream = SliceInStream::new(input);

        // SAFETY: The encoder handle is valid and both stream wrappers outlive the call.
        unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Encode(
                encoder.handle,
                out_stream.as_ptr(),
                input_stream.as_ptr(),
                ptr::null_mut(),
            )
        }
    };

    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    // SAFETY: The encoder handle is valid, `out_stream` lives for the duration of the call,
    // and the SDK contract permits using an in-memory input buffer with a null input stream.
    let code = unsafe {
        lzma_sdk_c_sys::Lzma2Enc_Encode2(
            encoder.handle,
            out_stream.as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            input.as_ptr(),
            input.len(),
            ptr::null_mut(),
        )
    };

    if out_stream.is_out_of_memory() {
        return Err(Error::Mem);
    }
    if code != lzma_sdk_c_sys::SZ_OK as i32 {
        return Err(map_status(code));
    }

    Ok(CompressedData {
        property,
        uncompressed_len: input.len(),
        compressed,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::{c_int, c_void};
    use std::num::NonZeroU32;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::{
        compress, Encoder, EncoderHandle, Lzma2ChunkCoder, MAX_CHUNK_INPUT, MAX_CHUNK_SIZE,
    };
    use crate::chain::FilterChain;
    use crate::encode::testing::{better_matches, mixed, noise, run_stream, text};
    use crate::encode::{ChunkCoder, LzmaEnc};
    use crate::lzma::{Algorithm, LiteralContextBits, LiteralPosBits, MatchFinder};
    use crate::stream::{SliceInStream, VecOutStream};
    use crate::test_alloc::{allocated_size, with_allocations, without_memory};
    use crate::{Error, Lzma2Decoder, Lzma2Options, LzmaAction, LzmaOptions, Preset};

    /// Encodes `input` from a stream of unknown size with one call of the SDK.
    fn encode_with_sdk(input: &[u8], options: &Lzma2Options) -> Vec<u8> {
        let encoder = EncoderHandle::new(&options.to_raw_props().unwrap()).unwrap();
        let mut output = Vec::new();
        let mut in_stream = SliceInStream::new(input);
        let mut out_stream = VecOutStream::new(&mut output);
        #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
        // SAFETY: The encoder and the streams are live during the call.
        let code = unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Encode(
                encoder.handle,
                out_stream.as_ptr(),
                in_stream.as_ptr(),
                ptr::null_mut(),
            )
        };
        #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
        // SAFETY: The encoder and the streams are live during the call.
        let code = unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Encode2(
                encoder.handle,
                out_stream.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                in_stream.as_ptr(),
                ptr::null(),
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(code, 0);
        output
    }

    fn encode_in_pieces(
        input: &[u8],
        options: &Lzma2Options,
        input_len: usize,
        output_len: usize,
    ) -> Vec<u8> {
        let mut encoder = Encoder::new(options.clone()).unwrap();
        let mut totals = (0, 0);
        let encoded = run_stream(input, input_len, output_len, |input, output, action| {
            let result = encoder.process(input, output, action);
            if let Ok((consumed, written)) = &result {
                totals.0 += *consumed as u64;
                totals.1 += *written as u64;
            }
            assert_eq!((encoder.total_in(), encoder.total_out()), totals);
            (result, encoder.is_finished())
        });
        assert_eq!(totals, (input.len() as u64, encoded.len() as u64));
        encoded
    }

    fn decode(encoded: &[u8], options: &Lzma2Options) -> Vec<u8> {
        let property = Encoder::new(options.clone()).unwrap().property();
        let mut decoder = Lzma2Decoder::new(property).unwrap();
        run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
            let result = decoder.process(input, output, action);
            (result, decoder.is_finished())
        })
    }

    fn fast_options() -> Lzma2Options {
        let lzma = LzmaOptions::builder()
            .algorithm(Algorithm::Fast)
            .match_finder(MatchFinder::HashChain4)
            .dict_size(1 << 22)
            .unwrap()
            .build();
        Lzma2Options::default().with_lzma_options(lzma)
    }

    fn normal_options(dict_size: u32) -> Lzma2Options {
        let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
        Lzma2Options::default().with_lzma_options(lzma)
    }

    fn assert_equals_sdk(data: &[u8], options: &Lzma2Options, sizes: &[(usize, usize)]) {
        let expected = encode_with_sdk(data, options);
        for &(input_len, output_len) in sizes {
            let encoded = encode_in_pieces(data, options, input_len, output_len);
            assert!(
                encoded == expected,
                "{options:?}, {} bytes, input by {input_len}",
                data.len()
            );
        }
        assert!(decode(&expected, options) == data);
    }

    #[test]
    fn output_equals_the_sdk_for_any_split() {
        let sizes = [(usize::MAX, 1 << 16), (4099, 777)];
        for options in [fast_options(), normal_options(1 << 12)] {
            for data in [
                Vec::new(),
                b"x".to_vec(),
                text(300_000),
                noise(200_000),
                mixed(400_000),
                [noise(70_000), text(200_000), noise(70_000)].concat(),
                // Chunks without compression between compressed ones.
                [text(300_000), noise(300_000), text(300_000)].concat(),
            ] {
                assert_equals_sdk(&data, &options, &sizes);
            }
        }
    }

    #[test]
    fn output_equals_the_sdk_around_the_largest_chunk() {
        for options in [fast_options(), normal_options(1 << 16)] {
            for len in [MAX_CHUNK_SIZE, MAX_CHUNK_INPUT, MAX_CHUNK_INPUT + 1] {
                assert_equals_sdk(&vec![0; len], &options, &[(1 << 20, 1 << 16)]);
            }
        }
    }

    #[test]
    fn output_equals_the_sdk_with_blocks() {
        for lzma2 in [fast_options(), normal_options(1 << 16)] {
            for (block_size, len) in [
                (1, 5),
                (1000, 999),
                (1000, 3000),
                (1000, 3001),
                (100_000, 350_000),
            ] {
                let options = lzma2.clone().with_block_size(block_size);
                assert_equals_sdk(&mixed(len), &options, &[(usize::MAX, 1 << 16), (333, 50)]);
            }
        }
    }

    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    #[test]
    fn every_block_resets_the_dictionary() {
        let data = text(1000).repeat(3);
        let options = normal_options(1 << 16).with_block_size(1000);
        let encoded = encode_in_pieces(&data, &options, 100, 100);
        // The last byte is the end of the stream. The blocks have the same input.
        let block = &encoded[..(encoded.len() - 1) / 3];
        assert_eq!(block[0] >> 5, 7);
        assert_eq!(encoded, [block.repeat(3), vec![0]].concat());
    }

    #[test]
    fn single_byte_buffers_give_the_same_output() {
        let data = mixed(100_000);
        assert_equals_sdk(&data, &fast_options(), &[(1, 1)]);
    }

    #[test]
    fn thread_options_do_not_change_the_output() {
        let options = fast_options();
        let threads = options
            .clone()
            .with_num_block_threads_max(4)
            .with_num_total_threads(NonZeroU32::new(8).unwrap());
        let data = text(100_000);
        assert!(
            encode_in_pieces(&data, &options, 5000, 5000)
                == encode_in_pieces(&data, &threads, 5000, 5000)
        );
    }

    #[test]
    fn chunks_are_stored_without_compression_in_the_same_cases_as_in_the_sdk() {
        // The zeros at the end save a few bytes, so that some of the sizes are close to the limit.
        for zeros in 0..60 {
            let data = [noise(300), vec![0; zeros]].concat();
            for options in [fast_options(), normal_options(1 << 16)] {
                assert_equals_sdk(&data, &options, &[(1 << 16, 1 << 16)]);
            }
        }
    }

    #[test]
    fn a_long_run_of_better_matches_does_not_make_a_chunk_too_large() {
        let data = better_matches(MAX_CHUNK_SIZE - 5000, 9_000);
        assert_equals_sdk(&data, &fast_options(), &[(1 << 16, 1 << 16)]);
    }

    #[test]
    fn a_chunk_that_resets_the_state_can_follow_a_cut_run() {
        let data = better_matches(70_000, 9_000);
        let filters = FilterChain::encoder(&[]).unwrap();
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
        let filters = FilterChain::encoder(&[]).unwrap();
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
            let filters = FilterChain::encoder(&[]).unwrap();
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

    #[test]
    fn output_appears_before_the_input_ends() {
        let mut encoder = Encoder::new(normal_options(1 << 16)).unwrap();
        let data = noise(MAX_CHUNK_INPUT);
        let mut output = vec![0_u8; 1 << 17];
        let (consumed, written) = encoder
            .process(&data, &mut output, LzmaAction::Run)
            .unwrap();
        assert_eq!(consumed, data.len());
        assert!(written > 1 << 15);
        assert!(!encoder.is_finished());
    }

    #[test]
    fn queues_stay_small() {
        let data = noise(1 << 20);
        let mut output = vec![0_u8; 1 << 16];
        let mut encoder = Encoder::new(fast_options()).unwrap();
        for _ in 0..6 {
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let (consumed, written) =
                    encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
                assert!(consumed != 0 || written != 0, "no progress and no error");
                rest = &rest[consumed..];
                assert!(encoder.inner.queued_memory() <= 3 * MAX_CHUNK_INPUT);
            }
        }
    }

    #[test]
    fn the_constructor_checks_the_options() {
        let lzma = LzmaOptions::builder()
            .literal_context_bits(LiteralContextBits::new(3).unwrap())
            .literal_pos_bits(LiteralPosBits::new(2).unwrap())
            .build();
        let options = Lzma2Options::default().with_lzma_options(lzma);
        assert_eq!(Encoder::new(options).err(), Some(Error::Param));
    }

    #[test]
    fn failed_allocations_are_reported_by_the_constructor() {
        let options = normal_options(1 << 16);
        let mut count = 0;
        while let Err(error) = with_allocations(count, || Encoder::new(options.clone())) {
            assert_eq!(error, Error::Mem);
            count += 1;
        }
        assert!(count > 3);
    }

    #[test]
    fn failed_allocations_are_reported_by_compress() {
        let options = normal_options(1 << 16);
        let mut count = 0;
        while let Err(error) = with_allocations(count, || compress(b"abc", &options)) {
            assert_eq!(error, Error::Mem);
            count += 1;
        }
        assert!(count > 3);
    }

    #[test]
    fn the_memory_estimate_covers_an_encoder() {
        let data = noise(MAX_CHUNK_INPUT + 100_000);
        for options in [fast_options(), normal_options(1 << 12)] {
            let estimate = options.memory_usage().unwrap();
            let old_size = allocated_size();
            let mut encoder = Encoder::new(options.clone()).unwrap();
            let mut queued = 0;
            run_stream(&data, usize::MAX, 1 << 16, |input, output, action| {
                let result = encoder.process(input, output, action);
                queued = queued.max(encoder.inner.queued_memory());
                (result, encoder.is_finished())
            });
            let size = (allocated_size() - old_size + queued) as u64;
            let context = format!("{options:?}: {size} of {estimate}");
            assert!(size <= estimate, "{context}");
            assert!(estimate <= size + size / 4 + (1 << 20), "{context}");
        }
    }

    #[test]
    fn a_new_block_needs_no_more_sdk_memory() {
        let data = mixed(3500);
        let options = normal_options(1 << 16).with_block_size(1000);
        let mut encoder = Encoder::new(options.clone()).unwrap();
        let encoded = without_memory(|| {
            run_stream(&data, 700, 500, |input, output, action| {
                let result = encoder.process(input, output, action);
                (result, encoder.is_finished())
            })
        });
        assert!(encoded == encode_with_sdk(&data, &options));
    }

    #[test]
    fn an_sdk_error_is_reported_by_every_later_call() {
        // With small blocks a later call has enough input to code again, if the error is not kept.
        let options = normal_options(1 << 16).with_block_size(1000);
        let mut encoder = Encoder::new(options).unwrap();
        let mut output = [0_u8; 64];
        encoder.inner.code_too_early_after(3);

        let result = encoder.process(b"abc", &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((3, 0)));
        for action in [LzmaAction::Run, LzmaAction::Finish, LzmaAction::Run] {
            let result = encoder.process(b"def", &mut output, action);
            assert_eq!(result, Err(Error::Read));
        }
        assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
        assert!(!encoder.is_finished());
    }

    #[test]
    fn a_failed_write_to_the_queue_is_out_of_memory_in_every_later_call() {
        let mut encoder = Encoder::new(normal_options(1 << 16)).unwrap();
        let mut output = [0_u8; 64];
        encoder.inner.set_output_fails(true);
        let result = encoder.process(b"abc", &mut output, LzmaAction::Finish);
        assert_eq!(result, Ok((3, 0)));

        encoder.inner.set_output_fails(false);
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let result = encoder.process(&[], &mut output, action);
            assert_eq!(result, Err(Error::Mem));
        }
        assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
        assert!(!encoder.is_finished());
    }

    /// Returns the dictionary size of a property byte, as the format defines it.
    fn dict_size_of(property: u8) -> u32 {
        match property {
            40 => u32::MAX,
            _ => (2 | u32::from(property & 1)) << (property / 2 + 11),
        }
    }

    #[test]
    fn the_property_has_the_dictionary_of_the_preset() {
        for level in 0..=Preset::MAX_LEVEL {
            for is_extreme in [false, true] {
                let preset = Preset::new(level).unwrap().with_extreme(is_extreme);
                let props = Lzma2Options::from_preset(preset).to_raw_props().unwrap();
                // Unlike `Encoder` this does not allocate the dictionary.
                let property = EncoderHandle::new(&props).unwrap().property();
                assert_eq!(
                    dict_size_of(property.raw()),
                    LzmaOptions::from_preset(preset).dict_size(),
                    "{preset:?}"
                );
            }
        }
    }

    #[test]
    fn the_property_has_room_for_every_dictionary() {
        for size in [4096, 4097, 6145, (1 << 23) + 1, LzmaOptions::MAX_DICT_SIZE] {
            let props = normal_options(size).to_raw_props().unwrap();
            let property = EncoderHandle::new(&props).unwrap().property().raw();
            assert!(dict_size_of(property) >= size, "{size}");
            assert!(property == 0 || dict_size_of(property - 1) < size, "{size}");
        }
    }

    #[test]
    fn a_failed_update_leaves_the_old_options() {
        let data = text(2000);
        let old = normal_options(1 << 12);
        let new = LzmaOptions::builder()
            .dict_size(1 << 12)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(0).unwrap())
            .build();
        let new = Lzma2Options::default().with_lzma_options(new);
        let run = |allocations: Option<usize>| {
            let mut encoder = Encoder::new(old.clone()).unwrap();
            let mut output = vec![0_u8; 1 << 12];
            let (_, written) = encoder
                .process(&data[..1000], &mut output, LzmaAction::SyncFlush)
                .unwrap();
            assert!(encoder.is_flushed());
            let result = allocations
                .map(|count| with_allocations(count, || encoder.update_options(new.clone())));
            let (_, rest) = encoder
                .process(&data[1000..], &mut output[written..], LzmaAction::Finish)
                .unwrap();
            assert!(encoder.is_finished());
            output.truncate(written + rest);
            assert!(decode(&output, &old) == data);
            (output, result)
        };

        let (expected, _) = run(None);
        for count in 0..2 {
            let (encoded, result) = run(Some(count));
            assert_eq!(result, Some(Err(Error::Mem)));
            assert!(encoded == expected);
        }
        let (encoded, result) = run(Some(2));
        assert_eq!(result, Some(Ok(())));
        assert!(encoded != expected);
    }

    #[test]
    fn compress_returns_property_and_payload_metadata() {
        let input = text(1000);
        let options = Lzma2Options::default();
        let compressed = compress(&input, &options).unwrap();

        assert_eq!(compressed.uncompressed_len, input.len());
        assert_eq!(
            compressed.property,
            Encoder::new(options.clone()).unwrap().property()
        );
        assert!(decode(&compressed.compressed, &options) == input);
    }
}
