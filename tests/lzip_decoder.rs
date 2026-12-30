//! Options of the `.lz` decoder, its header and the end of a file.

mod common;

use lzma_sdk::xz::Check;
use lzma_sdk::{CheckNotice, DecoderOptions, Error, LzipDecoder, LzmaAction};

use common::{decode, lzip_member, raise_limit, read_file, text, BUFFER_SIZES, HELLO};

fn decoder(options: DecoderOptions) -> LzipDecoder {
    LzipDecoder::with_options(options).unwrap()
}

#[test]
fn members_of_both_versions_decode() {
    let data = text(100_000, 60_000);
    for version in [0, 1] {
        for (data, power) in [(&data[..], 16), (&data[..3000], 12), (&[], 12)] {
            let member = lzip_member(data, version, power);
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = LzipDecoder::new().unwrap();
                let (output, result) = decode(&mut decoder, &member, buffer_sizes);
                assert_eq!(result, Ok(()));
                assert!(output == data, "version {version}, {} bytes", data.len());
            }
        }
    }
}

#[test]
fn data_after_the_last_member_is_not_consumed() {
    let member = read_file("good-1-v1.lz");
    let bad_dict_size = [&member[..5], &[11], &member[6..]].concat();
    let cases: [(&[u8], Result<usize, Error>); 13] = [
        (b"", Ok(0)),
        (&[0; 8], Ok(0)),
        (b"junk", Ok(0)),
        (b"\xfd7zXZ\0", Ok(0)),
        (b"L", Ok(1)),
        (b"LZ", Ok(2)),
        (b"LZI", Ok(3)),
        (b"LLZIP", Ok(1)),
        (b"LZIp\x01\x0c", Ok(3)),
        // The start of a damaged member.
        (b"LZIP", Err(Error::InputEof)),
        (b"LZIP\x01", Err(Error::InputEof)),
        (b"LZIPx", Err(Error::Unsupported)),
        (&bad_dict_size, Err(Error::Data)),
    ];

    for count in [1, 3] {
        let members = member.repeat(count);
        for (tail, expected) in &cases {
            let input = [members.as_slice(), tail].concat();
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = LzipDecoder::new().unwrap();
                let (output, result) = decode(&mut decoder, &input, buffer_sizes);
                assert_eq!(output, HELLO.repeat(count), "{tail:?}");
                let tail_consumed =
                    result.map(|()| usize::try_from(decoder.total_in()).unwrap() - members.len());
                assert_eq!(&tail_consumed, expected, "{tail:?} by {buffer_sizes:?}");
            }
        }
    }
}

#[test]
fn one_member_ends_right_after_its_footer() {
    for name in ["good-1-v0.lz", "good-1-v1.lz"] {
        let member = read_file(name);
        for tail in [&b""[..], b"LZI", b"LZIPx", b"junk", &member] {
            let input = [member.as_slice(), tail].concat();
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = decoder(DecoderOptions::new().with_concatenated(false));
                let decoded = decode(&mut decoder, &input, buffer_sizes);
                assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{name}");
                assert_eq!(decoder.total_in(), member.len() as u64, "{name}");
            }
        }

        // The end needs neither `Finish` nor room for more output.
        let mut decoder = decoder(DecoderOptions::new().with_concatenated(false));
        let result = decoder.process(&member, &mut [0; HELLO.len()], LzmaAction::Run);
        assert_eq!(result, Ok((member.len(), HELLO.len())));
        assert!(decoder.is_finished());
    }
}

#[test]
fn several_members_are_finished_at_the_end_of_the_input_or_at_other_data() {
    let member = read_file("good-1-v1.lz");
    let mut output = [0; 64];
    for end in [&b""[..], b"L", b"LZI"] {
        for other_data in [None, Some(b"x")] {
            let mut decoder = LzipDecoder::new().unwrap();
            for part in [&member[..], end] {
                let result = decoder.process(part, &mut output, LzmaAction::Run);
                assert_eq!(result.unwrap().0, part.len());
                assert!(!decoder.is_finished());
                let result = decoder.process(&[], &mut output, LzmaAction::Run);
                assert_eq!(result, Ok((0, 0)));
                assert!(!decoder.is_finished());
            }
            let result = match other_data {
                Some(data) => decoder.process(data, &mut [], LzmaAction::Run),
                None => decoder.process(&[], &mut [], LzmaAction::Finish),
            };
            assert_eq!(result, Ok((0, 0)));
            assert!(decoder.is_finished());

            // Nothing starts again after the end.
            for action in [LzmaAction::Run, LzmaAction::Finish] {
                assert_eq!(decoder.process(&member, &mut output, action), Ok((0, 0)));
                assert!(decoder.is_finished());
            }
        }
    }
}

