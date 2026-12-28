//! Seekable input with a lookahead buffer, as the archive reader of the SDK needs it.

use std::any::Any;
use std::ffi::c_void;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::slice;

use lzma_sdk_c_sys::{
    ESzSeek, ESzSeek_SZ_SEEK_CUR, ESzSeek_SZ_SEEK_END, ESzSeek_SZ_SEEK_SET, ISeekInStream, Int64,
    SRes, SZ_ERROR_PARAM, SZ_ERROR_READ, SZ_OK,
};

/// Callback pointer type for seekable input streams.
#[cfg(feature = "sdk-16-04")]
type SeekInStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
type SeekInStreamCallbackPtr = *const ISeekInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type SeekInStreamCallbackPtr = lzma_sdk_c_sys::ISeekInStreamPtr;

/// FFI pointer for look-in-stream vtable.
#[cfg(any(feature = "sdk-16-04", feature = "sdk-19-00"))]
type LookInStreamApiPtr = *mut lzma_sdk_c_sys::ILookInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type LookInStreamApiPtr = lzma_sdk_c_sys::ILookInStreamPtr;

/// SDK struct that adds the lookahead buffer to a seekable stream. Its vtable is the first field.
#[cfg(feature = "sdk-16-04")]
type SdkLookStream = lzma_sdk_c_sys::CLookToRead;
#[cfg(not(feature = "sdk-16-04"))]
type SdkLookStream = lzma_sdk_c_sys::CLookToRead2;

/// Size of the lookahead buffer. SDK 16.04 has a buffer inside its struct.
#[cfg(not(feature = "sdk-16-04"))]
const LOOK_BUFFER_SIZE: usize = 1 << 18;

/// Largest read passed to the reader at once.
///
/// The SDK asks for all the bytes it still needs, and the buffer is zeroed before each read. Without
/// a limit, a reader that returns little data at a time would make that cost quadratic.
const MAX_READ_SIZE: usize = 1 << 18;

/// Marker trait ensuring a type is suitable for our stream wrappers: must support Read, Seek, and
/// Send (which is required for safe boxing and FFI boundaries).
pub(crate) trait ReadSeek: Read + Seek + Send {}
impl<T> ReadSeek for T where T: Read + Seek + Send {}

/// Adapter struct providing an `ISeekInStream` implementation over any dynamically boxed type that
/// implements `Read + Seek + Send`.
#[repr(C)]
struct SeekInStream {
    /// LZMA vtable with pointers to our callbacks
    vtable: ISeekInStream,
    /// Boxed trait object for user data source
    reader: Box<dyn ReadSeek>,
    /// Allows tracking most recent error, for diagnosis after SDK operations
    last_error_kind: Option<io::ErrorKind>,
    /// Panic caught in `reader`. It must not unwind through the C code.
    panic: Option<Box<dyn Any + Send>>,
}

impl SeekInStream {
    /// Wrap a boxed ReadSeek-compatible object for use as a seekable LZMA input source.
    fn new(reader: Box<dyn ReadSeek>) -> Self {
        Self {
            vtable: ISeekInStream {
                Read: Some(seek_in_stream_read),
                Seek: Some(seek_in_stream_seek),
            },
            reader,
            last_error_kind: None,
            panic: None,
        }
    }

    /// Runs `action` on the reader and returns its value or the SDK status of the failure.
    ///
    /// Keeps the error kind or the panic for the caller of the SDK.
    fn call_reader<T>(
        &mut self,
        action: impl FnOnce(&mut dyn ReadSeek) -> Result<T, io::ErrorKind>,
    ) -> Result<T, SRes> {
        let reader = &mut *self.reader;
        match panic::catch_unwind(AssertUnwindSafe(|| action(reader))) {
            Ok(Ok(value)) => {
                self.last_error_kind = None;
                Ok(value)
            }
            Ok(Err(kind)) => {
                self.last_error_kind = Some(kind);
                Err(SZ_ERROR_READ as SRes)
            }
            Err(payload) => {
                self.panic = Some(payload);
                Err(SZ_ERROR_READ as SRes)
            }
        }
    }
}

/// Reads into `target`, retrying when the call is interrupted.
///
/// `Read` is a safe trait, so a count larger than `target` is possible and is reported as an error.
fn read_once(reader: &mut dyn ReadSeek, target: &mut [u8]) -> Result<usize, io::ErrorKind> {
    loop {
        match reader.read(target) {
            Ok(read) if read <= target.len() => return Ok(read),
            Ok(_) => return Err(io::ErrorKind::InvalidData),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.kind()),
        }
    }
}

