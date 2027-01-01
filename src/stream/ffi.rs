//! # FFI Adapters for LZMA Stream Interfaces
//!
//! This module provides Rust implementations that act as bridges ("adapters") for
//! callback-based stream interfaces required by the C-based LZMA SDK.

use std::ffi::c_void;
use std::ptr;
use std::slice;

use lzma_sdk_c_sys::{ISeqInStream, ISeqOutStream, SRes, SZ_OK};

/// FFI handle types for matching SDK variations (input).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type InStreamApiPtr = *mut ISeqInStream;
#[cfg(feature = "sdk-19-00")]
type InStreamApiPtr = *mut ISeqInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type InStreamApiPtr = lzma_sdk_c_sys::ISeqInStreamPtr;

/// FFI handle types for matching SDK variations (output).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type OutStreamApiPtr = *mut ISeqOutStream;
#[cfg(feature = "sdk-19-00")]
type OutStreamApiPtr = *mut ISeqOutStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type OutStreamApiPtr = lzma_sdk_c_sys::ISeqOutStreamPtr;

/// Callback pointer types for different SDK versions (input).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
pub(super) type InStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
pub(super) type InStreamCallbackPtr = *const ISeqInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
pub(super) type InStreamCallbackPtr = lzma_sdk_c_sys::ISeqInStreamPtr;

/// Callback pointer types for different SDK versions (output).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
pub(super) type OutStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
pub(super) type OutStreamCallbackPtr = *const ISeqOutStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
pub(super) type OutStreamCallbackPtr = lzma_sdk_c_sys::ISeqOutStreamPtr;

/// FFI-safe struct adapter to present an immutable `[u8]` slice as a C-style LZMA
/// ISeqInStream input source.
#[repr(C)]
pub(crate) struct SliceInStream {
    /// the FFI vtable as understood by LZMA
    vtable: ISeqInStream,
    /// Pointer to the base data of the slice
    data: *const u8,
    /// Total number of bytes in slice
    len: usize,
    /// Current offset into the slice (where the next read will begin)
    pos: usize,
}

// Newer SDK versions need it only in tests.
#[cfg_attr(
    not(any(test, feature = "sdk-9-20", feature = "sdk-16-04")),
    allow(dead_code)
)]
impl SliceInStream {
    /// Construct a new FFI stream adapter for a byte slice.
    ///
    /// # Arguments
    ///
    /// * `data` - The byte slice to wrap as an input stream.
    ///
    /// # Returns
    ///
    /// A new [`SliceInStream`] instance wrapping the provided byte slice.
    pub(crate) fn new(data: &[u8]) -> Self {
        Self {
            vtable: ISeqInStream {
                Read: Some(slice_in_stream_read),
            },
            data: data.as_ptr(),
            len: data.len(),
            pos: 0,
        }
    }

    /// Get a raw vtable pointer suitable for passing to SDK,
    /// casting through the type alias set by feature configuration.
    ///
    /// The callback changes the whole struct through this pointer, not only the vtable.
    pub(crate) fn as_ptr(&mut self) -> InStreamApiPtr {
        (&raw mut *self).cast()
    }
}

/// Callback implementation for the LZMA "Read" operation for `SliceInStream`.
///
/// Copies up to the requested number of bytes from the slice to C memory;
/// advances cursor, and writes the actual amount read back to the SDK.
///
/// # Arguments
///
/// * `stream` - points to our wrapped `SliceInStream` (possibly cast by ABI)
/// * `buf` - pointer to C buffer where bytes must be written
/// * `size` - pointer to input/output variable: the requested byte count, set to bytes actually read
///
/// # Returns
///
/// Returns SZ_OK if read finished (could be less than requested, if at end).
unsafe extern "C" fn slice_in_stream_read(
    stream: InStreamCallbackPtr,
    buf: *mut c_void,
    size: *mut usize,
) -> SRes {
    // SDK provides variant ABI pointer types per version: convert to &mut SliceInStream.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let stream = stream.cast::<SliceInStream>();
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    let stream = stream.cast_mut().cast::<SliceInStream>();

    // Fetch the number of bytes requested by SDK.
    let requested = unsafe { *size };

    // Compute bytes remaining from current "pos" to end of slice.
    let remaining = unsafe { (*stream).len - (*stream).pos };

    let count = remaining.min(requested);
    if count != 0 {
        // Copy bytes from the slice data to the requested C buffer.
        unsafe {
            ptr::copy_nonoverlapping((*stream).data.add((*stream).pos), buf.cast::<u8>(), count);
        }
    }

    // Advance position and commit the actual count read.
    unsafe {
        (*stream).pos += count;
        *size = count;
    }
    SZ_OK as i32
}

/// Adapter to present a mutable `Vec<u8>` as a C-style output stream (`ISeqOutStream`).
#[repr(C)]
pub(crate) struct VecOutStream {
    /// SDK output stream vtable with Rust callback
    vtable: ISeqOutStream,
    /// Pointer to a Vec<u8> that receives the written bytes
    output: *mut Vec<u8>,
    is_out_of_memory: bool,
}

impl VecOutStream {
    /// Construct a new `VecOutStream` adapter wrapping a mutable `Vec<u8>`.
    ///
    /// # Arguments
    ///
    /// * `output` - The mutable `Vec<u8>` to wrap as an output stream.
    ///
    /// # Returns
    ///
    /// A new [`VecOutStream`] instance wrapping the provided mutable `Vec<u8>`.
    pub(crate) fn new(output: &mut Vec<u8>) -> Self {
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
    pub(crate) fn is_out_of_memory(&self) -> bool {
        self.is_out_of_memory
    }

    /// Return the vtable pointer as needed for FFI, applying type alias for SDK version.
    ///
    /// The callback uses the whole struct through this pointer, not only the vtable.
    pub(crate) fn as_ptr(&mut self) -> OutStreamApiPtr {
        (&raw mut *self).cast()
    }
}

/// Write callback for the LZMA SDK, as used with `VecOutStream`.
///
/// # Arguments
///
/// * `stream` - points to our wrapped `VecOutStream` (possibly cast by ABI)
/// * `buf` - pointer to C buffer where bytes must be written
/// * `size` - number of bytes to write
///
/// # Returns
///
/// Returns the number of bytes written, which is 0 if there is not enough memory.
///
/// # Safety
///
/// The output vector pointer must outlive the FFI use and must not alias with slices from
/// the input SDK buffers.
unsafe extern "C" fn vec_out_stream_write(
    stream: OutStreamCallbackPtr,
    buf: *const c_void,
    size: usize,
) -> usize {
    if size == 0 {
        return 0;
    }

    // Per-SDK ABI variances: turn user pointer into `&mut VecOutStream`
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let stream = stream.cast::<VecOutStream>();
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    let stream = stream.cast_mut().cast::<VecOutStream>();

    // Turn the (void*, size) buffer into a Rust slice view.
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
