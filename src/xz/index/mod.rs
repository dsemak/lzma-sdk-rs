//! The index of a stream, and the index of a whole file that is made from them.

mod decoder;
mod file_index;
mod file_info;
mod list;
mod parser;
mod totals;
mod writer;

pub use decoder::IndexDecoder;
pub use file_index::{BlockInfo, FileIndex, StreamInfo};
pub use file_info::{FileInfoDecoder, FileInfoStatus};

pub(super) use parser::{IndexCheck, Record};
pub(super) use writer::Index;
