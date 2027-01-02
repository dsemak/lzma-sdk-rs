//! Helpers that the unit tests of several modules share.

pub mod alloc;
mod data;
pub mod filters;
mod stream;

// For the files that the tests in `tests/` include too.
use crate::lzma::EndMarkerMode;
use crate::{
    BranchConverter, BranchFilter, BranchMode, Decoder, DeltaFilter, Error, Filter, Lzma2Options,
    LzmaAction, LzmaOptions, LzmaProps, RawEncoder, Result,
};

pub use data::{better_matches, branch_heavy_data, code, mixed, noise, text};
pub use stream::{decode_until_error, encode_in_pieces, run_stream};

/// Decodes an `.xz` stream.
pub fn decode_xz(encoded: &[u8]) -> Vec<u8> {
    let mut decoder = Decoder::new().unwrap();
    run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}
