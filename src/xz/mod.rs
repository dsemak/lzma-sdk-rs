//! Safe, idiomatic wrappers for raw `XZ` streams.
//!
//! It has the options, the streaming encoders and decoder, and [`compress`] for data in memory.
//!
//! [`FileInfoDecoder`] reads the sizes and offsets of all streams and blocks of a file without decoding
//! it, and returns a [`FileIndex`]. [`BlockHeader`] tells more about one block.

mod block;
mod container;
mod decoder;
mod encoder;
mod file_index;
mod file_info;
mod index;
mod index_decoder;
mod list;
mod options;
mod parse;
mod reader;
mod threaded;

pub use options::Options as XzOptions;
pub use options::OptionsBuilder as XzOptionsBuilder;

pub use crate::check::Check;
pub use crate::decoder_options::{CheckNotice, DecoderOptions};
pub use crate::filter::Filter;

pub use decoder::Decoder;

pub use container::{MAX_BLOCK_HEADER_SIZE, STREAM_HEADER_SIZE};
pub use file_index::{BlockInfo, FileIndex, StreamInfo};
pub use file_info::{FileInfoDecoder, FileInfoStatus};
pub use index_decoder::IndexDecoder;
pub use parse::{BlockHeader, StreamFlags, StreamFooter};

pub use encoder::compress;
pub use encoder::CompressedData as XzCompressedData;
pub use encoder::Encoder;

pub use threaded::{ThreadedDecoder, ThreadedDecoderOptions, ThreadedEncoder, ThreadedOptions};