#[test]
fn a_file_must_start_with_a_member() {
    for (input, expected) in [
        (&b""[..], Error::InputEof),
        (b"LZI", Error::InputEof),
        (b"x", Error::NoArchive),
        (b"LZx", Error::NoArchive),
        (b"LZIp\x01\x0c", Error::NoArchive),
        (&[0; 40], Error::NoArchive),
    ] {
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = LzipDecoder::new().unwrap();
            let decoded = decode(&mut decoder, input, buffer_sizes);
            assert_eq!(decoded, (Vec::new(), Err(expected.clone())), "{input:?}");
            assert_eq!(decoder.check_id(), None);
        }
    }
}

#[test]
fn the_decoder_stops_after_every_version_if_the_caller_asks_for_it() {
    let parts = ["good-1-v1.lz", "good-1-v0.lz", "good-1-v1.lz"].map(read_file);
    let input = parts.concat();
    let positions = [5, 50 + 5, 50 + 42 + 5];
    let other_notices = DecoderOptions::new()
        .with_tell_no_check(true)
        .with_tell_unsupported_check(true);

    for (input_len, output_len) in BUFFER_SIZES {
        for (options, expected) in [
            (DecoderOptions::new(), &[][..]),
            (other_notices.clone(), &[]),
            (other_notices.clone().with_tell_any_check(true), &positions),
        ] {
            let mut decoder = decoder(options);
            assert_eq!(decoder.check_id(), None);
            let mut notices = Vec::new();
            let mut output = Vec::new();
            let mut buffer = vec![0; output_len];
            let mut offset = 0;
            while !decoder.is_finished() {
                let end = input.len().min(offset + input_len);
                let action = if end == input.len() {
                    LzmaAction::Finish
                } else {
                    LzmaAction::Run
                };
                let result = decoder.process(&input[offset..end], &mut buffer, action);
                let (consumed, written) = result.unwrap();
                offset += consumed;
                output.extend_from_slice(&buffer[..written]);
                if let Some(notice) = decoder.check_notice() {
                    assert_eq!(notice, CheckNotice::Check(Check::Crc32.id()));
                    notices.push(decoder.total_in());
                }
            }
            assert_eq!(notices, expected);
            assert_eq!(output, HELLO.repeat(3));
            assert_eq!(decoder.check_id(), Some(1));
            assert_eq!(decoder.check_notice(), None);
        }
    }
}

#[test]
fn a_wrong_check_can_be_ignored_but_not_a_wrong_size() {
    for (name, expected) in [
        ("bad-1-v1-crc32.lz", Ok(())),
        ("bad-1-v0-uncomp-size.lz", Err(Error::Data)),
        ("bad-1-v1-uncomp-size.lz", Err(Error::Data)),
        ("bad-1-v1-member-size.lz", Err(Error::Data)),
    ] {
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = decoder(DecoderOptions::new().with_ignore_check(true));
            let decoded = decode(&mut decoder, &read_file(name), buffer_sizes);
            assert_eq!(decoded, (HELLO.to_vec(), expected.clone()), "{name}");
        }
    }
}

#[test]
fn every_member_is_verified() {
    let good = [read_file("good-1-v1.lz"), read_file("good-1-v0.lz")].concat();
    for (name, expected) in [
        ("bad-1-v1-crc32.lz", Error::Crc),
        ("bad-1-v0-uncomp-size.lz", Error::Data),
        ("bad-1-v1-uncomp-size.lz", Error::Data),
        ("bad-1-v1-member-size.lz", Error::Data),
    ] {
        let input = [good.as_slice(), &read_file(name)].concat();
        for buffer_sizes in BUFFER_SIZES {
            let mut decoder = LzipDecoder::new().unwrap();
            let decoded = decode(&mut decoder, &input, buffer_sizes);
            assert_eq!(decoded, (HELLO.repeat(3), Err(expected.clone())), "{name}");
        }
    }
}