/// The "read" callback for LZMA ISeekInStream, called by SDK input routines.
///
/// Updates `*size` with the number of actual bytes read and tracks errors for subsequent inspection.
///
/// # Arguments
///
/// * `stream` - points to our wrapped `SeekInStream` (possibly cast by ABI)
/// * `buf` - pointer to C buffer where bytes must be written
/// * `size` - pointer to input/output variable: the requested byte count, set to bytes actually read
///
/// # Returns
///
/// Returns SZ_OK if read finished (could be less than requested, if at end).
unsafe extern "C" fn seek_in_stream_read(
    stream: SeekInStreamCallbackPtr,
    buf: *mut c_void,
    size: *mut usize,
) -> SRes {
    // SAFETY: `stream` is the `realStream` pointer made from the whole `SeekInStream` in
    // `LookStream::new`, and nothing else uses the struct while the SDK runs.
    let stream = unsafe { &mut *(stream as *mut SeekInStream) };

    // SAFETY: `size` points to a variable of the SDK caller.
    let requested = unsafe { *size }.min(MAX_READ_SIZE);
    let target = if requested == 0 {
        &mut []
    } else {
        // SAFETY: `buf` is valid for writes of `*size` bytes, and `requested` is not larger. The SDK
        // does not initialize it, so it is zeroed before the slice is made.
        unsafe {
            ptr::write_bytes(buf.cast::<u8>(), 0, requested);
            slice::from_raw_parts_mut(buf.cast::<u8>(), requested)
        }
    };

    let result = stream.call_reader(|reader| read_once(reader, target));
    // SAFETY: As above.
    unsafe {
        *size = *result.as_ref().unwrap_or(&0);
    }
    result.err().unwrap_or(SZ_OK as SRes)
}

/// The "seek" callback for LZMA ISeekInStream, called by SDK for random access.
///
/// # Arguments
///
/// * `stream` - points to our wrapped `SeekInStream` (possibly cast by ABI)
/// * `pos` - pointer to C parameter: the offset to seek to
/// * `origin` - C enum for seek origin
///
/// # Returns
///
/// Returns SZ_OK if seek finished (could be less than requested, if at end).
unsafe extern "C" fn seek_in_stream_seek(
    stream: SeekInStreamCallbackPtr,
    pos: *mut Int64,
    origin: ESzSeek,
) -> SRes {
    // SAFETY: Same as in `seek_in_stream_read`.
    let stream = unsafe { &mut *(stream as *mut SeekInStream) };

    // SAFETY: `pos` points to a variable of the SDK caller.
    let offset = unsafe { *pos };
    // Convert C enum for seek origin to Rust's SeekFrom, checking inputs as needed.
    let seek_from = match origin {
        value if value == ESzSeek_SZ_SEEK_SET => u64::try_from(offset).ok().map(SeekFrom::Start),
        value if value == ESzSeek_SZ_SEEK_CUR => Some(SeekFrom::Current(offset)),
        value if value == ESzSeek_SZ_SEEK_END => Some(SeekFrom::End(offset)),
        _ => None,
    };
    let Some(seek_from) = seek_from else {
        stream.last_error_kind = Some(io::ErrorKind::InvalidInput);
        return SZ_ERROR_PARAM as SRes;
    };

    let result = stream.call_reader(|reader| reader.seek(seek_from).map_err(|error| error.kind()));
    match result.map(i64::try_from) {
        Ok(Ok(position)) => {
            // SAFETY: As above.
            unsafe {
                *pos = position;
            }
            SZ_OK as SRes
        }
        Ok(Err(_)) => {
            stream.last_error_kind = Some(io::ErrorKind::InvalidInput);
            SZ_ERROR_PARAM as SRes
        }
        Err(code) => code,
    }
}

/// Heap storage of [`LookStream`]. `look_stream` has pointers to the other fields.
struct LookStreamState {
    /// Our Rust->FFI adapter for Read+Seek
    seek_stream: SeekInStream,
    /// LZMA's internal buffering object
    look_stream: SdkLookStream,
    /// Internal buffer for lookahead reads
    #[cfg(not(feature = "sdk-16-04"))]
    look_buffer: Vec<u8>,
}

/// Buffered lookahead stream adapter bridging a standard Rust Read+Seek source with the SDK's
/// lookahead ("LookToRead") stream APIs.
///
/// The state is kept as a raw pointer and not as a `Box`: moving a `Box` would invalidate the
/// pointers that the SDK holds into it.
pub(crate) struct LookStream {
    /// Owned allocation from a leaked `Box`, freed in `Drop`.
    state: NonNull<LookStreamState>,
}

