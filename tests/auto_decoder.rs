//! The decoder that detects the format of a file.

mod common;

use lzma_sdk::{
    AutoDecoder, CheckNotice, DecoderOptions, Error, Format, Lzma2Options, LzmaAction, LzmaOptions,
    XzOptions,
};

use common::{
    decode, lzip_member, lzma_file, lzma_header, raise_limit, read_file, text, BUFFER_SIZES, HELLO,
};

const LZMA: &str = "good-unknown_size-with_eopm.lzma";

/// A file of every format with `HELLO`, its format and its check ID.
const HELLO_FILES: [(&str, Format, u8); 5] = [
    ("good-1-check-crc64.xz", Format::Xz, 4),
    ("good-1-v1.lz", Format::Lzip, 1),
    (LZMA, Format::Lzma, 0),
    ("good-1-check-none.xz", Format::Xz, 0),
    ("good-known_size-without_eopm.lzma", Format::Lzma, 0),
];

fn decoder(options: DecoderOptions) -> AutoDecoder {
    AutoDecoder::with_options(options).unwrap()
}

fn xz_file(data: &[u8], dict_size: u32) -> Vec<u8> {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    let options =
        XzOptions::default().with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma));
    lzma_sdk::xz::compress(data, &options).unwrap().compressed
}

