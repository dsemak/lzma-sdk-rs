//! Allocators for tests that need to run out of memory or measure it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr;

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type AllocCallbackPtr = *mut c_void;
#[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
type AllocCallbackPtr = *const lzma_sdk_c_sys::ISzAlloc;

thread_local! {
    /// Number of allocations that still succeed.
    static ALLOCATIONS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Size of all SDK allocations so far.
    static ALLOCATED_SIZE: Cell<usize> = const { Cell::new(0) };
    /// Size from which SDK allocations fail.
    static REFUSED_SIZE: Cell<usize> = const { Cell::new(usize::MAX) };
    static IS_MEASURING: Cell<bool> = const { Cell::new(false) };
    /// Memory in use since the start of the measurement. Freeing older memory can make it negative.
    static USED_SIZE: Cell<isize> = const { Cell::new(0) };
    static MAX_USED_SIZE: Cell<isize> = const { Cell::new(0) };
    /// Address and size of the SDK allocations, because the SDK frees them without the size.
    static SDK_ALLOCATIONS: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

/// The system allocator with a counter for each thread.
struct CountingAllocator;

// SAFETY: All calls go to the system allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add_used_size(layout.size() as isize);
        // SAFETY: The caller keeps the rules of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        add_used_size(-(layout.size() as isize));
        // SAFETY: `pointer` comes from `System`, because `alloc` returns no other pointers.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static COUNTING_ALLOCATOR: CountingAllocator = CountingAllocator;

fn add_used_size(size: isize) {
    if IS_MEASURING.get() {
        let used = USED_SIZE.get() + size;
        USED_SIZE.set(used);
        MAX_USED_SIZE.set(MAX_USED_SIZE.get().max(used));
    }
}

/// Runs `action` and returns the most memory that this thread has used at one time for it, in Rust and
/// in the SDK.
pub(crate) fn measure_memory<T>(action: impl FnOnce() -> T) -> (T, u64) {
    SDK_ALLOCATIONS.with_borrow_mut(|allocations| {
        allocations.clear();
        allocations.reserve(64);
    });
    USED_SIZE.set(0);
    MAX_USED_SIZE.set(0);
    IS_MEASURING.set(true);
    let result = action();
    IS_MEASURING.set(false);
    (result, MAX_USED_SIZE.get().unsigned_abs() as u64)
}

static ALLOC: lzma_sdk_c_sys::ISzAlloc = lzma_sdk_c_sys::ISzAlloc {
    Alloc: Some(sz_alloc),
    Free: Some(sz_free),
};

/// Returns the default allocator with a switch to make it fail.
pub(crate) fn alloc() -> *mut lzma_sdk_c_sys::ISzAlloc {
    (&raw const ALLOC).cast_mut()
}

/// Runs `action` while every SDK allocation and filter buffer on this thread fails.
pub(crate) fn without_memory<T>(action: impl FnOnce() -> T) -> T {
    with_allocations(0, action)
}

/// Runs `action` while SDK allocations and filter buffers on this thread fail after the first `count`
/// ones.
pub(crate) fn with_allocations<T>(count: usize, action: impl FnOnce() -> T) -> T {
    limit_allocations(count);
    let result = action();
    ALLOCATIONS_LEFT.set(usize::MAX);
    result
}

/// Makes SDK allocations and buffers on this thread fail after the first `count` ones.
pub(crate) fn limit_allocations(count: usize) {
    ALLOCATIONS_LEFT.set(count);
}

/// Runs `action` while SDK allocations of `size` bytes or more fail on this thread.
/// [`allocated_size`] counts them as if they had not failed.
pub(crate) fn refuse_large_allocations<T>(size: usize, action: impl FnOnce() -> T) -> T {
    REFUSED_SIZE.set(size);
    let result = action();
    REFUSED_SIZE.set(usize::MAX);
    result
}

/// Returns the size of all SDK allocations that this thread has made. Freed memory still counts.
pub(crate) fn allocated_size() -> usize {
    ALLOCATED_SIZE.get()
}

/// Counts an allocation and returns whether it may succeed.
pub(crate) fn take_allocation() -> bool {
    let left = ALLOCATIONS_LEFT.get().checked_sub(1);
    ALLOCATIONS_LEFT.set(left.unwrap_or(0));
    left.is_some()
}

unsafe extern "C" fn sz_alloc(p: AllocCallbackPtr, size: usize) -> *mut c_void {
    if !take_allocation() {
        return ptr::null_mut();
    }
    ALLOCATED_SIZE.set(ALLOCATED_SIZE.get() + size);
    if size >= REFUSED_SIZE.get() {
        return ptr::null_mut();
    }

    // SAFETY: `default_alloc` points to a static, and its callback ignores `p`.
    unsafe {
        let alloc = (*lzma_sdk_c_sys::default_alloc())
            .Alloc
            .expect("the default allocator sets both callbacks");
        let address = alloc(p, size);
        if IS_MEASURING.get() && !address.is_null() {
            add_used_size(size as isize);
            SDK_ALLOCATIONS
                .with_borrow_mut(|allocations| allocations.push((address as usize, size)));
        }
        address
    }
}

unsafe extern "C" fn sz_free(_p: AllocCallbackPtr, address: *mut c_void) {
    if IS_MEASURING.get() {
        SDK_ALLOCATIONS.with_borrow_mut(|allocations| {
            let index = allocations
                .iter()
                .position(|item| item.0 == address as usize);
            if let Some(index) = index {
                add_used_size(-(allocations.swap_remove(index).1 as isize));
            }
        });
    }
    // SAFETY: `address` is null or came from `sz_alloc`, which uses the default allocator.
    unsafe { lzma_sdk_c_sys::free_with_default_alloc(address) }
}
