//! Loops that pass data through an encoder or a decoder.
//!
//! The tests in `tests/` include this file too, so the types come from the parent module.

use super::{Error, LzmaAction, Result};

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

/// Like [`run_stream`], but for a stream that ends with an error.
pub(crate) fn decode_until_error(
    input: &[u8],
    input_len: usize,
    output_len: usize,
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> (Result<(usize, usize)>, bool),
) -> (Vec<u8>, Error) {
    let mut decoded = Vec::new();
    let mut output = vec![0_u8; output_len];
    let mut offset = 0;
    loop {
        let end = input.len().min(offset + input_len);
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (counts, is_finished) = process(&input[offset..end], &mut output, action);
        assert!(!is_finished);
        match counts {
            Ok((consumed, written)) => {
                assert!(consumed != 0 || written != 0, "no progress and no error");
                offset += consumed;
                decoded.extend_from_slice(&output[..written]);
            }
            Err(error) => return (decoded, error),
        }
    }
}
