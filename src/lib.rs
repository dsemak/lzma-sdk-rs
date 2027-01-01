//! Safe, high-level wrappers around the official `LZMA SDK`.
//!
//! Every format has a streaming decoder, and every format except `.lz` has an encoder with the same
//! methods. [`Stream`] creates all of them. The modules [`lzma`], [`lzma2`], [`xz`], [`alone`] and
//! [`lzip`] have the types of one format with their options, and [`auto`] has a decoder that detects the
//! format.
//!
//! # Highlights
//!
//! - safe wrappers over the vendored SDK FFI
//! - typed raw-`LZMA`, `LZMA2`, and `XZ` option models
//! - owned encoder and decoder types with consistent `process()` methods
//! - [`lzma2::compress`] and [`xz::compress`] for data in memory
//!
//! # Example
//!
//! ```rust
//! use lzma_sdk::{LzmaAction, Stream, XzOptions};
//!
//! let stream = Stream::new();
//! let mut encoder = stream.encoder(XzOptions::default())?;
//! let input = b"hello from lzma-sdk";
//! let mut compressed = Vec::new();
//! let mut encoded_chunk = [0_u8; 64];
//!
//! let (_, written) = encoder.process(input, &mut encoded_chunk, LzmaAction::Finish)?;
//! compressed.extend_from_slice(&encoded_chunk[..written]);
//!
//! while !encoder.is_finished() {
//!     let (_, written) = encoder.process(&[], &mut encoded_chunk, LzmaAction::Finish)?;
//!     compressed.extend_from_slice(&encoded_chunk[..written]);
//! }
//!
//! let stream = Stream::new();
//! let mut decoder = stream.decoder()?;
//! let mut restored = Vec::new();
//! let mut decoded_chunk = [0_u8; 64];
//! let mut offset = 0;
//!
//! loop {
//!     let action = if offset == compressed.len() {
//!         LzmaAction::Finish
//!     } else {
//!         LzmaAction::Run
//!     };
//!     let (consumed, written) =
//!         decoder.process(&compressed[offset..], &mut decoded_chunk, action)?;
//!     offset += consumed;
//!     restored.extend_from_slice(&decoded_chunk[..written]);
//!     if decoder.is_finished() {
//!         break;
//!     }
//! }
//!
//! assert_eq!(restored, input);
//! # Ok::<(), lzma_sdk::Error>(())
//! ```
//!
//! # Notes
//!
//! - Raw `LZMA` unknown-size decoding is reliable only for streams with an end marker.
//! - All encoders write output while input arrives, and their memory use does not depend on the size
//!   of the input. See [`Encoder`] for the two exceptions of the `XZ` encoder.
//! - `process()` may use only a part of the input. Repeat the call with the rest.
//! - [`LzmaAction::Finish`] tells an encoder or a decoder that no more input follows. The output
//!   buffer may be of any size: keep calling `process()` until `is_finished()` returns `true`. A
//!   truncated stream ends with [`Error::InputEof`]. For a damaged stream `process()` first returns
//!   what it has decoded and then the error.
//! - [`LzmaAction::SyncFlush`] writes all input so far, so that a reader can decode it, and keeps the
//!   dictionary. [`LzmaAction::FullFlush`] and [`LzmaAction::FullBarrier`] end the current `XZ` block.
//!   See [`Encoder::process`] and [`Lzma2Encoder::process`].
//! - [`Encoder::update_filters`] sets other options and filters for the next blocks.
//! - [`Preset`] gives the options of an `xz` level. The default of all options is level 6.
//! - The `XZ` encoder and the raw encoders and decoders take a list of up to three filters, see
//!   [`Filter`].
//! - [`Archive`] needs `sdk-16-04` or newer.
//! - [`ThreadedEncoder`] compresses the blocks of an `XZ` stream with several threads and can limit
//!   its memory use. [`ThreadedDecoder`] decodes blocks that have their sizes in the header with several
//!   threads.
//! - [`XzOptions::memory_usage`], [`Lzma2Options::memory_usage`] and [`LzmaOptions::memory_usage`] return
//!   how much memory an encoder needs. `decoder_memory_usage` of the same types tells what a decoder needs
//!   for the output.
//! - [`FilterChain`] reads and writes filter chains in the syntax of `xz --filters`, see
//!   [`filter_string`]. It also has the memory estimates for a chain.
//! - [`hardware`] returns the number of CPU threads and the amount of RAM.
//! - [`Decoder`] reads `.xz` files in the same way with every SDK version. [`DecoderOptions`] sets a
//!   memory limit, how many streams to read and what to do with integrity checks.
//! - [`LzipDecoder`] reads `.lz` files, and [`AutoDecoder`] finds out if a file is an `.xz`, `.lz` or
//!   `.lzma` file. They have the same options.
//! - [`FileInfoDecoder`] reads the indexes of an `.xz` file without decoding the data, and
//!   [`FileIndex`] lists its streams and blocks. [`xz::BlockHeader`] reads the header of a block.
//! - The vendored SDK itself is built in single-thread mode, so options such as
//!   [`XzOptions::with_num_total_threads`] have no effect.
#![deny(unsafe_op_in_unsafe_fn)]

