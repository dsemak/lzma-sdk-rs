//! State shared by the streaming encoders.
//!
//! The SDK encoder pulls its input through a callback and cannot stop in the middle of a chunk. So it
//! is called for one chunk at a time, and only when all input that the chunk may read is there.

use std::ffi::{c_int, c_void};
use std::mem;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lzma_sdk_c_sys::{CLzmaEncHandle, CLzmaEncProps, ISeqInStream, ISeqOutStream, SRes};

use crate::alloc;
use crate::chain::FilterCoder;
use crate::error::{map_status, Error, Result};
use crate::lzma::LZMA_PROPS_SIZE;
use crate::stream::{InputQueue, OutputQueue};
use crate::LzmaAction;

/// Number of bytes that the match finder reads past its position.
///
/// `MatchFinder_Create` sets `keepSizeAfter` to the number of fast bytes, which is at most 273, plus
/// 273 (up to SDK 19.00) or 274. `MatchFinder_ReadBlock` reads until it has one byte more than that.
pub(crate) const LOOKAHEAD: usize = 273 + 274 + 1;

/// Largest number of bytes that the filters add to a full input queue. Each of them can keep back up to
/// 15 bytes.
const MAX_KEPT_INPUT: u64 = 64;

/// Returns the size of the input queue of an encoder that reads up to `max_input` bytes for a chunk.
pub(crate) fn max_queued_input(max_input: u64) -> u64 {
    max_input.saturating_add(MAX_KEPT_INPUT)
}

/// Returns the most memory that an encoder uses with `props`, without the input queue.
///
/// `props` must have no automatic values. `min_window` is the number of bytes that the window keeps at
/// least. This follows `LzmaEnc_Alloc` and `MatchFinder_Create`.
pub(crate) fn encoder_memory(props: &CLzmaEncProps, min_window: u64) -> u64 {
    /// The encoder structure, the output queue, the buffers for one chunk and for the filters.
    const FIXED_SIZE: u64 = 1 << 20;
    /// Size of the two tables of literal probabilities if `lc` and `lp` are 0.
    const LITERALS_SIZE: u64 = 2 * 0x300 * mem::size_of::<u16>() as u64;
    /// Spare room of the window that does not depend on its size.
    const WINDOW_RESERVE: u64 = 1 << 19;
    /// Size of the smallest table for the main hash, and of the tables for 2 and 3 bytes together.
    const MIN_HASH_SIZE: u64 = 1 << 16;
    const SMALL_HASHES_SIZE: u64 = (1 << 10) + (1 << 16);
    const REF_SIZE: u64 = 4;

    let dict_size = u64::from(props.dictSize);

    // The window keeps `kNumOpts` bytes, or `min_window`, before the dictionary.
    let kept = (dict_size + 4096).max(min_window) + 1024;
    // `GetBlockSize` compares its own sum, which is smaller than `kept` but not than the dictionary.
    let is_large = cfg!(not(any(
        feature = "sdk-9-20",
        feature = "sdk-16-04",
        feature = "sdk-19-00"
    ))) && dict_size >= 1 << 30;
    let window_size = kept + (kept >> if is_large { 2 } else { 1 }) + WINDOW_RESERVE;

    let max_hash_size = dict_size.next_power_of_two().max(MIN_HASH_SIZE);
    let mut hash_size = max_hash_size / 2;
    if hash_size > 1 << 24 {
        hash_size = if props.numHashBytes == 3 {
            1 << 24
        } else {
            hash_size / 2
        };
    }
    #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
    if props.numHashOutBits != 0 {
        let max_bits = if props.numHashBytes == 3 { 24 } else { 32 };
        hash_size = max_hash_size.min(1 << props.numHashOutBits.min(max_bits));
    }
    // The table for 2 bytes has a fixed size.
    let hash_size = if props.btMode != 0 && props.numHashBytes <= 2 {
        MIN_HASH_SIZE
    } else {
        hash_size.max(MIN_HASH_SIZE) + SMALL_HASHES_SIZE
    };
    let links_per_byte = if props.btMode != 0 { 2 } else { 1 };
    let ref_count = hash_size + (dict_size + 1) * links_per_byte;

    let literals_size = LITERALS_SIZE << (props.lc + props.lp);
    window_size + ref_count * REF_SIZE + literals_size + FIXED_SIZE
}

