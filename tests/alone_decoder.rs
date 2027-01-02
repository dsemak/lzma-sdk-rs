//! The header and the memory limit of the `.lzma` decoder.

mod common;

use lzma_sdk::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits, PosBits};
use lzma_sdk::{AloneDecoder, AloneEncoder, Error, LzmaAction, LzmaOptions, Stream};

use common::{
    decode, lzma_file, lzma_header, raise_limit, raw_lzma, read_file, text, BUFFER_SIZES, HELLO,
};

/// Offset of the data in a `.lzma` file.
const DATA_START: usize = 13;

#[test]
fn a_wrong_first_byte_means_another_format() {
    for first in 0..=u8::MAX {
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = AloneDecoder::new().unwrap();
            // The first byte is enough to know it.
            let (_, result) = decode(&mut decoder, &[first], buffer_sizes);
            // (4 * 5 + 4) * 9 + 8 is the largest valid value.
            let expected = if first <= 224 {
                Error::InputEof
            } else {
                Error::NoArchive
            };
            assert_eq!(result, Err(expected), "{first:#x}");
            assert_eq!(decoder.total_in(), u64::from(first <= 224), "{first:#x}");
        }
    }
}

#[test]
fn the_lc_lp_check_refuses_only_large_sums() {
    for first in 0..=u8::MAX {
        let (lc, lp) = (first % 9, first / 9 % 5);
        let is_accepted = first <= 224 && lc + lp <= 4;
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = AloneDecoder::with_lc_lp_check(u64::MAX).unwrap();
            // The option stays after a reset.
            for _ in 0..2 {
                let (_, result) = decode(&mut decoder, &[first, 0, 0], buffer_sizes);
                let (expected, total_in) = if is_accepted {
                    (Error::InputEof, 3)
                } else {
                    (Error::NoArchive, 0)
                };
                assert_eq!(result, Err(expected), "{first:#x}");
                assert_eq!(decoder.total_in(), total_in, "{first:#x}");
                decoder.reset();
            }
        }
    }
}

#[test]
fn the_lc_lp_check_changes_nothing_else() {
    let data = text(3000, 3000);
    let compressed = lzma_file(&data, 1 << 12);
    // `AutoDecoder` refuses these dictionary sizes.
    for dict_size in [0, 1, 4097, 5_000_000] {
        let input = [&lzma_header(dict_size, None)[..], &compressed[DATA_START..]].concat();
        let mut decoder = AloneDecoder::with_lc_lp_check(1).unwrap();
        let error = decode(&mut decoder, &input, (100, 100)).1.unwrap_err();
        raise_limit(&mut decoder, error);
        let input = [&input[DATA_START..], b"other data"].concat();
        let decoded = decode(&mut decoder, &input, (100, 100));
        assert!(decoded == (data.clone(), Ok(())), "{dict_size}");
        assert_eq!(decoder.total_in(), compressed.len() as u64);
    }

    // `AutoDecoder` also refuses a known size of 256 GiB or more.
    let mut decoder = AloneDecoder::with_lc_lp_check(u64::MAX).unwrap();
    let header = lzma_header(1 << 12, Some(1 << 38));
    let (_, result) = decode(&mut decoder, &header, (100, 100));
    assert_eq!(result, Err(Error::InputEof));
}

#[test]
fn a_dictionary_of_any_size_is_accepted() {
    let data = text(3000, 3000);
    let compressed = lzma_file(&data, 1 << 12);
    for dict_size in [0, 1, 4095, 4096, 4097, 5_000_000] {
        for size in [None, Some(data.len() as u64)] {
            let input = [&lzma_header(dict_size, size)[..], &compressed[DATA_START..]].concat();
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = AloneDecoder::new().unwrap();
                let decoded = decode(&mut decoder, &input, buffer_sizes);
                assert!(decoded == (data.clone(), Ok(())), "{dict_size}, {size:?}");
            }
        }
    }
}

