//! Helpers that the unit tests of several modules share.

pub mod alloc;
mod data;
pub mod filters;
mod stream;

// For the files that the tests in `tests/` include too.
use crate::lzma::EndMarkerMode;
use crate::{
    BranchConverter, BranchFilter, BranchMode, DeltaFilter, Error, Filter, Lzma2Options,
    LzmaAction, LzmaOptions, LzmaProps, RawEncoder, Result,
};

pub use data::{better_matches, branch_heavy_data, code, mixed, noise, text};
pub use stream::{decode_until_error, encode_in_pieces, run_stream};