impl LookStream {
    /// Creates a lookahead stream for the native decoder.
    pub(crate) fn new(reader: Box<dyn ReadSeek>) -> Self {
        let state = Box::new(LookStreamState {
            seek_stream: SeekInStream::new(reader),
            // SAFETY: The struct has only integers, nullable pointers and optional callbacks, for
            // which zero is valid.
            look_stream: unsafe { std::mem::zeroed() },
            #[cfg(not(feature = "sdk-16-04"))]
            look_buffer: vec![0_u8; LOOK_BUFFER_SIZE],
        });
        let state = NonNull::from(Box::leak(state));

        let raw = state.as_ptr();
        // SAFETY: `raw` points to the live state. All pointers stored for the SDK are derived from
        // it, and the state does not move until `Drop` frees it.
        unsafe {
            let look_stream = &raw mut (*raw).look_stream;
            (*look_stream).realStream = (&raw mut (*raw).seek_stream).cast();
            #[cfg(feature = "sdk-16-04")]
            lzma_sdk_c_sys::LookToRead_CreateVTable(look_stream, 0);
            #[cfg(not(feature = "sdk-16-04"))]
            {
                (*look_stream).buf = (*raw).look_buffer.as_mut_ptr();
                (*look_stream).bufSize = LOOK_BUFFER_SIZE;
                lzma_sdk_c_sys::LookToRead2_CreateVTable(look_stream, 0);
            }
        }

        Self { state }
    }

    /// Return a pointer to the LZMA-compatible lookahead interface,
    /// suitable for native decoder consumption.
    pub(crate) fn as_ptr(&mut self) -> LookInStreamApiPtr {
        // SAFETY: `state` points to a live allocation owned by `self`.
        unsafe { (&raw mut (*self.state.as_ptr()).look_stream).cast() }
    }

    /// Expose the most recent I/O error, if present, from the underlying seekable reader.
    pub(crate) fn last_error_kind(&self) -> Option<io::ErrorKind> {
        // SAFETY: `state` is live, and the SDK does not use it between calls.
        unsafe { (*self.state.as_ptr()).seek_stream.last_error_kind }
    }

    /// Forgets the I/O error of an earlier SDK call.
    pub(crate) fn clear_last_error(&mut self) {
        // SAFETY: Same as in `last_error_kind`.
        unsafe {
            (*self.state.as_ptr()).seek_stream.last_error_kind = None;
        }
    }

    /// Takes the panic caught in the reader during the last SDK call.
    pub(crate) fn take_panic(&mut self) -> Option<Box<dyn Any + Send>> {
        // SAFETY: Same as in `last_error_kind`, and `&mut self` makes the access exclusive.
        unsafe { (*self.state.as_ptr()).seek_stream.panic.take() }
    }
}

impl Drop for LookStream {
    fn drop(&mut self) {
        // SAFETY: `state` came from a `Box` in `new` and is freed only here.
        drop(unsafe { Box::from_raw(self.state.as_ptr()) });
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Seek, SeekFrom};
    use std::sync::{Arc, Mutex};

    use lzma_sdk_c_sys::{SRes, SZ_OK};

    use super::{seek_in_stream_read, SeekInStream, MAX_READ_SIZE};

    /// Reader that keeps the length of each buffer and whether it was zeroed, and writes one byte.
    struct RecordingReader {
        buffers: Arc<Mutex<Vec<(usize, bool)>>>,
    }

    impl Read for RecordingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let zeroed = buf.iter().all(|byte| *byte == 0);
            self.buffers.lock().unwrap().push((buf.len(), zeroed));
            buf[0] = 1;
            Ok(1)
        }
    }

    impl Seek for RecordingReader {
        fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn reader_gets_a_zeroed_buffer_of_limited_size() {
        let buffers = Arc::new(Mutex::new(Vec::new()));
        let mut stream = SeekInStream::new(Box::new(RecordingReader {
            buffers: Arc::clone(&buffers),
        }));

        for requested in [32, MAX_READ_SIZE + 1] {
            let mut buf = vec![0x5a_u8; requested];
            let mut size = requested;
            // SAFETY: `stream` is a live `SeekInStream`, and `buf` has room for `size` bytes.
            let code = unsafe {
                seek_in_stream_read((&raw mut stream).cast(), buf.as_mut_ptr().cast(), &mut size)
            };
            assert_eq!(code, SZ_OK as SRes);
            assert_eq!(size, 1);
            assert_eq!(buf[0], 1);
        }

        assert_eq!(
            *buffers.lock().unwrap(),
            [(32, true), (MAX_READ_SIZE, true)]
        );
    }
}