#[test]
fn decoding_goes_on_after_the_memory_limit_was_raised() {
    let data = text(100_000, 60_000);
    let input = lzma_file(&data, 1 << 16);
    for buffer_sizes in BUFFER_SIZES {
        let stream = Stream::new();
        let mut decoder = stream.alone_decoder_with_memory_limit(1).unwrap();
        let (output, result) = decode(&mut decoder, &input, buffer_sizes);
        assert_eq!(output, b"");
        assert_eq!(decoder.total_in(), DATA_START as u64);
        let required = raise_limit(&mut decoder, result.unwrap_err());
        assert!((1 << 16..(1 << 16) + (1 << 15)).contains(&required));

        let decoded = decode(&mut decoder, &input[DATA_START..], buffer_sizes);
        assert!(decoded == (data.clone(), Ok(())));

        // The limit and the memory stay after a reset, and the memory is used again.
        decoder.reset();
        assert_eq!(decoder.memory_limit(), required);
        assert_eq!(decoder.memory_usage(), required);
        assert!(decode(&mut decoder, &input, buffer_sizes) == (data.clone(), Ok(())));
    }
}

#[test]
fn the_largest_dictionary_needs_no_more_memory_than_the_data() {
    for (size, max_required) in [(None, u64::MAX), (Some(HELLO.len() as u64), 1 << 16)] {
        let name = match size {
            Some(_) => "good-known_size-without_eopm.lzma",
            None => "good-unknown_size-with_eopm.lzma",
        };
        let input = [&lzma_header(u32::MAX, size), &read_file(name)[DATA_START..]].concat();
        let mut decoder = AloneDecoder::with_memory_limit(1).unwrap();
        let error = decode(&mut decoder, &input, (100, 100)).1.unwrap_err();
        let required = raise_limit(&mut decoder, error);
        assert!(required <= max_required, "{required}");
        if size.is_none() {
            assert!(required > u64::from(u32::MAX));
            continue;
        }
        let decoded = decode(&mut decoder, &input[DATA_START..], (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())));
    }
}

#[test]
fn sizes_of_4_gib_and_more_need_the_whole_dictionary() {
    const DICT_SIZE: u32 = 1 << 20;
    for size in [1 << 32, (1 << 32) + 1, u64::MAX - 1] {
        let mut decoder = AloneDecoder::with_memory_limit(1).unwrap();
        let header = lzma_header(DICT_SIZE, Some(size));
        let error = decode(&mut decoder, &header, (100, 100)).1.unwrap_err();
        let required = raise_limit(&mut decoder, error);
        assert!(required > u64::from(DICT_SIZE), "{size}: {required}");
    }
}

#[test]
fn known_sizes_below_the_dictionary_size_decode() {
    const DICT_SIZE: u32 = 1 << 20;
    for len in [0, 1, 4095, 4096, 4097, 5000, 70_001] {
        // The matches go back to the start of the data.
        let data = text(len, len.max(1));
        for end_marker in [EndMarkerMode::Enabled, EndMarkerMode::Disabled] {
            let encoded = raw_lzma(&data, DICT_SIZE, end_marker);
            let file =
                |size: usize| [&lzma_header(DICT_SIZE, Some(size as u64))[..], &encoded].concat();
            for buffer_sizes in BUFFER_SIZES.into_iter().chain([(1 << 20, len + 1)]) {
                let context = format!("{len} bytes, {end_marker:?}, by {buffer_sizes:?}");
                let mut decoder = AloneDecoder::new().unwrap();
                let input = [file(len), b"other data".to_vec()].concat();
                let decoded = decode(&mut decoder, &input, buffer_sizes);
                assert!(decoded == (data.clone(), Ok(())), "{context}");
                assert_eq!(decoder.total_in(), file(len).len() as u64, "{context}");

                if len == 0 {
                    continue;
                }
                let mut decoder = AloneDecoder::new().unwrap();
                let (output, result) = decode(&mut decoder, &file(len - 1), buffer_sizes);
                assert_eq!(result, Err(Error::Data), "{context}");
                assert!(data.starts_with(&output), "{context}");
            }
        }
    }
}

