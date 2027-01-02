//! Safe wrappers around the official `LZMA SDK` for `.xz`, `.lzma`, `.lz`, `.7z` and raw streams.
//!
//! [`Stream`] creates the encoders and decoders of all formats. Every format except `.lz` has an
//! encoder. Archives can only be read.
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
//! # Streaming
//!
//! The `process()` method of every encoder, and of every decoder that writes data, has these rules:
//!
//! - It returns the numbers of bytes `(consumed, written)`. A call may use only a part of the input
//!   and fill only a part of the output. Repeat it with the rest.
//! - [`LzmaAction::Run`]: more input may follow.
//! - [`LzmaAction::SyncFlush`]: write everything that is needed to decode the input so far, and
//!   keep the dictionary.
//! - [`LzmaAction::FullFlush`]: end the current `XZ` block and write all of it.
//! - [`LzmaAction::FullBarrier`]: like `FullFlush`, but [`ThreadedEncoder`] does not wait for the
//!   output.
//! - [`LzmaAction::Finish`]: no input follows after this call's input. The output buffer may have
//!   any size: repeat the call until `is_finished()` returns `true`.
//! - Decoders accept only `Run` and `Finish`. With `Finish` a truncated stream ends with
//!   [`Error::InputEof`].
//! - If a call uses input or writes output before it finds an error, it returns `Ok` with the
//!   counts, and the next call returns the error. A damaged stream first gives what was decoded.
//!
//! # Where to find what
//!
//! - [`lzma`], [`lzma2`], [`xz`], [`alone`] (`.lzma`) and [`lzip`]: coders and options of one
//!   format. [`auto`] detects the format.
//! - [`lzma2::compress`] and [`xz::compress`]: data in memory.
//! - [`ThreadedEncoder`] and [`ThreadedDecoder`]: `.xz` with several threads.
//! - [`FileIndex`] and [`FileInfoDecoder`]: streams and blocks of an `.xz` file.
//! - [`Archive`]: `.7z` files, with `sdk-16-04` or newer.
//! - [`filter`] and [`filter_string`]: filters, and chains in the syntax of `xz --filters`.
//! - [`checksum`] and [`hardware`]: checksums, number of CPU threads and amount of RAM.
#![deny(unsafe_op_in_unsafe_fn)]

mod action;
pub mod alone;
pub mod archive;
pub mod auto;
mod check;
pub mod checksum;
mod coder;
mod decoder_options;
pub mod error;
pub mod filter;
pub mod filter_string;
pub mod hardware;
pub mod lzip;
pub mod lzma;
pub mod lzma2;
mod sdk;
pub mod stream;
#[cfg(test)]
mod testing;
pub mod xz;

pub use action::Action as LzmaAction;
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
    LzmaOptions, LzmaOptionsBuilder, LzmaProps, Preset, RawDecoder, RawEncoder, LZMA_PROPS_SIZE,
};
pub use lzma2::{Lzma2Decoder, Lzma2Encoder, Lzma2Options, Lzma2OptionsBuilder, Lzma2Property};
pub use stream::Stream;
pub use xz::{
    Decoder, Encoder, FileIndex, FileInfoDecoder, FileInfoStatus, IndexDecoder, ThreadedDecoder,
    ThreadedDecoderOptions, ThreadedEncoder, ThreadedOptions, XzCompressedData, XzOptions,
    XzOptionsBuilder,
};

/// Compiles and runs the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// Returns the CRC32 of `data`, calculated by the SDK.
///
/// # Example
///
/// ```
/// let sum = lzma_sdk::crc32(b"example");
/// ```
pub fn crc32(data: &[u8]) -> u32 {
    sdk::initialize_xz_crc_tables();
    // SAFETY: The CRC tables are initialized above, and `data` is valid for `data.len()` bytes.
    unsafe { lzma_sdk_c_sys::CrcCalc(data.as_ptr().cast(), data.len()) }
}

/// Returns the version of the SDK that the active Cargo feature selects.
pub fn sdk_version() -> &'static str {
    lzma_sdk_c_sys::SDK_VERSION
}
