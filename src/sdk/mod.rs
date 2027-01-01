//! What all calls of the SDK need: its allocator, its CRC tables and its stream callbacks.

mod adapters;
mod queue;

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
use std::ffi::c_void;

#[cfg(feature = "sdk-19-00")]
use lzma_sdk_c_sys::{ISeqInStream, ISeqOutStream};

#[cfg(test)]
pub(crate) use crate::testing::alloc::alloc;

#[cfg(any(test, feature = "sdk-9-20", feature = "sdk-16-04"))]
pub(crate) use adapters::SliceInStream;
pub(crate) use adapters::VecOutStream;
pub(crate) use queue::{drain_pending, InputQueue, OutputQueue};

/// Callback pointer types for different SDK versions (input).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type InStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
type InStreamCallbackPtr = *const ISeqInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type InStreamCallbackPtr = lzma_sdk_c_sys::ISeqInStreamPtr;

/// Callback pointer types for different SDK versions (output).
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type OutStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
type OutStreamCallbackPtr = *const ISeqOutStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type OutStreamCallbackPtr = lzma_sdk_c_sys::ISeqOutStreamPtr;

/// Returns a pointer to the SDK's default memory allocator.
///
/// # Safety
///
/// The returned pointer is expected to remain valid
/// for the lifetime of all LZMA SDK operations in the process.
#[cfg(not(test))]
pub(crate) fn alloc() -> *mut lzma_sdk_c_sys::ISzAlloc {
    lzma_sdk_c_sys::default_alloc()
}

/// Ensures that the XZ CRC tables are initialized in the SDK.
///
/// Should be called before any calls to checksum or decode using XZ format.
pub(crate) fn initialize_xz_crc_tables() {
    lzma_sdk_c_sys::initialize_xz_crc_tables()
}