#[test]
fn a_reset_at_any_place_starts_a_new_file() {
    let first = read_file("good-unknown_size-with_eopm.lzma");
    let second = read_file("good-known_size-without_eopm.lzma");
    let mut decoder = AloneDecoder::new().unwrap();
    for len in 0..=first.len() {
        let mut offset = 0;
        while offset < len {
            let result = decoder.process(&first[offset..len], &mut [0; 40], LzmaAction::Run);
            offset += result.unwrap().0;
        }
        decoder.reset();
        assert_eq!((decoder.total_in(), decoder.total_out()), (0, 0));
        let decoded = decode(&mut decoder, &second, (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{len} bytes");
        decoder.reset();
    }
}

#[test]
fn files_with_other_literal_and_position_bits_decode_after_a_reset() {
    let data = text(3000, 3000);
    // The dictionary has the same size in all files.
    let files = [(0, 0, 0), (4, 0, 2), (0, 4, 2), (0, 4, 4), (3, 0, 2)].map(|(lc, lp, pb)| {
        let options = LzmaOptions::builder()
            .dict_size(1 << 12)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(lc).unwrap())
            .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
            .pos_bits(PosBits::new(pb).unwrap())
            .build();
        let mut encoder = AloneEncoder::new(options).unwrap();
        let mut file = vec![0; 1 << 14];
        let result = encoder.process(&data, &mut file, LzmaAction::Finish);
        assert!(encoder.is_finished());
        file.truncate(result.unwrap().1);
        file
    });

    let mut decoder = AloneDecoder::new().unwrap();
    for first in &files {
        for second in &files {
            for file in [first, second] {
                let decoded = decode(&mut decoder, file, (100, 100));
                assert!(decoded == (data.clone(), Ok(())), "{}", file[0]);
                decoder.reset();
            }
        }
    }
}

#[test]
fn rejects_truncated_header_on_finish() {
    let mut decoder = AloneDecoder::new().unwrap();
    let mut output = vec![0u8; 16];
    let result = decoder.process(&[0u8; 4], &mut output, LzmaAction::Finish);
    assert_eq!(result, Ok((4, 0)));
    for _ in 0..2 {
        let result = decoder.process(&[], &mut output, LzmaAction::Finish);
        assert_eq!(result, Err(Error::InputEof));
    }
}

#[test]
fn decodes_known_size_without_end_marker() {
    let encoded = [
        93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 41, 29, 32, 0,
    ];
    let mut decoder = AloneDecoder::new().unwrap();
    let mut output = vec![0u8; 64];
    let (_, written) = decoder
        .process(&encoded, &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(&output[..written], b"Hello\nWorld!\n");
    assert!(decoder.is_finished());
}

#[test]
fn rejects_mismatched_known_size_with_end_marker() {
    let encoded = [
        93, 0, 16, 0, 0, 14, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 42, 104, 23, 21, 255, 255, 117, 248, 0, 0,
    ];
    let mut decoder = AloneDecoder::new().unwrap();
    let mut output = vec![0u8; 64];
    let (consumed, written) = decoder
        .process(&encoded, &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(&output[..written], b"Hello\nWorld!\n");
    assert!(!decoder.is_finished());

    let result = decoder.process(&encoded[consumed..], &mut output, LzmaAction::Finish);
    assert_eq!(result, Err(Error::Data));
}

#[test]
fn calls_after_the_end_of_a_stream_do_nothing() {
    let with_size = [
        93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 41, 29, 32, 0,
    ];
    let mut with_marker = [0_u8; 64];
    let (_, len) = AloneEncoder::new(LzmaOptions::default())
        .unwrap()
        .process(b"abc", &mut with_marker, LzmaAction::Finish)
        .unwrap();

    for encoded in [&with_size[..], &with_marker[..len]] {
        let mut decoder = AloneDecoder::new().unwrap();
        let mut output = [0_u8; 64];
        decoder
            .process(encoded, &mut output, LzmaAction::Finish)
            .unwrap();
        assert!(decoder.is_finished());
        let totals = (decoder.total_in(), decoder.total_out());

        for input in [&[][..], &[0], b"more", encoded] {
            for action in [LzmaAction::Run, LzmaAction::Finish] {
                for output in [&mut output[..], &mut []] {
                    assert_eq!(decoder.process(input, output, action), Ok((0, 0)));
                    assert!(decoder.is_finished());
                }
            }
        }
        let result = decoder.process(&[], &mut output, LzmaAction::SyncFlush);
        assert_eq!(result, Err(Error::Param));
        assert_eq!((decoder.total_in(), decoder.total_out()), totals);
    }
}
