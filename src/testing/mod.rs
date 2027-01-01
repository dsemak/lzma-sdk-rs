//! Helpers that the unit tests of several modules share.

pub(crate) mod alloc;
mod data;

use crate::{BranchFilter, Filter, LzmaAction, Result};

pub(crate) use data::{better_matches, branch_heavy_data, mixed, noise, text};

pub(crate) const ALL_BRANCH_FILTERS: [BranchFilter; 8] = [
    BranchFilter::X86,
    BranchFilter::Arm,
    BranchFilter::ArmThumb,
    BranchFilter::Arm64,
    BranchFilter::PowerPc,
    BranchFilter::Sparc,
    BranchFilter::Ia64,
    BranchFilter::RiscV,
];

/// Returns all filters that this SDK version has.
pub(crate) fn supported_filters() -> Vec<Filter> {
    let delta = [1, 256].map(|distance| Filter::Delta { distance });
    let branch = ALL_BRANCH_FILTERS
        .into_iter()
        .filter(|filter| filter.is_supported())
        .map(Filter::from);
    delta.into_iter().chain(branch).collect()
}

/// Passes `input` through an encoder or a decoder with buffers of the given sizes.
///
/// `process` returns the result of the call and whether the stream is finished.
pub(crate) fn run_stream(
    input: &[u8],
    input_len: usize,
    output_len: usize,
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, bool),
) -> Vec<u8> {
    let mut result = Vec::new();
    let mut output = vec![0_u8; output_len];
    let mut offset = 0_usize;

    loop {
        let end = input.len().min(offset.saturating_add(input_len));
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (counts, is_finished) = process(&input[offset..end], &mut output, action);
        let (consumed, written) = counts.unwrap();
        offset += consumed;
        result.extend_from_slice(&output[..written]);
        if is_finished {
            assert_eq!(offset, input.len());
            return result;
        }
        assert!(consumed != 0 || written != 0, "no progress and no error");
    }
}

/// Encodes `input` with buffers of the given sizes and checks the totals after every call.
///
/// `process` returns the result of the call, the totals of input and output, and whether the stream is
/// finished.
pub(crate) fn encode_in_pieces(
    input: &[u8],
    input_len: usize,
    output_len: usize,
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, (u64, u64), bool),
) -> Vec<u8> {
    let mut totals = (0, 0);
    let encoded = run_stream(input, input_len, output_len, |input, output, action| {
        let (result, encoder_totals, is_finished) = process(input, output, action);
        if let Ok((consumed, written)) = &result {
            totals.0 += *consumed as u64;
            totals.1 += *written as u64;
        }
        assert_eq!(encoder_totals, totals);
        (result, is_finished)
    });
    assert_eq!(totals, (input.len() as u64, encoded.len() as u64));
    encoded
}

/// Decodes `compressed` with an output buffer of the given size. Only the calls after all input is
/// used have [`LzmaAction::Finish`].
///
/// `process` returns the result of the call and whether the stream is finished.
pub(crate) fn decode_all(
    compressed: &[u8],
    output_len: usize,
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, bool),
) -> Vec<u8> {
    let mut restored = Vec::new();
    let mut offset = 0;
    let mut output = vec![0_u8; output_len];

    loop {
        let action = if offset == compressed.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (counts, is_finished) = process(&compressed[offset..], &mut output, action);
        let (consumed, written) = counts.unwrap();
        assert!(
            is_finished || consumed != 0 || written != 0,
            "decoder made no progress"
        );
        offset += consumed;
        restored.extend_from_slice(&output[..written]);
        if is_finished {
            return restored;
        }
    }
}
