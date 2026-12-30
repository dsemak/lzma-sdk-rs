//! Decodes the `.lz` and `.lzma` files from the XZ Utils test suite with the decoder of the format, and
//! these and the `.xz` files with the decoder that detects the format.
//!
//! Tests in this file must not call the encoder, `crc32`, `Crc64` or `Archive`. They fill the CRC
//! tables for the whole process and would hide a decoder that does not do it itself.

mod common;

use lzma_sdk::{AloneDecoder, AutoDecoder, Decoder, Error, Format, LzipDecoder};

use common::{decode, file_names, read_file, FileDecoder, BUFFER_SIZES, HELLO};

/// The file, the result and the number of bytes consumed if it is good. The error is the one of `xz -dc`
/// from XZ Utils 5.8.5, which does not have one of its own for a wrong CRC32. Files with a damaged or
/// unknown header give no output. For the others it is `HELLO`, also before the error.
const LZIP_FILES: &[(&str, Result<u64, Error>)] = &[
    ("bad-1-v0-uncomp-size.lz", Err(Error::Data)),
    ("bad-1-v1-crc32.lz", Err(Error::Crc)),
    ("bad-1-v1-dict-1.lz", Err(Error::Data)),
    ("bad-1-v1-dict-2.lz", Err(Error::Data)),
    ("bad-1-v1-magic-1.lz", Err(Error::NoArchive)),
    ("bad-1-v1-magic-2.lz", Err(Error::NoArchive)),
    ("bad-1-v1-member-size.lz", Err(Error::Data)),
    ("bad-1-v1-trailing-magic.lz", Err(Error::InputEof)),
    ("bad-1-v1-uncomp-size.lz", Err(Error::Data)),
    ("good-1-v0-trailing-1.lz", Ok(42)),
    ("good-1-v0.lz", Ok(42)),
    ("good-1-v1-trailing-1.lz", Ok(50)),
    // The other data starts with `LZI`.
    ("good-1-v1-trailing-2.lz", Ok(53)),
    ("good-1-v1.lz", Ok(50)),
    ("good-2-v0-v1.lz", Ok(78)),
    ("good-2-v1-v0.lz", Ok(78)),
    ("good-2-v1-v1.lz", Ok(86)),
    ("unsupported-1-v234.lz", Err(Error::Unsupported)),
];

/// The same for `.lzma` files, with the output.
const LZMA_FILES: &[(&str, Result<u64, Error>, &[u8])] = &[
    ("bad-too_big_size-with_eopm.lzma", Err(Error::Data), HELLO),
    (
        "bad-too_small_size-without_eopm-1.lzma",
        Err(Error::Data),
        b"Hello\nWorld!",
    ),
    (
        "bad-too_small_size-without_eopm-2.lzma",
        Err(Error::Data),
        b"Hel",
    ),
    (
        "bad-too_small_size-without_eopm-3.lzma",
        Err(Error::Data),
        b"Hello\nYel",
    ),
    (
        "bad-unknown_size-without_eopm.lzma",
        Err(Error::InputEof),
        HELLO,
    ),
    ("good-known_size-with_eopm.lzma", Ok(37), HELLO),
    ("good-known_size-without_eopm.lzma", Ok(31), HELLO),
    ("good-unknown_size-with_eopm.lzma", Ok(37), HELLO),
];

fn assert_result(
    decoder: &mut dyn FileDecoder,
    name: &str,
    expected: &Result<u64, Error>,
    expected_output: &[u8],
) {
    let input = read_file(name);
    for buffer_sizes in BUFFER_SIZES {
        let (output, result) = decode(decoder, &input, buffer_sizes);
        let result = result.map(|()| decoder.totals().0);
        assert_eq!(&result, expected, "{name} by {buffer_sizes:?}");
        assert_eq!(output, expected_output, "{name} by {buffer_sizes:?}");
        decoder.reset();
    }
}

#[test]
fn lz_files_decode_or_fail_like_in_xz_utils() {
    let names: Vec<_> = LZIP_FILES.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, file_names("lz"));

    for (name, expected) in LZIP_FILES {
        let is_header_bad = ["dict", "magic-", "v234"]
            .iter()
            .any(|part| name.contains(part));
        let output = if is_header_bad { &[][..] } else { HELLO };
        assert_result(&mut LzipDecoder::new().unwrap(), name, expected, output);
        assert_result(&mut AutoDecoder::new().unwrap(), name, expected, output);
    }
}

#[test]
fn lzma_files_decode_or_fail_like_in_xz_utils() {
    let names: Vec<_> = LZMA_FILES.iter().map(|(name, ..)| *name).collect();
    assert_eq!(names, file_names("lzma"));

    for (name, expected, output) in LZMA_FILES {
        assert_result(&mut AloneDecoder::new().unwrap(), name, expected, output);
        assert_result(&mut AutoDecoder::new().unwrap(), name, expected, output);
    }
}

/// The results of `Decoder` are compared with those of `xz` in another test.
#[test]
fn xz_files_give_the_same_result_if_the_format_is_detected() {
    let names = file_names("xz");
    assert!(names.len() > 70);
    for name in &names {
        let input = read_file(name);
        for buffer_sizes in [(input.len(), 1 << 20), (1, 1 << 20), (1, 1)] {
            let mut decoder = Decoder::new().unwrap();
            let expected = decode(&mut decoder, &input, buffer_sizes);
            let mut auto = AutoDecoder::new().unwrap();
            let result = decode(&mut auto, &input, buffer_sizes);
            assert!(
                result == expected,
                "{name}: {:?} and not {:?}",
                result.1,
                expected.1
            );
            if input[0] == 0xfd {
                assert_eq!(auto.format(), Some(Format::Xz), "{name}");
                assert_eq!(auto.total_in(), decoder.total_in(), "{name}");
                assert_eq!(auto.check_id(), decoder.check_id(), "{name}");
            } else {
                assert_eq!(expected.1, Err(Error::NoArchive), "{name}");
            }
        }
    }
}