/// An SDK encoder with the queues that it reads from and writes to.
pub(crate) struct LzmaEnc {
    handle: CLzmaEncHandle,
    /// Comes from a `Box`. It is a raw pointer because the SDK keeps a copy of it between calls.
    input: NonNull<InputQueue>,
    /// Like `input`.
    output: NonNull<OutputQueue>,
    /// Filters before the input queue.
    filters: FilterCoder,
    /// Whether the input queue ends in a flush, and not at the end of the stream or block.
    is_flushing: bool,
    /// Stops the SDK when it is set. The SDK has a pointer to it.
    stop: Option<Arc<AtomicBool>>,
}

/// Callback of the SDK that reads the stop flag.
///
/// # Safety
///
/// `data` must point to a live `AtomicBool`.
unsafe extern "C" fn read_stop_flag(data: *const c_void) -> c_int {
    // SAFETY: The caller passes a live flag.
    let stop = unsafe { &*data.cast::<AtomicBool>() };
    stop.load(Ordering::Relaxed).into()
}

impl LzmaEnc {
    pub(crate) fn new(props: &CLzmaEncProps, filters: FilterCoder) -> Result<Self> {
        // SAFETY: The allocator is a static.
        let handle = unsafe { lzma_sdk_c_sys::LzmaEnc_Create(alloc()) };
        if handle.is_null() {
            return Err(Error::Mem);
        }
        let enc = Self {
            handle,
            input: NonNull::from(Box::leak(Box::new(InputQueue::new()))),
            output: NonNull::from(Box::leak(Box::new(OutputQueue::new()))),
            filters,
            is_flushing: false,
            stop: None,
        };

        // SAFETY: `handle` is a live encoder, and `props` is a valid struct.
        enc.check(unsafe { lzma_sdk_c_sys::LzmaEnc_SetProps(handle, props) })?;
        Ok(enc)
    }

    pub(crate) fn handle(&self) -> CLzmaEncHandle {
        self.handle
    }

    /// Makes the SDK give up soon after `stop` is set, even in the middle of a chunk. The encoder must
    /// not code anything after that.
    pub(crate) fn set_stop_flag(&mut self, stop: Arc<AtomicBool>) {
        // SAFETY: `handle` is a live encoder. `self` keeps the flag until the encoder is destroyed or
        // gets another flag, and reading it cannot panic.
        unsafe {
            lzma_sdk_c_sys::LzmaEncStop_Set(
                self.handle,
                Some(read_stop_flag),
                Arc::as_ptr(&stop).cast(),
            );
        }
        self.stop = Some(stop);
    }

    /// Returns an error if the stop flag is set.
    pub(crate) fn check_stop(&self) -> Result<()> {
        match &self.stop {
            Some(stop) if stop.load(Ordering::Relaxed) => Err(Error::Progress),
            _ => Ok(()),
        }
    }

    /// Returns the stream to pass to the SDK. It is valid as long as `self`.
    pub(crate) fn in_stream(&self) -> *mut ISeqInStream {
        self.input.as_ptr().cast()
    }

    /// Returns the stream to pass to the SDK. It is valid as long as `self`.
    pub(crate) fn out_stream(&self) -> *mut ISeqOutStream {
        self.output.as_ptr().cast()
    }

    pub(crate) fn input(&mut self) -> &mut InputQueue {
        // SAFETY: The pointer comes from a `Box` that is freed on drop. The SDK uses its copy only
        // during calls, and no call runs while `self` is borrowed.
        unsafe { self.input.as_mut() }
    }

    /// Allocates the input queue for chunks that read up to `max_input` bytes, so that it does not grow.
    pub(crate) fn reserve_input(&mut self, max_input: u64) -> Result<()> {
        let size = usize::try_from(max_queued_input(max_input)).unwrap_or(usize::MAX);
        self.input().reserve(size)
    }

    /// Passes `bytes` through the filters to the input queue. Returns the number of bytes added to the
    /// queue, which differs because the filters keep some bytes for later.
    pub(crate) fn push_input(&mut self, bytes: &[u8]) -> Result<usize> {
        // SAFETY: The same as for `input`.
        let input = unsafe { self.input.as_mut() };
        self.filters.push(bytes, &mut |bytes| input.push(bytes))
    }

