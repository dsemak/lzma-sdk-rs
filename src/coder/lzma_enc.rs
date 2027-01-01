//! The `LZMA` encoder of the SDK with its queues, filters and memory estimate.

use std::ffi::{c_int, c_void};
use std::mem;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lzma_sdk_c_sys::{CLzmaEncHandle, CLzmaEncProps, ISeqInStream, ISeqOutStream, SRes};

use crate::error::{map_status, Error, Result};
use crate::sdk::{alloc, InputQueue, OutputQueue};

use super::filter_chain::FilterCoder;

/// Number of bytes that the match finder reads past its position.
///
/// `MatchFinder_Create` sets `keepSizeAfter` to the number of fast bytes, which is at most 273, plus
/// 273 (up to SDK 19.00) or 274. `MatchFinder_ReadBlock` reads until it has one byte more than that.
pub(crate) const LOOKAHEAD: usize = 273 + 274 + 1;

/// Largest number of bytes that the filters add to a full input queue. Each of them can keep back up to
/// 15 bytes.
const MAX_KEPT_INPUT: u64 = 64;

/// Size of the properties of a raw `LZMA` stream.
const PROPS_SIZE: usize = lzma_sdk_c_sys::LZMA_PROPS_SIZE as usize;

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
    pub(crate) fn properties(&self) -> Result<[u8; PROPS_SIZE]> {
        let mut props = [0_u8; PROPS_SIZE];
        let mut size = props.len();
        // SAFETY: `handle` is a live encoder, and `props` has room for `size` bytes.
        self.check(unsafe {
            lzma_sdk_c_sys::LzmaEnc_WriteProperties(self.handle, props.as_mut_ptr(), &mut size)
        })?;
        Ok(props)
    }

    /// Takes over the output and the stop flag of `old`, which this encoder replaces.
    pub(crate) fn take_over(&mut self, old: &mut Self) {
        mem::swap(self.output(), old.output());
        if let Some(stop) = &old.stop {
            self.set_stop_flag(Arc::clone(stop));
        }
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
