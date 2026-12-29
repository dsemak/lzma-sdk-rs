//! Decodes the `.xz` files from the XZ Utils test suite.
//!
//! Tests in this file must not call the encoder, `crc32`, `Crc64` or `Archive`. They fill the CRC
//! tables for the whole process and would hide a decoder that does not do it itself.

use std::fs;
use std::path::{Path, PathBuf};

use lzma_sdk::{sha256, Decoder, Error, LzmaAction};

/// Fits the largest file.
const OUTPUT_LEN: usize = 1 << 20;

const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const HELLO: &str = "8e5935e7e13368cd9688fe8f48a0955293676a021562582c7e848dafe13fb046";
const LOREM: &str = "a643326fcc1346e96252c48931c32085ac7e3304adebd2e6e25390108c0b649e";
const ARM64: &str = "022bfaefea07d1647ac4ffdebd3a3e511202664207a3cd67f5af5b32e87ef524";
const TIFF: &str = "ecfff4f7718dc4fcf0c5dba8813c29a2648053f9efbbc17d7946d2c37092885a";

/// Good files with the SHA-256 of the output of `xz -dc` from XZ Utils 5.8.5.
const GOOD: &[(&str, &str)] = &[
    ("good-0-empty.xz", EMPTY),
    ("good-0cat-empty.xz", EMPTY),
    ("good-0catpad-empty.xz", EMPTY),
    ("good-0pad-empty.xz", EMPTY),
    ("good-1-3delta-lzma2.xz", LOREM),
    ("good-1-block_header-1.xz", HELLO),
    ("good-1-block_header-2.xz", HELLO),
    ("good-1-block_header-3.xz", HELLO),
    ("good-1-check-crc32.xz", HELLO),
    ("good-1-check-crc64.xz", HELLO),
    ("good-1-check-none.xz", HELLO),
    ("good-1-check-sha256.xz", HELLO),
    ("good-1-delta-lzma2.tiff.xz", TIFF),
    ("good-1-empty-bcj-lzma2.xz", EMPTY),
    ("good-1-lzma2-1.xz", LOREM),
    ("good-1-lzma2-2.xz", LOREM),
    ("good-1-lzma2-3.xz", LOREM),
    ("good-1-lzma2-4.xz", LOREM),
    ("good-1-lzma2-5.xz", EMPTY),
    ("good-2-lzma2.xz", HELLO),
];

/// Good files that need the ARM64 filter, which the SDK has since 23.01.
const GOOD_ARM64: &[(&str, &str)] = &[
    ("good-1-arm64-lzma2-1.xz", ARM64),
    ("good-1-arm64-lzma2-2.xz", ARM64),
];

/// Bad files that look like truncated input: they fail with [`Error::InputEof`] at the end.
#[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
const BAD_UNFINISHED: &[&str] = &["bad-0-empty-truncated.xz"];
/// SDK 9.20 and 16.04 have no `srcFinished` parameter, so they also miss an LZMA2 stream that is
/// cut off by the end of the file.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
const BAD_UNFINISHED: &[&str] = &[
    "bad-0-empty-truncated.xz",
    "bad-1-lzma2-10.xz",
    "bad-1-lzma2-9.xz",
];

struct Decoded {
    output: Vec<u8>,
    finished: bool,
}

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/xz")
}

