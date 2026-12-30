//! Safe, idiomatic wrappers for raw `XZ` streams.
//!
//! It has the options, the streaming encoders and decoder, and [`compress`] for data in memory.

mod container;
mod decoder;
mod encoder;
mod options;
mod threaded;

pub use options::Check;
pub use options::Options as XzOptions;
pub use options::OptionsBuilder as XzOptionsBuilder;

pub use crate::filter::Filter;

pub use decoder::Decoder;

pub use encoder::compress;
pub use encoder::CompressedData as XzCompressedData;
pub use encoder::Encoder;

pub use threaded::{ThreadedEncoder, ThreadedOptions};
