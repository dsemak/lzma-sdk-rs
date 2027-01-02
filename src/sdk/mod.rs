//! What all calls of the SDK need: its allocator, its CRC tables and its stream callbacks.

mod adapters;
mod queue;

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
use std::ffi::c_void;

#[cfg(feature = "sdk-19-00")]
use lzma_sdk_c_sys::{ISeqInStream, ISeqOutStream};

#[cfg(test)]
pub use crate::testing::alloc::alloc;

#[cfg(any(test, feature = "sdk-9-20", feature = "sdk-16-04"))]
pub use adapters::SliceInStream;
pub use adapters::VecOutStream;
pub use queue::{drain_pending, InputQueue, OutputQueue};

/// Stream pointer that the `Read` callback gets with this SDK version.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type InStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
type InStreamCallbackPtr = *const ISeqInStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type InStreamCallbackPtr = lzma_sdk_c_sys::ISeqInStreamPtr;

/// Stream pointer that the `Write` callback gets with this SDK version.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type OutStreamCallbackPtr = *mut c_void;
#[cfg(feature = "sdk-19-00")]
type OutStreamCallbackPtr = *const ISeqOutStream;
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
type OutStreamCallbackPtr = lzma_sdk_c_sys::ISeqOutStreamPtr;

/// Returns the default allocator of the SDK, which is a static.
#[cfg(not(test))]
pub fn alloc() -> *mut lzma_sdk_c_sys::ISzAlloc {
    lzma_sdk_c_sys::default_alloc()
}

/// Fills the CRC tables of the SDK, which the checksums and the `.xz` and `.7z` code need.
pub fn initialize_xz_crc_tables() {
    lzma_sdk_c_sys::initialize_xz_crc_tables()
}