fn read_file(name: &str) -> Vec<u8> {
    fs::read(data_dir().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn file_names(prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(data_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// Feeds `input` in pieces of `input_chunk_len` until the decoder makes no more progress.
fn decode(decoder: &mut Decoder, input: &[u8], input_chunk_len: usize) -> Result<Decoded, Error> {
    decode_into(decoder, input, input_chunk_len, OUTPUT_LEN)
}

/// Does the same with an output buffer of `output_len` bytes.
fn decode_into(
    decoder: &mut Decoder,
    input: &[u8],
    input_chunk_len: usize,
    output_len: usize,
) -> Result<Decoded, Error> {
    let mut buffer = vec![0_u8; output_len];
    let mut output = Vec::new();
    let mut offset = 0;

    loop {
        let end = input.len().min(offset + input_chunk_len);
        let action = if end == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (consumed, written) = decoder.process(&input[offset..end], &mut buffer, action)?;
        offset += consumed;
        output.extend_from_slice(&buffer[..written]);

        if consumed == 0 && written == 0 {
            return Ok(Decoded {
                output,
                finished: decoder.is_finished() && offset == input.len(),
            });
        }
    }
}

/// Decodes `name` in one piece and byte by byte.
fn decode_both_ways(name: &str) -> [Result<Decoded, Error>; 2] {
    let input = read_file(name);
    [input.len(), 1].map(|chunk_len| decode(&mut Decoder::new()?, &input, chunk_len))
}

fn sha256_hex(data: &[u8]) -> String {
    sha256(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn assert_decodes(name: &str, expected_sha256: &str) {
    for result in decode_both_ways(name) {
        let decoded = result.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(decoded.finished, "{name}: stopped before the end");

        assert_eq!(sha256_hex(&decoded.output), expected_sha256, "{name}");
    }
}

#[test]
fn good_files_decode_to_the_end() {
    assert_eq!(file_names("good-").len(), GOOD.len() + GOOD_ARM64.len());

    for (name, expected_sha256) in GOOD {
        assert_decodes(name, expected_sha256);
    }
}

#[test]
fn good_files_decode_into_a_small_buffer() {
    for (name, expected_sha256) in GOOD {
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let input = read_file(name);
            let mut decoder = Decoder::new().unwrap();
            let mut buffer = [0_u8; 7];
            let mut output = Vec::new();
            let mut offset = 0;

            loop {
                let (consumed, written) = decoder
                    .process(&input[offset..], &mut buffer, action)
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
                offset += consumed;
                output.extend_from_slice(&buffer[..written]);
                if consumed == 0 && written == 0 {
                    break;
                }
            }

            assert!(decoder.is_finished(), "{name}: stopped before the end");
            assert_eq!(decoder.total_in(), input.len() as u64, "{name}");
            assert_eq!(decoder.total_out(), output.len() as u64, "{name}");
            assert_eq!(sha256_hex(&output), *expected_sha256, "{name}");
        }
    }
}

#[test]
fn concatenated_streams_with_different_filters_decode() {
    let first = read_file("good-1-lzma2-1.xz");
    let second = read_file("good-1-3delta-lzma2.xz");
    let input = [first.as_slice(), &second].concat();

    for chunk_len in [input.len(), 1] {
        let decoded = decode(&mut Decoder::new().unwrap(), &input, chunk_len).unwrap();

        assert!(decoded.finished);
        let (first_output, second_output) = decoded.output.split_at(decoded.output.len() / 2);
        assert_eq!(sha256_hex(first_output), LOREM);
        assert_eq!(sha256_hex(second_output), LOREM);
    }
}

#[test]
fn unsupported_filter_after_a_good_stream_fails() {
    let first = read_file("good-1-lzma2-1.xz");
    let second = read_file("unsupported-filter_flags-1.xz");
    let input = [first.as_slice(), &second].concat();

    for chunk_len in [input.len(), 1] {
        let result = decode(&mut Decoder::new().unwrap(), &input, chunk_len);

        assert_eq!(result.err(), Some(Error::Unsupported));
    }
}

#[test]
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn arm64_files_decode_to_the_end() {
    for (name, expected_sha256) in GOOD_ARM64 {
        assert_decodes(name, expected_sha256);
    }
}

#[test]
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn arm64_files_are_unsupported_before_sdk_23_01() {
    for (name, _) in GOOD_ARM64 {
        for result in decode_both_ways(name) {
            assert_eq!(result.err(), Some(Error::Unsupported), "{name}");
        }
    }
}

#[test]
fn bad_files_fail() {
    let names = file_names("bad-");
    assert_eq!(names.len(), 45);

    for name in &names {
        for result in decode_both_ways(name) {
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{name}: no error from the decoder"));
            assert_eq!(
                error == Error::InputEof,
                BAD_UNFINISHED.contains(&name.as_str()),
                "{name}: {error}"
            );
        }
    }
}

/// SDK 9.20 returns less of a damaged block, and so does 16.04 if the block has a filter.
#[test]
#[cfg(not(feature = "sdk-9-20"))]
fn damaged_files_give_the_same_output_as_xz_utils() {
    // The damaged byte, the error, and the size and SHA-256 of the output of `xz -dc` from XZ Utils 5.8.5.
    let mut cases = vec![(
        "good-1-lzma2-1.xz",
        212,
        Error::Data,
        227,
        "87c425c7e6cea375425c05079f262f9d678d4428b5c2786d7b9295c58a8f28d6",
    )];
    if cfg!(not(feature = "sdk-16-04")) {
        cases.extend([
            (
                "good-1-delta-lzma2.tiff.xz",
                25_658,
                Error::Data,
                357_160,
                "80055cd3d6e8db267c8bf6d2e643a5b2a257cd64ddbca2a8daaf0cc8b5ca8cb3",
            ),
            (
                "good-1-3delta-lzma2.xz",
                264,
                // The data is stored without compression, so only the check is wrong.
                Error::Crc,
                457,
                "3df98f567370157b4520e26dc3d6d8723263298350f826a8dfe5a4bf9e322bda",
            ),
        ]);
    }

    for (name, position, expected, expected_len, expected_sha256) in cases {
        let mut input = read_file(name);
        input[position] ^= 0x10;

        for (input_len, output_len) in [(input.len(), OUTPUT_LEN), (input.len(), 100), (1, 1)] {
            let context = format!("{name}: input by {input_len}, output by {output_len}");
            let mut decoder = Decoder::new().unwrap();
            let mut buffer = vec![0_u8; output_len];
            let mut output = Vec::new();
            let mut offset = 0;

            let error = loop {
                let end = input.len().min(offset + input_len);
                match decoder.process(&input[offset..end], &mut buffer, LzmaAction::Run) {
                    Ok((consumed, written)) => {
                        assert!(consumed != 0 || written != 0, "{context}: no error");
                        offset += consumed;
                        output.extend_from_slice(&buffer[..written]);
                    }
                    Err(error) => break error,
                }
            };

            assert_eq!(error, expected, "{context}");
            assert_eq!(output.len(), expected_len, "{context}");
            assert_eq!(sha256_hex(&output), expected_sha256, "{context}");
        }
    }
}

#[test]
fn output_size_does_not_change_the_error() {
    let mut names = file_names("bad-");
    names.extend(file_names("unsupported-"));

    for name in &names {
        let input = read_file(name);
        let expected = decode(&mut Decoder::new().unwrap(), &input, input.len()).err();

        for (input_len, output_len) in [(input.len(), 1), (input.len(), 13), (1, 1)] {
            let result = decode_into(&mut Decoder::new().unwrap(), &input, input_len, output_len);
            assert_eq!(
                result.err(),
                expected,
                "{name}: input by {input_len}, output by {output_len}"
            );
        }
    }
}

#[test]
fn wrong_checks_are_reported_as_crc_errors() {
    let names = file_names("bad-1-check-");
    assert_eq!(names.len(), 4);

    for name in &names {
        for result in decode_both_ways(name) {
            assert_eq!(result.err(), Some(Error::Crc), "{name}");
        }
    }
}

#[test]
fn partial_padding_at_the_end_is_a_data_error() {
    for result in decode_both_ways("bad-0pad-empty.xz") {
        assert_eq!(result.err(), Some(Error::Data));
    }
}

#[test]
fn unsupported_headers_fail() {
    // This file has two LZMA2 filters. SDK 9.20 and 16.04 set up both and fail on the data.
    let filter_flags_3 = if cfg!(any(feature = "sdk-9-20", feature = "sdk-16-04")) {
        Error::Data
    } else {
        Error::Unsupported
    };

    for (name, expected) in [
        ("unsupported-block_header.xz", Error::Archive),
        ("unsupported-filter_flags-1.xz", Error::Unsupported),
        ("unsupported-filter_flags-2.xz", Error::Unsupported),
        ("unsupported-filter_flags-3.xz", filter_flags_3),
    ] {
        for result in decode_both_ways(name) {
            assert_eq!(result.err().as_ref(), Some(&expected), "{name}");
        }
    }
}

#[test]
fn an_error_is_kept_until_reset() {
    let good = read_file("good-1-check-crc32.xz");
    let mut names = file_names("bad-");
    names.extend(file_names("unsupported-"));

    for name in &names {
        let input = read_file(name);

        for chunk_len in [input.len(), 13, 1] {
            let mut decoder = Decoder::new().unwrap();
            let Err(first) = decode(&mut decoder, &input, chunk_len) else {
                continue;
            };
            // The decoder can still be used after this error.
            if first == Error::InputEof {
                continue;
            }

            let mut output = [0_u8; 64];
            for action in [LzmaAction::Run, LzmaAction::Finish] {
                let result = decoder.process(&input, &mut output, action);
                assert_eq!(result, Err(first.clone()), "{name}");
            }

            // The same file again, because the SDK may reuse the filters it has already set up.
            decoder.reset();
            let again = decode(&mut decoder, &input, chunk_len);
            assert_eq!(again.err(), Some(first), "{name}");

            decoder.reset();
            let decoded = decode(&mut decoder, &good, good.len())
                .unwrap_or_else(|error| panic!("{name}: {error} after reset"));
            assert!(decoded.finished, "{name}");
        }
    }
}

#[test]
fn unknown_check_type_is_not_verified() {
    assert_decodes("unsupported-check.xz", HELLO);
}
