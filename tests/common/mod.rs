//! Helpers for the tests of the decoders that read whole files.

// Every test crate uses only a part of them.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use lzma_sdk::lzma::EndMarkerMode;
use lzma_sdk::{
    AloneDecoder, AutoDecoder, BranchConverter, BranchFilter, BranchMode, Decoder, DeltaFilter,
    Error, Filter, LzipDecoder, Lzma2Options, LzmaAction, LzmaOptions, LzmaProps, RawEncoder,
    Result, ThreadedDecoder,
};

// The unit tests use these files too.
#[path = "../../src/testing/data.rs"]
pub mod data;
#[path = "../../src/testing/filters.rs"]
pub mod filters;
#[path = "../../src/testing/stream.rs"]
pub mod stream;

pub const HELLO: &[u8] = b"Hello\nWorld!\n";

/// Sizes of the input pieces and of the output buffer.
pub const BUFFER_SIZES: [(usize, usize); 5] = [
    (usize::MAX / 2, 1 << 16),
    (1, 1),
    (1, 100),
    (100, 1),
    (7, 13),
];

pub trait FileDecoder {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)>;
    fn reset(&mut self);
    fn is_finished(&self) -> bool;
    fn totals(&self) -> (u64, u64);
    fn memory_limit(&self) -> u64;
    fn set_memory_limit(&mut self, limit: u64) -> Result<()>;
    fn memory_usage(&self) -> u64;
}

macro_rules! file_decoder {
    ($($name:ty),*) => {$(
        impl FileDecoder for $name {
            fn process(
                &mut self,
                input: &[u8],
                output: &mut [u8],
                action: LzmaAction,
            ) -> Result<(usize, usize)> {
                self.process(input, output, action)
            }

            fn reset(&mut self) {
                self.reset();
            }

            fn is_finished(&self) -> bool {
                self.is_finished()
            }

            fn totals(&self) -> (u64, u64) {
                (self.total_in(), self.total_out())
            }

            fn memory_limit(&self) -> u64 {
                self.memory_limit()
            }

            fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
                self.set_memory_limit(limit)
            }

            fn memory_usage(&self) -> u64 {
                self.memory_usage()
            }
        }
    )*};
}

file_decoder!(
    AloneDecoder,
    AutoDecoder,
    Decoder,
    LzipDecoder,
    ThreadedDecoder
);

/// Decodes until the decoder is finished or fails. Returns the output, also from before the error.
pub fn decode(
    decoder: &mut dyn FileDecoder,
    input: &[u8],
    (input_len, output_len): (usize, usize),
) -> (Vec<u8>, Result<()>) {
    let old_totals = decoder.totals();
    let mut buffer = vec![0_u8; output_len];
    let mut output = Vec::new();
    let mut offset = 0;
    let result = loop {
        if decoder.is_finished() {
            break Ok(());
        }
        let end = input.len().min(offset + input_len);
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        match decoder.process(&input[offset..end], &mut buffer, action) {
            Ok((consumed, written)) => {
                let progress = consumed != 0 || written != 0 || decoder.is_finished();
                assert!(progress, "no progress and no error");
                offset += consumed;
                output.extend_from_slice(&buffer[..written]);
            }
            Err(error) => {
                if !matches!(error, Error::InputEof | Error::MemoryLimit { .. }) {
                    let again = decoder.process(input, &mut buffer, LzmaAction::Run);
                    assert_eq!(again, Err(error.clone()), "the error is not kept");
                    assert!(!decoder.is_finished());
                }
                break Err(error);
            }
        }
    };
    let totals = (
        old_totals.0 + offset as u64,
        old_totals.1 + output.len() as u64,
    );
    assert_eq!(decoder.totals(), totals);
    (output, result)
}