use std::fmt;

pub mod alone;
pub mod archive;
pub mod auto;
mod chain;
pub mod checksum;
mod decode;
mod decoder_options;
mod encode;
pub mod error;
pub mod filter;
pub mod filter_string;
pub mod hardware;
pub mod lzip;
pub mod lzma;
pub mod lzma2;
pub mod stream;
#[cfg(test)]
mod testing;
pub mod xz;

pub use alone::{Decoder as AloneDecoder, Encoder as AloneEncoder, LZMA_ALONE_HEADER_SIZE};
pub use archive::{Archive, ArchiveEntry, ArchiveLimits};
pub use auto::{Decoder as AutoDecoder, Format};
pub use checksum::{crc64, sha256, Crc64, Sha256};
pub use decoder_options::{CheckNotice, DecoderOptions};
pub use error::{Error, Result};
pub use filter::{BranchConverter, BranchFilter, BranchMode, DeltaFilter, Filter};
pub use filter_string::Chain as FilterChain;
pub use lzip::Decoder as LzipDecoder;
pub use lzma::{
    LzmaAction, LzmaOptions, LzmaOptionsBuilder, LzmaProps, Preset, RawDecoder, RawEncoder,
    LZMA_PROPS_SIZE,
};
pub use lzma2::{Lzma2Decoder, Lzma2Encoder, Lzma2Options, Lzma2OptionsBuilder, Lzma2Property};
pub use stream::Stream;
pub use xz::{
    Decoder, Encoder, FileIndex, FileInfoDecoder, FileInfoStatus, IndexDecoder, ThreadedDecoder,
    ThreadedDecoderOptions, ThreadedEncoder, ThreadedOptions, XzCompressedData, XzOptions,
    XzOptionsBuilder,
};

#[cfg(test)]
pub(crate) use testing::alloc::alloc;

/// Compiles and runs the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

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

/// Makes room in `buffer` for exactly `additional` more items, or returns [`Error::Mem`].
pub(crate) fn reserve_exact<T>(buffer: &mut Vec<T>, additional: usize) -> Result<()> {
    let is_reserved = buffer.try_reserve_exact(additional).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::testing::alloc::take_allocation();
    if !is_reserved {
        return Err(Error::Mem);
    }
    Ok(())
}

/// Writes the state of an encoder or a decoder for `Debug`, without its buffers.
pub(crate) fn fmt_coder(
    formatter: &mut fmt::Formatter<'_>,
    name: &str,
    (total_in, total_out): (u64, u64),
    is_finished: bool,
) -> fmt::Result {
    formatter
        .debug_struct(name)
        .field("total_in", &total_in)
        .field("total_out", &total_out)
        .field("is_finished", &is_finished)
        .finish_non_exhaustive()
}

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

/// Calculates the SDK's CRC32 checksum for a given byte slice.
///
/// The result matches the checksum produced by the underlying LZMA SDK.
///
/// # Example
///
/// ```
/// let sum = lzma_sdk::crc32(b"example");
/// ```
pub fn crc32(data: &[u8]) -> u32 {
    initialize_xz_crc_tables();
    // SAFETY: The CRC tables are initialized above, and `data` is valid for `data.len()` bytes.
    unsafe { lzma_sdk_c_sys::CrcCalc(data.as_ptr().cast(), data.len()) }
}

/// Returns the version string for the upstream SDK snapshot
/// selected by the active Cargo feature.
///
/// This string is provided by the linked `lzma_sdk_c_sys` crate and
/// usually corresponds to the SDK's upstream release or commit.
pub fn sdk_version() -> &'static str {
    lzma_sdk_c_sys::SDK_VERSION
}

#[cfg(test)]
mod tests {
    use super::{reserve_exact, Error};
    use crate::testing::alloc::with_allocations;

    #[test]
    fn reserve_exact_makes_room_or_returns_an_error() {
        let mut buffer = vec![1_u16; 100];
        with_allocations(1, || {
            assert_eq!(reserve_exact(&mut buffer, 1), Ok(()));
            // Amortized growth would double the capacity.
            assert!((101..200).contains(&buffer.capacity()));
            assert_eq!(reserve_exact(&mut buffer, 2000), Err(Error::Mem));
        });
        assert_eq!(reserve_exact(&mut buffer, usize::MAX), Err(Error::Mem));
        assert_eq!(buffer, [1; 100]);
    }
}
