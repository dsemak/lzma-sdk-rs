//! Compresses data when there is no memory for the output.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr;

use lzma_sdk::{Error, Lzma2Options, LzmaOptions, XzOptions};

/// Size from which the allocator fails. The encoders themselves need less with a small dictionary. The
/// allocations of the SDK do not go through this allocator.
const REFUSED_SIZE: usize = 5 << 20;

struct LimitedAllocator;

// SAFETY: All calls go to the system allocator or return null, which means that there is no memory.
unsafe impl GlobalAlloc for LimitedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= REFUSED_SIZE {
            return ptr::null_mut();
        }
        // SAFETY: The caller keeps the rules of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: `pointer` comes from `System`, because `alloc` returns no other pointers.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: LimitedAllocator = LimitedAllocator;

/// Returns bytes that do not compress.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    let mut data = Vec::with_capacity(len);
    data.extend((0..len).map(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_le_bytes()[1]
    }));
    data
}

fn small_options() -> Lzma2Options {
    let lzma = LzmaOptions::default().with_dict_size(1 << 16).unwrap();
    Lzma2Options::default().with_lzma_options(lzma)
}

#[test]
fn compress_returns_an_error_if_the_output_does_not_fit() {
    // The input fits, and the output with its spare room does not.
    let input = noise(REFUSED_SIZE - 1);
    let options = small_options();
    let result = lzma_sdk::lzma2::compress(&input, &options);
    assert_eq!(result.err(), Some(Error::Mem));

    let options = XzOptions::default().with_lzma2_options(options);
    let result = lzma_sdk::xz::compress(&input, &options);
    assert_eq!(result.err(), Some(Error::Mem));
}

/// The first buffer has little spare room, so output that is much larger than the input makes it grow.
#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn compress_returns_an_error_if_the_output_cannot_grow() {
    // Every LZMA2 block of 1 KiB gets a chunk header.
    let input = noise(REFUSED_SIZE - 100_000);
    let options = small_options().with_block_size(1 << 10);
    let result = lzma_sdk::lzma2::compress(&input, &options);
    assert_eq!(result.err(), Some(Error::Mem));
}
