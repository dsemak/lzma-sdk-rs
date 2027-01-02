//! Encoders, decoders and options of the `.xz` format.
//!
//! [`compress()`] is for data in memory. [`FileInfoDecoder`] lists the streams and blocks of a file
//! without decoding it, and [`BlockHeader`] tells more about one block.

mod block;
mod block_check;
mod compress;
mod decoder;
mod encoder;
mod format;
mod header;
mod index;
mod options;
mod reader;
mod threaded;

pub use options::Options as XzOptions;
pub use options::OptionsBuilder as XzOptionsBuilder;

pub use crate::check::Check;
pub use crate::decoder_options::{CheckNotice, DecoderOptions};
pub use crate::filter::Filter;

pub use decoder::Decoder;

pub use format::{MAX_BLOCK_HEADER_SIZE, STREAM_HEADER_SIZE};
pub use header::{BlockHeader, StreamFlags, StreamFooter};
pub use index::{BlockInfo, FileIndex, FileInfoDecoder, FileInfoStatus, IndexDecoder, StreamInfo};

pub use compress::compress;
pub use compress::CompressedData as XzCompressedData;
pub use encoder::Encoder;

pub use threaded::{ThreadedDecoder, ThreadedDecoderOptions, ThreadedEncoder, ThreadedOptions};