/// Expects the memory limit error, raises the limit and returns the memory that was needed.
pub fn raise_limit(decoder: &mut dyn FileDecoder, error: Error) -> u64 {
    let old_limit = decoder.memory_limit();
    let Error::MemoryLimit { required, limit } = error else {
        panic!("{error}");
    };
    assert_eq!(limit, old_limit);
    assert!(required > limit);
    assert_eq!(decoder.memory_usage(), required);

    // The error comes again, with and without input.
    for input in [&[][..], b"x"] {
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let result = decoder.process(input, &mut [0; 9], action);
            assert_eq!(result, Err(Error::MemoryLimit { required, limit }));
        }
    }

    let limit = required - 1;
    let result = decoder.set_memory_limit(limit);
    assert_eq!(result, Err(Error::MemoryLimit { required, limit }));
    assert_eq!(decoder.memory_limit(), old_limit);
    assert_eq!(decoder.set_memory_limit(required), Ok(()));
    assert_eq!(decoder.memory_limit(), required);
    required
}

fn data_dir(format: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(format)
}

/// Reads a test file from the directory with the name of its extension.
pub fn read_file(name: &str) -> Vec<u8> {
    let (_, format) = name.rsplit_once('.').unwrap();
    fs::read(data_dir(format).join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// Returns the names of all test files of a format.
pub fn file_names(format: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(data_dir(format))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(&format!(".{format}")))
        .collect();
    names.sort();
    names
}

/// Returns text with matches that go back up to `distance` bytes.
pub fn text(len: usize, distance: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let back = 1 + state as usize % distance;
        if state >> 28 < 4 || back > data.len() {
            data.push(b'a' + state.to_le_bytes()[2] % 26);
        } else {
            for _ in 0..20 {
                data.push(data[data.len() - back]);
            }
        }
    }
    data.truncate(len);
    data
}

/// Compresses `data` as raw LZMA with the default `lc`, `lp` and `pb`.
pub fn raw_lzma(data: &[u8], dict_size: u32, end_marker: EndMarkerMode) -> Vec<u8> {
    let options = LzmaOptions::default()
        .with_dict_size(dict_size)
        .unwrap()
        .with_end_marker(end_marker);
    let mut encoder = RawEncoder::new(options).unwrap();
    let mut encoded = Vec::new();
    let mut buffer = vec![0; 1 << 16];
    let mut offset = 0;
    while !encoder.is_finished() {
        let result = encoder.process(&data[offset..], &mut buffer, LzmaAction::Finish);
        let (consumed, written) = result.unwrap();
        offset += consumed;
        encoded.extend_from_slice(&buffer[..written]);
    }
    encoded
}

/// Decodes `compressed` with an output buffer of the given size. Only the calls after all input is
/// used have [`LzmaAction::Finish`].
///
/// `process` returns the result of the call and whether the stream is finished.
pub fn decode_all(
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

/// Returns an `.lz` member with a dictionary of `1 << dict_power` bytes.
pub fn lzip_member(data: &[u8], version: u8, dict_power: u8) -> Vec<u8> {
    let encoded = raw_lzma(data, 1 << dict_power, EndMarkerMode::Enabled);
    let mut member = [&b"LZIP"[..], &[version, dict_power], &encoded].concat();
    member.extend_from_slice(&lzma_sdk::crc32(data).to_le_bytes());
    member.extend_from_slice(&(data.len() as u64).to_le_bytes());
    if version == 1 {
        let member_size = member.len() as u64 + 8;
        member.extend_from_slice(&member_size.to_le_bytes());
    }
    member
}

/// Returns the header of a `.lzma` file with the default `lc`, `lp` and `pb`.
pub fn lzma_header(dict_size: u32, size: Option<u64>) -> Vec<u8> {
    let size = size.unwrap_or(u64::MAX);
    [&[0x5d][..], &dict_size.to_le_bytes(), &size.to_le_bytes()].concat()
}

/// Returns a `.lzma` file with an end marker and without the size of the data.
pub fn lzma_file(data: &[u8], dict_size: u32) -> Vec<u8> {
    let encoded = raw_lzma(data, dict_size, EndMarkerMode::Enabled);
    [lzma_header(dict_size, None), encoded].concat()
}
