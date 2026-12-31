//! The `XZ` encoder and decoder that code the blocks of a stream in several threads.
//!
//! Each block is coded by one worker with an SDK encoder or decoder of its own. The SDK has no state
//! that they share, apart from the checksum tables, which are set up once before their first use.

mod decoder;
mod encoder;
mod queue;
mod segments;
#[cfg(test)]
mod testing;
mod workers;

pub use decoder::{ThreadedDecoder, ThreadedDecoderOptions};
pub use encoder::{ThreadedEncoder, ThreadedOptions};
