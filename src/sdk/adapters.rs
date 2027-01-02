//! Stream callbacks of the SDK over slices and vectors.
//!
//! The vtable is the first field of each struct, because the SDK passes back a pointer to it.

use std::ffi::c_void;
use std::ptr;
use std::slice;

use lzma_sdk_c_sys::{ISeqInStream, ISeqOutStream, SRes, SZ_OK};

use super::{InStreamCallbackPtr, OutStreamCallbackPtr};

/// Pointer to an input stream in this SDK version.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type InStreamApiPtr = *mut ISeqInStream;
#[cfg(feature = "sdk-19-00")]
type InStreamApiPtr = *mut ISeqInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type InStreamApiPtr = lzma_sdk_c_sys::ISeqInStreamPtr;

/// Pointer to an output stream in this SDK version.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type OutStreamApiPtr = *mut ISeqOutStream;
#[cfg(feature = "sdk-19-00")]
type OutStreamApiPtr = *mut ISeqOutStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type OutStreamApiPtr = lzma_sdk_c_sys::ISeqOutStreamPtr;

/// Input stream of the SDK over a slice.
#[repr(C)]
pub struct SliceInStream {
    /// Must stay the first field: the callback gets a pointer to it.
    vtable: ISeqInStream,
    data: *const u8,
    len: usize,
    /// Offset of the next read.
    pos: usize,
}

// Newer SDK versions need it only in tests.
#[cfg_attr(
    not(any(test, feature = "sdk-9-20", feature = "sdk-16-04")),
    allow(dead_code)
)]
impl SliceInStream {
    /// Creates a stream over `data`, which must outlive it.
    pub fn new(data: &[u8]) -> Self {
        Self {
            vtable: ISeqInStream {
                Read: Some(slice_in_stream_read),
            },
            data: data.as_ptr(),
            len: data.len(),
            pos: 0,
        }
    }

    /// Returns the stream for the SDK. The callback changes the whole struct through this pointer,
    /// not only the vtable.
    pub fn as_ptr(&mut self) -> InStreamApiPtr {
        (&raw mut *self).cast()
    }
}

/// `Read` callback of [`SliceInStream`]. Copies up to `*size` bytes to `buf` and sets `*size` to
/// their number, which is 0 at the end.
unsafe extern "C" fn slice_in_stream_read(
    stream: InStreamCallbackPtr,
    buf: *mut c_void,
    size: *mut usize,
) -> SRes {
    // The type of the parameter depends on the SDK version.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let stream = stream.cast::<SliceInStream>();
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    let stream = stream.cast_mut().cast::<SliceInStream>();

    // SAFETY: `size` points to a variable of the SDK caller.
    let requested = unsafe { *size };

    // SAFETY: `stream` is the pointer given to the SDK, which points to a whole `SliceInStream`. Rust
    // code does not use it while the SDK runs.
    let remaining = unsafe { (*stream).len - (*stream).pos };

    let count = remaining.min(requested);
    if count != 0 {
        // SAFETY: `count` is not larger than the rest of the slice, which outlives the stream, or than
        // `*size`, for which `buf` has room. The buffer is memory of the SDK, so they do not overlap.
        unsafe {
            ptr::copy_nonoverlapping((*stream).data.add((*stream).pos), buf.cast::<u8>(), count);
        }
    }

    // SAFETY: Both pointers are valid as above.
    unsafe {
        (*stream).pos += count;
        *size = count;
    }
    SZ_OK as i32
}

/// Output stream of the SDK over a vector.
#[repr(C)]
pub struct VecOutStream {
    /// Must stay the first field: the callback gets a pointer to it.
    vtable: ISeqOutStream,
    output: *mut Vec<u8>,
    is_out_of_memory: bool,
}

impl VecOutStream {
    /// Creates a stream that appends to `output`, which must outlive it.
    pub fn new(output: &mut Vec<u8>) -> Self {
        Self {
            vtable: ISeqOutStream {
                Write: Some(vec_out_stream_write),
            },
            output,
            is_out_of_memory: false,
        }
    }

    /// Whether a write has failed because there was no memory for it. The SDK only reports that the
    /// write has failed.
    pub fn is_out_of_memory(&self) -> bool {
        self.is_out_of_memory
    }

    /// Returns the stream for the SDK. The callback uses the whole struct through this pointer, not
    /// only the vtable.
    pub fn as_ptr(&mut self) -> OutStreamApiPtr {
        (&raw mut *self).cast()
    }
}

/// `Write` callback of [`VecOutStream`]. Returns the number of bytes written, which is 0 if there
/// is not enough memory.
///
/// # Safety
///
/// The vector must outlive the use by the SDK and must not overlap `buf`.
unsafe extern "C" fn vec_out_stream_write(
    stream: OutStreamCallbackPtr,
    buf: *const c_void,
    size: usize,
) -> usize {
    if size == 0 {
        return 0;
    }

    // The type of the parameter depends on the SDK version.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let stream = stream.cast::<VecOutStream>();
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    let stream = stream.cast_mut().cast::<VecOutStream>();

    // SAFETY: `buf` is not null, because `size` is not zero, and holds `size` bytes.
    let bytes = unsafe { slice::from_raw_parts(buf.cast::<u8>(), size) };

    // SAFETY: `stream` points to a whole `VecOutStream`, and its vector outlives it. Rust code uses
    // neither of them while the SDK runs.
    let (output, is_out_of_memory) =
        unsafe { (&mut *(*stream).output, &mut (*stream).is_out_of_memory) };
    let is_reserved = output.try_reserve(size).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::testing::alloc::take_allocation();
    if !is_reserved {
        *is_out_of_memory = true;
        return 0;
    }
    output.extend_from_slice(bytes);
    size
}

#[cfg(test)]
mod tests {
    use super::{vec_out_stream_write, VecOutStream};
    use crate::testing::alloc::without_memory;

    #[test]
    fn a_write_without_memory_is_remembered() {
        let mut output = Vec::new();
        let mut stream = VecOutStream::new(&mut output);
        let raw = stream.as_ptr();
        // SAFETY: `raw` points to a live `VecOutStream`, and the bytes are live too.
        let write = |bytes: &[u8]| unsafe {
            vec_out_stream_write(raw as _, bytes.as_ptr().cast(), bytes.len())
        };

        assert_eq!(write(b"abc"), 3);
        assert_eq!(without_memory(|| write(b"def")), 0);
        assert!(stream.is_out_of_memory());
        assert_eq!(output, b"abc");
    }
}
