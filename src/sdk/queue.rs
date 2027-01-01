//! Byte queues that the SDK encoder reads from and writes to through its stream callbacks.

use std::ffi::c_void;
use std::ptr;
use std::slice;

use lzma_sdk_c_sys::{ISeqInStream, ISeqOutStream, SRes, SZ_ERROR_READ, SZ_OK};

use crate::error::{Error, Result};

use super::{InStreamCallbackPtr, OutStreamCallbackPtr};

/// Drains pending bytes from the input buffer into the output buffer.
///
/// # Arguments
///
/// - `pending`: The pending bytes to drain.
/// - `offset`: The offset into the pending bytes.
/// - `output`: The output buffer to write the drained bytes to.
///
/// # Returns
///
/// The number of bytes drained from the pending bytes.
pub(crate) fn drain_pending(pending: &[u8], offset: &mut usize, output: &mut [u8]) -> usize {
    let available = pending.len().saturating_sub(*offset);
    let to_write = available.min(output.len());
    if to_write != 0 {
        output[..to_write].copy_from_slice(&pending[*offset..*offset + to_write]);
        *offset += to_write;
    }
    to_write
}

/// Input that was accepted from the caller and not yet read by the SDK.
#[repr(C)]
pub(crate) struct InputQueue {
    /// Must stay the first field: the callback gets a pointer to it.
    vtable: ISeqInStream,
    data: Vec<u8>,
    /// Number of bytes at the start of `data` that the SDK has read.
    offset: usize,
    /// Number of bytes that the SDK may still read before it sees the end of the data.
    limit: u64,
    is_ended: bool,
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        Self {
            vtable: ISeqInStream {
                Read: Some(input_queue_read),
            },
            data: Vec::new(),
            offset: 0,
            limit: u64::MAX,
            is_ended: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.data.drain(..self.offset);
        self.offset = 0;
        self.data.try_reserve(bytes.len()).map_err(|_| Error::Mem)?;
        self.data.extend_from_slice(bytes);
        Ok(())
    }

    /// Makes room for `size` bytes, so that the queue does not grow while it holds no more.
    pub(crate) fn reserve(&mut self, size: usize) -> Result<()> {
        self.data.try_reserve_exact(size).map_err(|_| Error::Mem)
    }

    /// Makes the SDK see the end of the data after `limit` more bytes.
    pub(crate) fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    /// Makes the SDK see the end of the data after the bytes in the queue.
    pub(crate) fn end(&mut self) {
        self.is_ended = true;
    }

    /// Lets more data follow after [`Self::end`].
    pub(crate) fn restart(&mut self) {
        self.is_ended = false;
    }

    /// Frees the memory of the queue.
    pub(crate) fn clear(&mut self) {
        self.data = Vec::new();
        self.offset = 0;
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.data.capacity()
    }

    /// Copies up to `size` bytes to `buf`. Returns `None` if there are none now, but more may follow.
    ///
    /// # Safety
    ///
    /// `buf` must be valid for writes of `size` bytes.
    unsafe fn read(&mut self, buf: *mut u8, size: usize) -> Option<usize> {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let queued = &self.data[self.offset..];
        let count = size.min(limit).min(queued.len());
        if count == 0 && size != 0 && limit != 0 && !self.is_ended {
            return None;
        }

        // SAFETY: `count` is not larger than `queued` or `size`. The SDK's window is its own
        // allocation, so it does not overlap the queue.
        unsafe { ptr::copy_nonoverlapping(queued.as_ptr(), buf, count) };
        self.offset += count;
        self.limit -= count as u64;
        Some(count)
    }
}

/// `Read` callback of [`InputQueue`].
///
/// The SDK takes a read of zero bytes as the end of the data and never reads again. If the queue is
/// empty before the end, the callback returns an error instead.
unsafe extern "C" fn input_queue_read(
    stream: InStreamCallbackPtr,
    buf: *mut c_void,
    size: *mut usize,
) -> SRes {
    let stream = stream as *mut InputQueue;
    // SAFETY: `stream` is the pointer given to the SDK, which points to a whole `InputQueue`. The
    // queue is not used by Rust code while the SDK runs. `buf` has room for `*size` bytes.
    unsafe {
        match (*stream).read(buf.cast(), *size) {
            Some(count) => {
                *size = count;
                SZ_OK as SRes
            }
            None => {
                *size = 0;
                SZ_ERROR_READ as SRes
            }
        }
    }
}

/// Encoded output that waits for room in the caller's buffer.
#[repr(C)]
pub(crate) struct OutputQueue {
    /// Must stay the first field: the callback gets a pointer to it.
    vtable: ISeqOutStream,
    data: Vec<u8>,
    /// Number of bytes at the start of `data` that the caller has got.
    offset: usize,
    /// Number of bytes at the start of `data` that are free for a header, while the data is held.
    header_room: Option<usize>,
    is_out_of_memory: bool,
    /// Makes every write fail as if there was no memory.
    #[cfg(test)]
    pub(crate) fails: bool,
}