    /// Ends the input and returns the number of bytes that this adds to the input queue. May be called
    /// again.
    pub(crate) fn end_input(&mut self) -> Result<usize> {
        // SAFETY: The same as for `input`.
        let input = unsafe { self.input.as_mut() };
        let queued = self.filters.finish(&mut |bytes| input.push(bytes))?;
        input.end();
        Ok(queued)
    }

    /// Makes the SDK code all input that is in the queue. More input can follow after
    /// [`Self::resume_input`].
    pub(crate) fn flush_input(&mut self) {
        self.is_flushing = true;
        self.input().end();
    }

    pub(crate) fn is_flushing(&self) -> bool {
        self.is_flushing
    }

    pub(crate) fn resume_input(&mut self) {
        self.is_flushing = false;
        self.input().restart();
    }

    pub(crate) fn filters(&self) -> &FilterCoder {
        &self.filters
    }

    /// Replaces the filters. The input must have ended.
    pub(crate) fn set_filters(&mut self, filters: FilterCoder) {
        self.filters = filters;
    }

    /// Lets new input follow after [`Self::end_input`]. It does not depend on the input before it.
    pub(crate) fn restart_input(&mut self) {
        self.filters.reset();
        self.input().restart();
    }

    pub(crate) fn output(&mut self) -> &mut OutputQueue {
        // SAFETY: The same as for `input`.
        unsafe { self.output.as_mut() }
    }

    /// Whether the output queue has bytes for the caller.
    pub(crate) fn has_output(&self) -> bool {
        // SAFETY: The same as for `input`.
        !unsafe { self.output.as_ref() }.is_empty()
    }

    /// Returns the five-byte properties header.
    pub(crate) fn properties(&self) -> Result<[u8; LZMA_PROPS_SIZE]> {
        let mut props = [0_u8; LZMA_PROPS_SIZE];
        let mut size = props.len();
        // SAFETY: `handle` is a live encoder, and `props` has room for `size` bytes.
        self.check(unsafe {
            lzma_sdk_c_sys::LzmaEnc_WriteProperties(self.handle, props.as_mut_ptr(), &mut size)
        })?;
        Ok(props)
    }

    /// Turns the status of an SDK call into a result.
    pub(crate) fn check(&self, code: SRes) -> Result<()> {
        if code == lzma_sdk_c_sys::SZ_OK as SRes {
            return Ok(());
        }
        // SAFETY: The same as for `input`.
        if unsafe { self.output.as_ref() }.is_out_of_memory() {
            return Err(Error::Mem);
        }
        Err(map_status(code))
    }
}

// SAFETY: The encoder owns its memory. It comes from `malloc`, which lets any thread free it. The
// queues are used only by this encoder. The filters are `Send` themselves, and the stop flag is an
// atomic in an `Arc`. The SDK is built without threads and has no thread-local data.
unsafe impl Send for LzmaEnc {}

impl Drop for LzmaEnc {
    fn drop(&mut self) {
        // SAFETY: `handle` was created with the same allocator. The queues come from `Box`, and
        // nothing uses them after the encoder is gone.
        unsafe {
            lzma_sdk_c_sys::LzmaEnc_Destroy(self.handle, alloc(), alloc());
            drop(Box::from_raw(self.input.as_ptr()));
            drop(Box::from_raw(self.output.as_ptr()));
        }
    }
}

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
        mem::swap(self.enc.output(), enc.output());
        if let Some(stop) = &self.enc.stop {
            enc.set_stop_flag(Arc::clone(stop));
        }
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

/// Tools for the tests of the encoders.
#[cfg(test)]
pub(crate) mod testing {
    use super::{ChunkCoder, ChunkEncoder};
    use crate::{BranchFilter, Filter, LzmaAction, Result};

    pub(crate) const ALL_BRANCH_FILTERS: [BranchFilter; 8] = [
        BranchFilter::X86,
        BranchFilter::Arm,
        BranchFilter::ArmThumb,
        BranchFilter::Arm64,
        BranchFilter::PowerPc,
        BranchFilter::Sparc,
        BranchFilter::Ia64,
        BranchFilter::RiscV,
    ];