#[test]
fn the_format_is_known_after_the_first_byte() {
    for (name, format, check_id) in HELLO_FILES {
        let input = read_file(name);
        let mut decoder = AutoDecoder::new().unwrap();
        assert_eq!(
            decoder.process(&[], &mut [0; 9], LzmaAction::Run),
            Ok((0, 0))
        );
        assert_eq!((decoder.format(), decoder.check_id()), (None, None));
        let result = decoder.process(&input[..1], &mut [], LzmaAction::Run);
        assert_eq!(result, Ok((1, 0)));
        assert_eq!(decoder.format(), Some(format), "{name}");

        let decoded = decode(&mut decoder, &input[1..], (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{name}");
        assert_eq!(decoder.check_id(), Some(check_id), "{name}");
        decoder.reset();
        assert_eq!((decoder.format(), decoder.check_id()), (None, None));
    }
}

#[test]
fn an_empty_file_is_truncated() {
    let mut decoder = AutoDecoder::new().unwrap();
    for output in [&mut [][..], &mut [0; 9]] {
        let result = decoder.process(&[], output, LzmaAction::Finish);
        assert_eq!(result, Err(Error::InputEof));
    }
    let result = decoder.process(b"L", &mut [0; 9], LzmaAction::SyncFlush);
    assert_eq!(result, Err(Error::Param));
    assert_eq!(decoder.format(), None);
    let decoded = decode(&mut decoder, &read_file(LZMA), (1, 1));
    assert_eq!(decoded, (HELLO.to_vec(), Ok(())));
}

#[test]
fn unlikely_lzma_headers_are_refused() {
    let data = read_file(LZMA)[13..].to_vec();
    let result_of = |header: &[u8]| {
        let input = [header, &data].concat();
        let results = BUFFER_SIZES.map(|buffer_sizes| {
            // A dictionary of 4 GiB is not allocated.
            let mut decoder = decoder(DecoderOptions::new().with_memory_limit(1 << 20));
            match decode(&mut decoder, &input, buffer_sizes).1 {
                Err(Error::MemoryLimit { .. }) => Ok(()),
                result => result,
            }
        });
        assert!(results.iter().all(|result| *result == results[0]));
        results[0].clone()
    };

    for power in 1..32 {
        let size = 1_u32 << power;
        for size in [size, size + size / 2] {
            assert_eq!(result_of(&lzma_header(size, None)), Ok(()), "{size}");
        }
        for size in [size + size / 4, size + 1, size - 1] {
            let is_likely = size <= 4 || size == 6;
            let expected = if is_likely {
                Ok(())
            } else {
                Err(Error::NoArchive)
            };
            assert_eq!(result_of(&lzma_header(size, None)), expected, "{size}");
        }
    }
    assert_eq!(result_of(&lzma_header(0, None)), Ok(()));
    assert_eq!(result_of(&lzma_header(u32::MAX, None)), Ok(()));
    assert_eq!(
        result_of(&lzma_header(u32::MAX - 1, None)),
        Err(Error::NoArchive)
    );

    // The data is shorter than these sizes.
    let result = result_of(&lzma_header(1 << 12, Some((1 << 38) - 1)));
    assert_eq!(result, Err(Error::Data));
    for size in [1 << 38, u64::MAX - 1] {
        let result = result_of(&lzma_header(1 << 12, Some(size)));
        assert_eq!(result, Err(Error::NoArchive), "{size}");
    }

    for first in 0..=u8::MAX {
        if [0xfd, b'L'].contains(&first) {
            continue;
        }
        let (lc, lp) = (first % 9, first / 9 % 5);
        let result = decode(&mut AutoDecoder::new().unwrap(), &[first], (1, 1)).1;
        let expected = if first < 225 && lc + lp <= 4 {
            Error::InputEof
        } else {
            Error::NoArchive
        };
        assert_eq!(result, Err(expected), "{first:#x}");
    }
}

#[test]
fn data_after_the_end_depends_on_the_format() {
    for (name, format, _) in HELLO_FILES {
        let file = read_file(name);
        for tail in [&[0; 4][..], b"x", &file] {
            let input = [file.as_slice(), tail].concat();
            for buffer_sizes in BUFFER_SIZES {
                let context = format!("{name}, {} more bytes, {buffer_sizes:?}", tail.len());
                let mut one = decoder(DecoderOptions::new().with_concatenated(false));
                let decoded = decode(&mut one, &input, buffer_sizes);
                assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{context}");
                assert_eq!(one.total_in(), file.len() as u64, "{context}");

                let mut several = AutoDecoder::new().unwrap();
                let (output, result) = decode(&mut several, &input, buffer_sizes);
                let is_same_file = tail.len() == file.len();
                let (count, expected) = match format {
                    Format::Lzma => (1, Err(Error::Data)),
                    Format::Xz if tail == b"x" => (1, Err(Error::InputEof)),
                    _ => (if is_same_file { 2 } else { 1 }, Ok(())),
                };
                assert_eq!(result, expected, "{context}");
                assert_eq!(output, HELLO.repeat(count), "{context}");
            }
        }
    }
}

#[test]
fn an_lzma_file_ends_with_the_input() {
    for name in [LZMA, "good-known_size-without_eopm.lzma"] {
        let input = read_file(name);
        for concatenated in [false, true] {
            let options = DecoderOptions::new().with_concatenated(concatenated);
            let mut decoder = decoder(options);
            let result = decoder.process(&input, &mut [0; 64], LzmaAction::Run);
            assert_eq!(result, Ok((input.len(), HELLO.len())));
            assert_eq!(decoder.is_finished(), !concatenated);
            for _ in 0..2 {
                let result = decoder.process(&[], &mut [], LzmaAction::Finish);
                assert_eq!(result, Ok((0, 0)));
                assert!(decoder.is_finished());
            }
        }
    }
}

#[test]
fn notices_come_for_every_format() {
    let options = DecoderOptions::new;
    let no_check = || options().with_tell_no_check(true);
    let any = || options().with_tell_any_check(true);
    let check = |id| Some(CheckNotice::Check(id));
    let none = Some(CheckNotice::NoCheck);
    // The first two are for the options `no_check` and `any`, the last one is for both together. The
    // number is the position of the notice.
    for (name, position, expected) in [
        ("good-1-check-none.xz", 12, [none, check(0), none]),
        ("good-1-check-crc64.xz", 12, [None, check(4), check(4)]),
        ("good-1-v0.lz", 5, [None, check(1), check(1)]),
        (LZMA, 1, [none, check(0), none]),
    ] {
        let input = read_file(name);
        let all_options = [no_check(), any(), no_check().with_tell_any_check(true)];
        for (options, expected) in all_options.into_iter().zip(expected) {
            let mut decoder = decoder(options);
            for _ in 0..2 {
                let mut notices = Vec::new();
                let mut output = Vec::new();
                let mut offset = 0;
                while !decoder.is_finished() {
                    let mut buffer = [0; 20];
                    let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
                    let (consumed, written) = result.unwrap();
                    offset += consumed;
                    output.extend_from_slice(&buffer[..written]);
                    if let Some(notice) = decoder.check_notice() {
                        notices.push((offset, notice));
                    }
                }
                assert_eq!(output, HELLO, "{name}");
                let expected: Vec<_> = expected
                    .map(|notice| (position, notice))
                    .into_iter()
                    .collect();
                assert_eq!(notices, expected, "{name}");
                decoder.reset();
                assert_eq!(decoder.check_notice(), None);
            }
        }
    }
}

#[test]
fn a_notice_does_not_come_before_the_last_byte_of_a_stream() {
    let data = text(1000, 100);
    let options = XzOptions::default()
        .with_block_size(1 << 16)
        .with_force_write_sizes_in_header(true);
    let xz = lzma_sdk::xz::compress(&data, &options).unwrap().compressed;
    for file in [xz, lzip_member(&data, 1, 16)] {
        let input = file.repeat(2);
        let mut decoder = decoder(DecoderOptions::new().with_tell_any_check(true));
        let mut run = |output: &mut [u8], action| {
            let offset = decoder.total_in() as usize;
            let result = decoder.process(&input[offset..], output, action);
            let written = result.map(|(_, written)| written);
            (written, decoder.check_notice().is_some())
        };
        let mut output = vec![0; data.len()];
        assert_eq!(run(&mut output, LzmaAction::Finish), (Ok(0), true));
        // The last byte is decoded, but there is no room for it.
        let (start, last) = output.split_at_mut(data.len() - 1);
        assert_eq!(run(start, LzmaAction::Finish), (Ok(start.len()), false));
        let result = run(&mut [], LzmaAction::Finish);
        assert_eq!(result, (Err(Error::OutputEof), false));
        let result = run(last, LzmaAction::SyncFlush);
        assert_eq!(result, (Err(Error::Param), false));
        assert_eq!(run(last, LzmaAction::Finish), (Ok(1), true));
        assert!(output == data);

        output.fill(0);
        assert_eq!(
            run(&mut output, LzmaAction::Finish),
            (Ok(data.len()), false)
        );
        assert!(output == data);
        assert!(decoder.is_finished());
    }
}

#[test]
fn a_notice_is_gone_after_a_refused_action() {
    for (name, ..) in HELLO_FILES {
        let input = read_file(name);
        let mut decoder = decoder(DecoderOptions::new().with_tell_any_check(true));
        let result = decoder.process(&input, &mut [0; 40], LzmaAction::Run);
        assert!(decoder.check_notice().is_some(), "{name}");
        let rest = &input[result.unwrap().0..];

        let result = decoder.process(rest, &mut [0; 40], LzmaAction::SyncFlush);
        assert_eq!(result, Err(Error::Param), "{name}");
        assert_eq!(decoder.check_notice(), None, "{name}");
        let decoded = decode(&mut decoder, rest, (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{name}");
    }
}

#[test]
fn a_wrong_check_can_be_ignored() {
    for name in ["bad-1-check-crc64.xz", "bad-1-v1-crc32.lz", LZMA] {
        let mut decoder = decoder(DecoderOptions::new().with_ignore_check(true));
        let decoded = decode(&mut decoder, &read_file(name), (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{name}");
    }
}

#[test]
fn the_memory_limit_works_at_any_time_and_with_every_format() {
    let data = text(100_000, 60_000);
    let files = [
        xz_file(&data, 1 << 16),
        lzip_member(&data, 1, 16),
        lzma_file(&data, 1 << 16),
    ];
    for file in &files {
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = decoder(DecoderOptions::new().with_memory_limit(100_000_000));
            assert_eq!(decoder.memory_limit(), 100_000_000);
            let usage = decoder.memory_usage();
            assert!(usage > 0);
            let error = Error::MemoryLimit {
                required: usage,
                limit: usage - 1,
            };
            assert_eq!(decoder.set_memory_limit(usage - 1), Err(error));
            assert_eq!(decoder.memory_limit(), 100_000_000);
            assert_eq!(decoder.set_memory_limit(usage), Ok(()));

            let (mut output, result) = decode(&mut decoder, file, buffer_sizes);
            let required = raise_limit(&mut decoder, result.unwrap_err());
            assert!((1 << 16..(1 << 16) + (1 << 16)).contains(&required));
            let offset = usize::try_from(decoder.total_in()).unwrap();
            let (rest, result) = decode(&mut decoder, &file[offset..], buffer_sizes);
            assert_eq!(result, Ok(()));
            output.extend_from_slice(&rest);
            assert!(output == data);
            assert_eq!(decoder.memory_usage(), required);

            // The limit is also valid for the next file, whatever its format is.
            for next in &files {
                let limit = decoder.memory_limit();
                decoder.reset();
                assert_eq!(decoder.memory_limit(), limit);
                let usage = decoder.memory_usage();
                let error = Error::MemoryLimit {
                    required: usage,
                    limit: 1 << 12,
                };
                assert_eq!(decoder.set_memory_limit(1 << 12), Err(error));
                assert_eq!(decoder.set_memory_limit(1 << 17), Ok(()));
                assert!(decode(&mut decoder, next, buffer_sizes) == (data.clone(), Ok(())));
                assert!(decoder.memory_usage() < 1 << 17);
            }
        }
    }
}

#[test]
fn a_notice_comes_once_and_before_the_memory_limit() {
    let options = DecoderOptions::new()
        .with_tell_any_check(true)
        .with_memory_limit(1);
    for (name, _, check_id) in HELLO_FILES {
        let input = read_file(name);
        let mut decoder = decoder(options.clone());
        let result = decoder.process(&input, &mut [0; 40], LzmaAction::Run);
        assert_eq!(decoder.check_notice(), Some(CheckNotice::Check(check_id)));
        let start = result.unwrap().0;

        let (output, result) = decode(&mut decoder, &input[start..], (100, 100));
        assert_eq!(output, b"", "{name}");
        raise_limit(&mut decoder, result.unwrap_err());
        assert_eq!(decoder.check_notice(), None, "{name}");

        let offset = usize::try_from(decoder.total_in()).unwrap();
        let result = decoder.process(&input[offset..], &mut [0; 40], LzmaAction::Finish);
        assert_eq!(result.unwrap().1, HELLO.len(), "{name}");
        assert_eq!(decoder.check_notice(), None, "{name}");
    }
}

#[test]
fn a_reset_at_any_place_starts_a_file_of_any_format() {
    let options = DecoderOptions::new().with_tell_any_check(true);
    let mut decoder = decoder(options);
    for (first, ..) in HELLO_FILES {
        let first = read_file(first);
        for (second, format, check_id) in HELLO_FILES {
            let second = read_file(second);
            for len in 0..=first.len() {
                let mut offset = 0;
                while offset < len {
                    let input = &first[offset..len];
                    let result = decoder.process(input, &mut [0; 40], LzmaAction::Run);
                    offset += result.unwrap().0;
                }
                decoder.reset();
                assert_eq!((decoder.total_in(), decoder.total_out()), (0, 0));
                assert_eq!(decoder.check_notice(), None);
                assert!(!decoder.is_finished());

                let result = decoder.process(&second, &mut [0; 40], LzmaAction::Run);
                assert_eq!(decoder.check_notice(), Some(CheckNotice::Check(check_id)));
                let rest = &second[result.unwrap().0..];
                let decoded = decode(&mut decoder, rest, (100, 100));
                assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{len} bytes");
                assert_eq!(decoder.format(), Some(format));
                decoder.reset();
            }
        }
    }
}

#[test]
fn a_reset_after_an_error_starts_a_new_file() {
    let mut decoder = AutoDecoder::new().unwrap();
    for bad in [
        "bad-1-check-crc32.xz",
        "bad-1-v1-dict-1.lz",
        "bad-1-v1-magic-1.lz",
        "bad-too_big_size-with_eopm.lzma",
    ] {
        for (good, ..) in HELLO_FILES {
            assert!(decode(&mut decoder, &read_file(bad), (100, 100)).1.is_err());
            decoder.reset();
            let decoded = decode(&mut decoder, &read_file(good), (100, 100));
            assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{bad}, {good}");
            decoder.reset();
        }
    }
}

#[test]
fn a_file_cut_at_any_byte_is_truncated_and_can_go_on() {
    for (name, ..) in HELLO_FILES {
        let input = read_file(name);
        for len in 0..input.len() {
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = AutoDecoder::new().unwrap();
                let (mut output, result) = decode(&mut decoder, &input[..len], buffer_sizes);
                assert_eq!(result, Err(Error::InputEof), "{name}: {len} bytes");
                assert_eq!(decoder.total_in(), len as u64);
                let (rest, result) = decode(&mut decoder, &input[len..], buffer_sizes);
                output.extend_from_slice(&rest);
                assert_eq!((&output[..], result), (HELLO, Ok(())), "{name}: {len}");
            }
        }
    }
}