impl OutputQueue {
    pub(crate) fn new() -> Self {
        Self {
            vtable: ISeqOutStream {
                Write: Some(output_queue_write),
            },
            data: Vec::new(),
            offset: 0,
            header_room: None,
            is_out_of_memory: false,
            #[cfg(test)]
            fails: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.reserve(bytes.len())?;
        self.data.extend_from_slice(bytes);
        Ok(())
    }

    fn reserve(&mut self, count: usize) -> Result<()> {
        let is_reserved = self.data.try_reserve(count).is_ok();
        #[cfg(test)]
        let is_reserved = is_reserved && !self.fails;
        if !is_reserved {
            self.is_out_of_memory = true;
            return Err(Error::Mem);
        }
        Ok(())
    }

    /// Keeps back all bytes that are pushed until [`Self::release`]. The queue must be empty.
    ///
    /// `header_room` is the largest size of the header that goes before them.
    pub(crate) fn hold(&mut self, header_room: usize) -> Result<()> {
        debug_assert!(self.data.is_empty());
        self.reserve(header_room)?;
        self.data.resize(header_room, 0);
        self.header_room = Some(header_room);
        Ok(())
    }

    /// Puts `header` before the bytes kept back and lets the caller have them.
    pub(crate) fn release(&mut self, header: &[u8]) {
        if let Some(header_room) = self.header_room.take() {
            self.offset = header_room - header.len();
            self.data[self.offset..header_room].copy_from_slice(header);
        }
    }

    /// Moves bytes to `output` and returns their number.
    pub(crate) fn drain(&mut self, output: &mut [u8]) -> usize {
        if self.is_empty() {
            return 0;
        }
        let written = drain_pending(&self.data, &mut self.offset, output);
        if self.is_empty() {
            self.data.clear();
            self.offset = 0;
        }
        written
    }

    /// Whether there are no bytes for the caller. Bytes that are kept back do not count.
    pub(crate) fn is_empty(&self) -> bool {
        self.header_room.is_some() || self.offset == self.data.len()
    }

    /// Returns the number of bytes in the queue, with the ones that are kept back.
    pub(crate) fn len(&self) -> usize {
        self.data.len() - self.offset
    }

    /// Whether a write has failed because there was no memory for it. The SDK only reports that the
    /// write has failed.
    pub(crate) fn is_out_of_memory(&self) -> bool {
        self.is_out_of_memory
    }

    /// Frees the memory of the queue.
    pub(crate) fn clear(&mut self) {
        self.data = Vec::new();
        self.offset = 0;
        self.header_room = None;
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.data.capacity()
    }
}

/// `Write` callback of [`OutputQueue`]. Returns the number of bytes written.
unsafe extern "C" fn output_queue_write(
    stream: OutStreamCallbackPtr,
    buf: *const c_void,
    size: usize,
) -> usize {
    if size == 0 {
        return 0;
    }

    let stream = stream as *mut OutputQueue;
    // SAFETY: `stream` is the pointer given to the SDK, which points to a whole `OutputQueue`. The
    // queue is not used by Rust code while the SDK runs. `buf` is not null, because `size` is not
    // zero, and holds `size` bytes.
    let result = unsafe { (*stream).push(slice::from_raw_parts(buf.cast(), size)) };
    if result.is_ok() {
        size
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use lzma_sdk_c_sys::{SZ_ERROR_READ, SZ_OK};

    use super::{input_queue_read, InputQueue, OutputQueue};

    /// Reads like the SDK does. Returns the bytes, or the error code.
    fn read(queue: &mut InputQueue, mut size: usize) -> Result<Vec<u8>, i32> {
        let mut buffer = vec![0_u8; size];
        // SAFETY: `queue` and `size` are live, and `buffer` has `size` bytes.
        let code = unsafe {
            input_queue_read(
                (&raw mut *queue).cast(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        buffer.truncate(size);
        if code == SZ_OK as i32 {
            Ok(buffer)
        } else {
            Err(code)
        }
    }

    #[test]
    fn an_empty_queue_is_an_error_until_the_input_ends() {
        let mut queue = InputQueue::new();
        assert_eq!(read(&mut queue, 4), Err(SZ_ERROR_READ as i32));

        queue.push(b"abcdef").unwrap();
        assert_eq!(read(&mut queue, 4).unwrap(), b"abcd");
        queue.push(b"gh").unwrap();
        assert_eq!(read(&mut queue, 9).unwrap(), b"efgh");
        assert_eq!(read(&mut queue, 4), Err(SZ_ERROR_READ as i32));

        queue.end();
        assert_eq!(read(&mut queue, 4).unwrap(), b"");
    }

    #[test]
    fn a_limit_ends_the_data_before_the_queue_is_empty() {
        let mut queue = InputQueue::new();
        queue.push(b"abcdef").unwrap();
        queue.set_limit(4);
        assert_eq!(read(&mut queue, 9).unwrap(), b"abcd");
        assert_eq!(read(&mut queue, 9).unwrap(), b"");

        queue.set_limit(4);
        assert_eq!(read(&mut queue, 9).unwrap(), b"ef");
        assert_eq!(read(&mut queue, 9), Err(SZ_ERROR_READ as i32));
    }

    #[test]
    fn held_output_waits_for_its_header() {
        let mut queue = OutputQueue::new();
        let mut output = [0_u8; 8];
        for _ in 0..2 {
            queue.hold(16).unwrap();
            queue.push(b"data").unwrap();
            assert!(queue.is_empty());
            assert_eq!(queue.drain(&mut output), 0);

            queue.release(b"head:");
            assert_eq!(queue.len(), 9);
            assert_eq!(queue.drain(&mut output), 8);
            assert_eq!(&output, b"head:dat");
            assert_eq!(queue.drain(&mut output), 1);
            assert_eq!(output[0], b'a');
            assert!(queue.is_empty());
        }
    }
}
