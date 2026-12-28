//! Allocator for tests that need the SDK to run out of memory.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type AllocCallbackPtr = *mut c_void;
#[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
type AllocCallbackPtr = *const lzma_sdk_c_sys::ISzAlloc;

thread_local! {
    static OUT_OF_MEMORY: Cell<bool> = const { Cell::new(false) };
}

static ALLOC: lzma_sdk_c_sys::ISzAlloc = lzma_sdk_c_sys::ISzAlloc {
    Alloc: Some(sz_alloc),
    Free: Some(sz_free),
};

/// Returns the default allocator with a switch to make it fail.
pub(crate) fn alloc() -> *mut lzma_sdk_c_sys::ISzAlloc {
    (&raw const ALLOC).cast_mut()
}

/// Runs `action` while every SDK allocation on this thread fails.
///
/// The XZ encoder does not use this allocator.
pub(crate) fn without_memory<T>(action: impl FnOnce() -> T) -> T {
    OUT_OF_MEMORY.set(true);
    let result = action();
    OUT_OF_MEMORY.set(false);
    result
}

unsafe extern "C" fn sz_alloc(p: AllocCallbackPtr, size: usize) -> *mut c_void {
    if OUT_OF_MEMORY.get() {
        return ptr::null_mut();
    }

    // SAFETY: `default_alloc` points to a static, and its callback ignores `p`.
    unsafe {
        let alloc = (*lzma_sdk_c_sys::default_alloc())
            .Alloc
            .expect("the default allocator sets both callbacks");
        alloc(p, size)
    }
}

unsafe extern "C" fn sz_free(_p: AllocCallbackPtr, address: *mut c_void) {
    // SAFETY: `address` is null or came from `sz_alloc`, which uses the default allocator.
    unsafe { lzma_sdk_c_sys::free_with_default_alloc(address) }
}