#[test]
fn every_dictionary_size_is_read_or_refused_as_in_xz_utils() {
    let member = read_file("good-1-v1.lz");
    let mut count = 0;
    for byte in 0..=u8::MAX {
        let input = [&member[..5], &[byte], &member[6..]].concat();
        let mut decoder = decoder(DecoderOptions::new().with_memory_limit(1));
        let (output, result) = decode(&mut decoder, &input, (100, 100));
        assert_eq!(output, b"");

        // 2^12 to 2^29 bytes, less 0 to 7 sixteenths.
        let (power, sixteenths) = (byte % 32, u64::from(byte / 32));
        let is_valid = (13..=29).contains(&power) || byte == 12;
        if !is_valid {
            assert_eq!(result, Err(Error::Data), "{byte:#x}");
            continue;
        }
        count += 1;
        let dict_size = (1_u64 << power) / 16 * (16 - sixteenths);
        let required = raise_limit(&mut decoder, result.unwrap_err());
        // The SDK rounds the size up to 4 KiB, or to 1 MiB from 4 MiB on.
        let unit = if dict_size < 1 << 22 {
            1 << 12
        } else {
            1 << 20
        };
        let extra = required - dict_size.next_multiple_of(unit);
        assert!((1..1 << 15).contains(&extra), "{byte:#x}: {extra}");

        // The memory of a large dictionary is not touched, but some systems count it anyway.
        if dict_size <= 1 << 26 {
            let decoded = decode(&mut decoder, &input[6..], (100, 100));
            assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{byte:#x}");
        }
    }
    assert_eq!(count, 17 * 8 + 1);
}

#[test]
fn decoding_goes_on_after_the_memory_limit_was_raised_in_a_later_member() {
    let data = text(90_000, 60_000);
    let input = [
        lzip_member(&data, 1, 16),
        lzip_member(&data, 0, 16),
        lzip_member(&data, 1, 12),
        lzip_member(&data, 1, 20),
    ]
    .concat();

    for buffer_sizes in BUFFER_SIZES {
        let mut decoder = decoder(DecoderOptions::new().with_memory_limit(1));
        let mut output = Vec::new();
        let mut needed = Vec::new();
        loop {
            let offset = usize::try_from(decoder.total_in()).unwrap();
            let (part, result) = decode(&mut decoder, &input[offset..], buffer_sizes);
            output.extend_from_slice(&part);
            match result {
                Ok(()) => break,
                Err(error) => needed.push((output.len(), raise_limit(&mut decoder, error))),
            }
        }
        assert!(output == data.repeat(4));
        let positions: Vec<_> = needed.iter().map(|item| item.0).collect();
        assert_eq!(positions, [0, 3 * data.len()]);
        assert!(needed[0].1 > 1 << 16 && needed[1].1 > 1 << 20);

        // The limit and the memory stay after a reset.
        decoder.reset();
        assert_eq!(decoder.memory_limit(), needed[1].1);
        assert_eq!(decoder.memory_usage(), needed[1].1);
        assert!(decode(&mut decoder, &input, buffer_sizes) == (output, Ok(())));
    }
}

#[test]
fn a_file_cut_at_any_byte_is_truncated_and_can_go_on() {
    for name in ["good-1-v0.lz", "good-1-v1.lz", "good-2-v0-v1.lz"] {
        let input = read_file(name);
        let second_member = input.windows(4).rposition(|bytes| bytes == b"LZIP");
        let second_member = second_member.filter(|start| *start != 0);
        for len in 0..input.len() {
            for buffer_sizes in BUFFER_SIZES {
                let mut decoder = LzipDecoder::new().unwrap();
                let (mut output, result) = decode(&mut decoder, &input[..len], buffer_sizes);
                assert_eq!(decoder.total_in(), len as u64);
                // The start of the magic bytes after a member can be other data.
                if second_member.is_some_and(|start| (start..start + 4).contains(&len)) {
                    assert_eq!(result, Ok(()), "{name}: {len} bytes");
                    continue;
                }
                assert_eq!(result, Err(Error::InputEof), "{name}: {len} bytes");
                assert!(HELLO.starts_with(&output), "{name}: {len} bytes");

                let (rest, result) = decode(&mut decoder, &input[len..], buffer_sizes);
                output.extend_from_slice(&rest);
                assert_eq!((&output[..], result), (HELLO, Ok(())), "{name}: {len}");
            }
        }
    }
}

#[test]
fn a_reset_at_any_place_starts_a_new_file() {
    let first = read_file("good-2-v1-v0.lz");
    let second = read_file("good-1-v1.lz");
    let mut decoder = decoder(DecoderOptions::new().with_tell_any_check(true));
    for len in 0..=first.len() {
        let mut offset = 0;
        while offset < len {
            let result = decoder.process(&first[offset..len], &mut [0; 40], LzmaAction::Run);
            offset += result.unwrap().0;
        }
        decoder.reset();
        assert_eq!((decoder.total_in(), decoder.total_out()), (0, 0));
        assert_eq!((decoder.check_id(), decoder.check_notice()), (None, None));
        let result = decoder.process(&second, &mut [0; 40], LzmaAction::Run);
        assert_eq!(result, Ok((5, 0)), "the options are lost");
        let decoded = decode(&mut decoder, &second[5..], (100, 100));
        assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "{len} bytes");
        decoder.reset();
    }
}

#[test]
fn flushing_actions_are_refused() {
    let mut decoder = LzipDecoder::new().unwrap();
    for action in [
        LzmaAction::SyncFlush,
        LzmaAction::FullFlush,
        LzmaAction::FullBarrier,
    ] {
        let result = decoder.process(b"LZIP", &mut [0; 9], action);
        assert_eq!(result, Err(Error::Param));
    }
    let decoded = decode(&mut decoder, &read_file("good-1-v1.lz"), (100, 100));
    assert_eq!(decoded, (HELLO.to_vec(), Ok(())));
}