    /// Returns all filters that this SDK version has.
    pub(crate) fn supported_filters() -> Vec<Filter> {
        let delta = [1, 256].map(|distance| Filter::Delta { distance });
        let branch = ALL_BRANCH_FILTERS
            .into_iter()
            .filter(|filter| filter.is_supported())
            .map(Filter::from);
        delta.into_iter().chain(branch).collect()
    }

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

    /// Passes `input` through an encoder or a decoder with buffers of the given sizes.
    ///
    /// `process` returns the result of the call and whether the stream is finished.
    pub(crate) fn run_stream(
        input: &[u8],
        input_len: usize,
        output_len: usize,
        mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, bool),
    ) -> Vec<u8> {
        let mut result = Vec::new();
        let mut output = vec![0_u8; output_len];
        let mut offset = 0_usize;

        loop {
            let end = input.len().min(offset.saturating_add(input_len));
            let action = if end == input.len() {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            let (counts, is_finished) = process(&input[offset..end], &mut output, action);
            let (consumed, written) = counts.unwrap();
            offset += consumed;
            result.extend_from_slice(&output[..written]);
            if is_finished {
                assert_eq!(offset, input.len());
                return result;
            }
            assert!(consumed != 0 || written != 0, "no progress and no error");
        }
    }

    /// Returns bytes that do not compress.
    pub(crate) fn noise(len: usize) -> Vec<u8> {
        noise_from(0x2545_f491, len)
    }

    fn noise_from(mut state: u32, len: usize) -> Vec<u8> {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[1]
            })
            .collect()
    }

    /// Returns lines that compress well, but are not all the same.
    pub(crate) fn text(len: usize) -> Vec<u8> {
        (0_u32..)
            .flat_map(|line| {
                let value = line.wrapping_mul(2_654_435_761) >> 12;
                format!("line {line} has the value {value}\n").into_bytes()
            })
            .take(len)
            .collect()
    }

    /// Returns `len` bytes of text, zeros and noise in turn.
    pub(crate) fn mixed(len: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(len + 170_000);
        while data.len() < len {
            data.extend(text(90_000));
            data.resize(data.len() + 50_000, 0);
            data.extend(noise(30_000));
        }
        data.truncate(len);
        data
    }

    /// Returns bytes in which every filter finds instructions to convert.
    pub(crate) fn branch_heavy_data(len: usize) -> Vec<u8> {
        const INSTRUCTIONS: [[u8; 4]; 6] = [
            [0x10, 0x20, 0x00, 0xEB], // ARM BL
            [0x01, 0xF0, 0x02, 0xF8], // ARM Thumb BL
            [0x10, 0x20, 0x00, 0x94], // ARM64 BL
            [0x48, 0x00, 0x20, 0x01], // PowerPC BL
            [0x40, 0x00, 0x10, 0x20], // SPARC CALL
            [0xEF, 0x00, 0x20, 0x01], // RISC-V JAL
        ];
        let mut state = 1_u32;
        let mut data = Vec::new();
        while data.len() < len {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            data.extend_from_slice(&INSTRUCTIONS[(state >> 16) as usize % INSTRUCTIONS.len()]);
            // Bundles with template 0x10 have a branch in the last slot.
            data.extend_from_slice(&[0x10, (state >> 24) as u8, 0, (state >> 8) as u8]);
        }
        data.truncate(len);
        data
    }

    /// Returns data that keeps the match finder of the fast mode one byte ahead of the encoder for
    /// `len` bytes from about `start`.
    ///
    /// Every position there has a match of the same length that is nearer than the one before, so the
    /// encoder always writes a literal and tries the next position.
    pub(crate) fn better_matches(start: usize, len: usize) -> Vec<u8> {
        // A repeated match that is up to 3 bytes shorter also ends the run. With this length it needs 3
        // bytes, which random data hardly ever has at the few distances that count.
        const MATCH_LEN: usize = 6;

        let run = noise_from(1, len + MATCH_LEN + 1);
        let mut data = Vec::new();
        for position in 0..len {
            data.extend_from_slice(&run[position..position + MATCH_LEN]);
            // A longer match here would end the run.
            let separator = (0..=u8::MAX)
                .find(|byte| *byte != run[position] && *byte != run[position + MATCH_LEN]);
            data.extend(separator);
        }
        assert!(data.len() < start);
        data.resize(start, 0);
        data.extend_from_slice(&run);
        data.resize(data.len() + 300_000, 0);
        data
    }
}
