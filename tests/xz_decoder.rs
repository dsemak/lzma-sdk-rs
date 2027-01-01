//! Options of the `.xz` decoder and the parts of a file around the blocks.

mod common;

use std::num::NonZeroU32;

use lzma_sdk::xz::Check;
use lzma_sdk::{
    BranchFilter, CheckNotice, Decoder, DecoderOptions, Error, Filter, IndexDecoder, Lzma2Options,
    LzmaAction, LzmaOptions, ThreadedDecoder, ThreadedDecoderOptions, XzOptions,
};

use common::{decode, raise_limit, read_file, BUFFER_SIZES, HELLO};

/// `HELLO` with every check.
const HELLO_FILES: [(&str, u8); 5] = [
    ("good-1-check-none.xz", 0),
    ("good-1-check-crc32.xz", 1),
    ("unsupported-check.xz", 2),
    ("good-1-check-crc64.xz", 4),
    ("good-1-check-sha256.xz", 10),
];

const XZ_UTILS_DATA: &[u8] = b"hello hello hello hello\n";

/// `XZ_UTILS_DATA` compressed with `xz --check=crc32` from XZ Utils 5.8.5.
const XZ_UTILS_FILE: &[u8] = &[
    0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x01, 0x69, 0x22, 0xde, 0x36, 0x04, 0xc0, 0x14, 0x18,
    0x21, 0x01, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0xf3, 0x46, 0x45,
    0xe0, 0x00, 0x17, 0x00, 0x0c, 0x5d, 0x00, 0x34, 0x19, 0x49, 0xee, 0x8d, 0xe9, 0x56, 0x0a, 0xc1,
    0x21, 0xb0, 0x00, 0x00, 0x00, 0x88, 0x59, 0x0b, 0x00, 0x01, 0x2c, 0x18, 0xd3, 0x46, 0xdb, 0x0a,
    0x90, 0x42, 0x99, 0x0d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x59, 0x5a,
];

fn text(len: usize) -> Vec<u8> {
    let line = b"the decoder reads blocks and streams; ";
    line.iter().copied().cycle().take(len).collect()
}

fn compress(data: &[u8], dict_size: u32, filters: &[Filter]) -> Vec<u8> {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    let options = XzOptions::default()
        .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma))
        .with_filters(filters);
    lzma_sdk::xz::compress(data, &options).unwrap().compressed
}

#[test]
fn streams_with_different_checks_and_padding_decode() {
    for (first, _) in HELLO_FILES {
        for (second, second_id) in HELLO_FILES {
            for padding in [0, 3, 4, 5, 8] {
                let input = [read_file(first), vec![0; padding], read_file(second)].concat();
                for sizes in BUFFER_SIZES {
                    let context = format!("{first}, {padding} bytes, {second} by {sizes:?}");
                    let mut decoder = Decoder::new().unwrap();
                    let (output, result) = decode(&mut decoder, &input, sizes);
                    if padding % 4 == 0 {
                        assert_eq!(result, Ok(()), "{context}");
                        assert_eq!(output, [HELLO, HELLO].concat(), "{context}");
                        assert_eq!(decoder.check_id(), Some(second_id), "{context}");
                    } else {
                        assert_eq!(result, Err(Error::Data), "{context}");
                        assert_eq!(output, HELLO, "{context}");
                    }
                }
            }
        }
    }
}

#[test]
fn several_streams_are_finished_only_at_the_end_of_the_input() {
    let stream = read_file("good-1-check-crc32.xz");
    let mut decoder = Decoder::new().unwrap();
    let mut output = [0; 64];

    for part in [&stream[..], &[0; 4], &[0; 3], &[0; 1], &stream] {
        let result = decoder.process(part, &mut output, LzmaAction::Run);
        assert_eq!(result.unwrap().0, part.len());
        assert!(!decoder.is_finished());
        assert_eq!(
            decoder.process(&[], &mut output, LzmaAction::Run),
            Ok((0, 0))
        );
        assert!(!decoder.is_finished());
    }
    assert_eq!(
        decoder.process(&[], &mut [], LzmaAction::Finish),
        Ok((0, 0))
    );
    assert!(decoder.is_finished());

    // Nothing starts again after the end.
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        let result = decoder.process(&stream, &mut output, action);
        assert_eq!(result, Ok((0, 0)));
        assert!(decoder.is_finished());
    }
}

#[test]
fn a_file_must_start_with_a_stream() {
    for input in [
        &[0; 16][..],
        &[0; 12],
        b"not an .xz file",
        &[[0; 4].as_slice(), &read_file("good-0-empty.xz")].concat(),
    ] {
        for sizes in BUFFER_SIZES {
            let mut decoder = Decoder::new().unwrap();
            let (_, result) = decode(&mut decoder, input, sizes);
            assert_eq!(result, Err(Error::NoArchive));
            assert_eq!(decoder.check_id(), None);
        }
    }
    let mut decoder = Decoder::new().unwrap();
    assert_eq!(decode(&mut decoder, &[], (1, 1)).1, Err(Error::InputEof));
}

#[test]
fn other_data_after_a_stream_is_damaged_data() {
    let input = [&read_file("good-1-check-crc32.xz")[..], b"something else"].concat();
    for sizes in BUFFER_SIZES {
        let mut decoder = Decoder::new().unwrap();
        let (output, result) = decode(&mut decoder, &input, sizes);
        assert_eq!(result, Err(Error::Data));
        assert_eq!(output, HELLO);
    }
}

#[test]
fn one_stream_ends_right_after_its_footer() {
    let options = DecoderOptions::new().with_concatenated(false);
    for (name, expected) in [
        ("good-1-check-crc32.xz", HELLO),
        ("good-2-lzma2.xz", HELLO),
        ("good-0-empty.xz", b""),
    ] {
        let stream = read_file(name);
        for tail in [&[0; 3][..], b"other data", &stream] {
            let input = [stream.as_slice(), tail].concat();
            for sizes in BUFFER_SIZES {
                let mut decoder = Decoder::with_options(options.clone()).unwrap();
                let (output, result) = decode(&mut decoder, &input, sizes);
                assert_eq!(result, Ok(()), "{name}");
                assert_eq!(output, expected, "{name}");
                assert_eq!(decoder.total_in(), stream.len() as u64, "{name}");
            }
        }

        // The end needs neither `Finish` nor room for more output.
        let mut decoder = Decoder::with_options(options.clone()).unwrap();
        let mut output = vec![0; expected.len()];
        let result = decoder.process(&stream, &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((stream.len(), expected.len())), "{name}");
        assert!(decoder.is_finished(), "{name}");
    }
}

/// Decodes a file with one stream for each check and returns the notices with their input positions.
fn notices(
    options: DecoderOptions,
    input_len: usize,
    output_len: usize,
) -> Vec<(u64, CheckNotice)> {
    let input = HELLO_FILES.map(|(name, _)| read_file(name)).concat();
    let mut decoder = Decoder::with_options(options).unwrap();
    let mut notices = Vec::new();
    let mut buffer = vec![0; output_len];
    let mut offset = 0;
    let mut output = Vec::new();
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
            notices.push((decoder.total_in(), notice));
        }
    }
    assert_eq!(output, HELLO.repeat(HELLO_FILES.len()));
    assert_eq!(decoder.check_notice(), None);
    notices
}

#[test]
fn the_decoder_stops_after_every_stream_header_that_the_caller_asked_for() {
    let mut position = 0;
    let headers = HELLO_FILES.map(|(name, id)| {
        let header_end = position + 12;
        position += read_file(name).len() as u64;
        (header_end, id)
    });
    let none = (headers[0].0, CheckNotice::NoCheck);
    let unsupported = (headers[2].0, CheckNotice::UnsupportedCheck(2));
    let any = headers.map(|(position, id)| (position, CheckNotice::Check(id)));
    let options = DecoderOptions::new;

    for (input_len, output_len) in BUFFER_SIZES {
        let notices = |options| notices(options, input_len, output_len);
        assert_eq!(notices(options()), []);
        assert_eq!(notices(options().with_tell_no_check(true)), [none]);
        let result = notices(options().with_tell_unsupported_check(true));
        assert_eq!(result, [unsupported]);
        assert_eq!(notices(options().with_tell_any_check(true)), any);
        let all = options()
            .with_tell_no_check(true)
            .with_tell_unsupported_check(true)
            .with_tell_any_check(true);
        assert_eq!(notices(all), [none, any[1], unsupported, any[3], any[4]]);
    }
}

#[test]
fn a_reset_clears_the_notice() {
    let options = DecoderOptions::new().with_tell_any_check(true);
    let mut decoder = Decoder::with_options(options).unwrap();
    let input = read_file("good-1-check-crc32.xz");
    let result = decoder.process(&input, &mut [0; 64], LzmaAction::Run);
    assert_eq!(result, Ok((12, 0)));
    assert_eq!(decoder.check_notice(), Some(CheckNotice::Check(1)));

    decoder.reset();
    assert_eq!(decoder.check_notice(), None);
}

#[test]
fn check_ids_are_known_after_the_header() {
    for (name, id) in HELLO_FILES {
        let input = read_file(name);
        let mut decoder = Decoder::new().unwrap();
        decoder
            .process(&input[..11], &mut [], LzmaAction::Run)
            .unwrap();
        assert_eq!(decoder.check_id(), None);
        decoder
            .process(&input[11..12], &mut [], LzmaAction::Run)
            .unwrap();
        assert_eq!(decoder.check_id(), Some(id));
        assert_eq!(Check::from_id(id).map(Check::id), (id != 2).then_some(id));
        decoder.reset();
        assert_eq!(decoder.check_id(), None);
    }
}

/// Returns `good-1-check-none.xz` with this check ID and a check field of `size` bytes.
fn hello_with_check(id: u8, size: u8) -> Vec<u8> {
    let with_crc = |bytes: &[u8]| [bytes, &lzma_sdk::crc32(bytes).to_le_bytes()].concat();
    let file = read_file("good-1-check-none.xz");
    // The index has one record with two sizes of one byte each.
    let (blocks, end) = file.split_at(file.len() - 20);
    let index = with_crc(&[0, 1, end[2] + size, end[3]]);
    let footer = [1, 0, 0, 0, 0, id];
    [
        &blocks[..6],
        &with_crc(&[0, id]),
        &blocks[12..],
        &vec![0xa5; usize::from(size)],
        &index,
        &lzma_sdk::crc32(&footer).to_le_bytes(),
        &footer,
        b"YZ",
    ]
    .concat()
}

#[test]
fn reserved_checks_are_skipped() {
    let sizes = [
        (4, &[2, 3][..]),
        (8, &[5, 6]),
        (16, &[7, 8, 9]),
        (32, &[11, 12]),
        (64, &[13, 14, 15]),
    ];
    for (size, ids) in sizes {
        for &id in ids {
            let input = hello_with_check(id, size);
            for sizes in BUFFER_SIZES {
                let mut decoder = Decoder::new().unwrap();
                let decoded = decode(&mut decoder, &input, sizes);
                assert_eq!(decoded, (HELLO.to_vec(), Ok(())), "check {id}");
                assert_eq!(decoder.check_id(), Some(id));
            }
        }
    }
}

#[test]
fn a_wrong_check_can_be_ignored() {
    for name in [
        "bad-1-check-crc32.xz",
        "bad-1-check-crc64.xz",
        "bad-1-check-sha256.xz",
    ] {
        for sizes in BUFFER_SIZES {
            for ignore in [false, true] {
                let options = DecoderOptions::new().with_ignore_check(ignore);
                let mut decoder = Decoder::with_options(options).unwrap();
                let input = read_file(name);
                let (output, result) = decode(&mut decoder, &input, sizes);
                let expected = if ignore { Ok(()) } else { Err(Error::Crc) };
                assert_eq!(result, expected, "{name}");
                assert_eq!(output, HELLO, "{name}");
            }
        }
    }

    // The option is only for the checks of the blocks.
    let options = DecoderOptions::new().with_ignore_check(true);
    let mut decoder = Decoder::with_options(options).unwrap();
    let input = read_file("bad-0-index-1.xz");
    assert_eq!(decode(&mut decoder, &input, (100, 100)).1, Err(Error::Data));
}

#[test]
fn decoding_goes_on_after_the_memory_limit_was_raised() {
    let data = text(100_000);
    let x86 = [BranchFilter::X86.into(), Filter::Delta { distance: 2 }];
    let streams = [
        compress(&data, 1 << 16, &[]),
        compress(&data, 1 << 16, &x86),
        compress(&data, 1 << 12, &[]),
        compress(&data, 1 << 20, &[]),
    ];
    let input = streams.concat();

    for sizes in BUFFER_SIZES {
        let options = DecoderOptions::new().with_memory_limit(1);
        let mut decoder = Decoder::with_options(options).unwrap();
        let mut output = Vec::new();
        let mut needed = Vec::new();
        loop {
            let offset = usize::try_from(decoder.total_in()).unwrap();
            let (part, result) = decode(&mut decoder, &input[offset..], sizes);
            output.extend_from_slice(&part);
            match result {
                Ok(()) => break,
                Err(error) => {
                    needed.push((output.len(), raise_limit(&mut decoder, error)));
                }
            }
        }
        assert!(output == data.repeat(4));
        let positions: Vec<_> = needed.iter().map(|item| item.0).collect();
        assert_eq!(positions, [0, data.len(), 3 * data.len()]);
        assert!(needed.iter().all(|item| item.1 > 1 << 16));
        assert!(needed[2].1 > 1 << 20);
        assert_eq!(decoder.total_in(), input.len() as u64);

        // The limit and the memory stay after a reset.
        decoder.reset();
        assert_eq!(decoder.memory_limit(), needed[2].1);
        assert_eq!(decoder.memory_usage(), needed[2].1);
        assert!(decode(&mut decoder, &input, sizes) == (output, Ok(())));
    }
}

#[test]
fn a_stream_without_blocks_needs_no_memory_limit() {
    let options = DecoderOptions::new().with_memory_limit(0);
    let mut decoder = Decoder::with_options(options).unwrap();
    let input = read_file("good-0-empty.xz");
    assert_eq!(decode(&mut decoder, &input, (5, 5)), (Vec::new(), Ok(())));
}

#[test]
fn a_reset_drops_the_block_that_needs_too_much_memory() {
    let options = DecoderOptions::new().with_memory_limit(1 << 20);
    let mut decoder = Decoder::with_options(options).unwrap();
    let small = compress(HELLO, 1 << 16, &[]);
    assert_eq!(decode(&mut decoder, &small, (100, 100)).1, Ok(()));
    let usage = decoder.memory_usage();

    decoder.reset();
    let large = compress(HELLO, 1 << 22, &[]);
    let result = decode(&mut decoder, &large, (100, 100)).1;
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));
    assert!(decoder.memory_usage() > 1 << 22);

    decoder.reset();
    assert_eq!(decoder.memory_usage(), usage);
    assert_eq!(
        decode(&mut decoder, &small, (100, 100)),
        (HELLO.to_vec(), Ok(()))
    );
}

#[test]
fn unsupported_options_come_before_the_memory_limit() {
    for name in [
        "unsupported-block_header.xz",
        "unsupported-filter_flags-1.xz",
        "unsupported-filter_flags-2.xz",
        "unsupported-filter_flags-3.xz",
        "bad-1-powerpc-1.xz",
    ] {
        let options = DecoderOptions::new().with_memory_limit(1);
        let mut decoder = Decoder::with_options(options).unwrap();
        let result = decode(&mut decoder, &read_file(name), (100, 100)).1;
        assert_eq!(result, Err(Error::Unsupported), "{name}");
    }
}

#[test]
fn a_reset_at_any_place_starts_a_new_stream() {
    let options = DecoderOptions::new().with_tell_any_check(true);
    for filters in [
        &[][..],
        &[Filter::Delta { distance: 3 }, BranchFilter::X86.into()],
    ] {
        let first = compress(&text(500), 1 << 12, filters);
        let second = compress(&text(300), 1 << 12, &[]);
        let mut decoder = Decoder::with_options(options.clone()).unwrap();
        for len in 0..=first.len() {
            let mut offset = 0;
            while offset < len {
                let result = decoder.process(&first[offset..len], &mut [0; 40], LzmaAction::Run);
                offset += result.unwrap().0;
            }
            decoder.reset();
            assert_eq!((decoder.total_in(), decoder.total_out()), (0, 0));
            let result = decoder.process(&second, &mut [0; 40], LzmaAction::Run);
            assert_eq!(result, Ok((12, 0)), "the options are lost");
            let decoded = decode(&mut decoder, &second[12..], (100, 100));
            assert!(decoded == (text(300), Ok(())), "{filters:?}, {len} bytes");
            decoder.reset();
        }
    }
}

#[test]
fn a_file_cut_at_any_byte_is_truncated_and_can_go_on() {
    let x86 = [BranchFilter::X86.into()];
    let streams = [
        compress(&text(300), 1 << 12, &[]),
        compress(&text(300), 1 << 12, &x86),
        read_file("good-2-lzma2.xz"),
        read_file("good-1-block_header-1.xz"),
    ];
    for input in streams {
        let expected = decode(&mut Decoder::new().unwrap(), &input, (100, 1 << 12)).0;
        for len in 0..input.len() {
            for sizes in BUFFER_SIZES {
                let mut decoder = Decoder::new().unwrap();
                let (mut output, result) = decode(&mut decoder, &input[..len], sizes);
                assert_eq!(result, Err(Error::InputEof), "{len} bytes");
                assert!(expected.starts_with(&output), "{len} bytes");
                assert_eq!(decoder.total_in(), len as u64);

                let (rest, result) = decode(&mut decoder, &input[len..], sizes);
                output.extend_from_slice(&rest);
                assert_eq!(result, Ok(()), "{len} bytes");
                assert!(output == expected, "{len} bytes");
            }
        }
    }
}

#[test]
fn empty_buffers_do_not_change_the_result() {
    let input = [
        read_file("good-1-3delta-lzma2.xz"),
        read_file("good-2-lzma2.xz"),
    ]
    .concat();
    let expected = decode(&mut Decoder::new().unwrap(), &input, (100, 100)).0;
    let mut decoder = Decoder::new().unwrap();
    let mut output = Vec::new();
    let mut offset = 0;
    while !decoder.is_finished() {
        let old_totals = (decoder.total_in(), decoder.total_out());
        assert_eq!(decoder.process(&[], &mut [], LzmaAction::Run), Ok((0, 0)));
        // Without room for output the decoder still takes the fields between the blocks.
        let byte = &input[offset..input.len().min(offset + 1)];
        offset += decoder.process(byte, &mut [], LzmaAction::Run).unwrap().0;
        let action = if offset == input.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let mut buffer = [0];
        let (consumed, written) = decoder.process(&[], &mut buffer, action).unwrap();
        assert_eq!(consumed, 0);
        output.extend_from_slice(&buffer[..written]);
        let totals = (decoder.total_in(), decoder.total_out());
        assert!(totals != old_totals || decoder.is_finished(), "no progress");
    }
    assert!(output == expected);
}

/// Calls `process` with pieces of `input` until it fails with [`Error::Data`]. Returns the input count.
fn consumed_before_error(
    input: &[u8],
    piece_len: usize,
    mut process: impl FnMut(&[u8]) -> Result<usize, Error>,
) -> usize {
    let mut offset = 0;
    loop {
        let end = input.len().min(offset + piece_len);
        match process(&input[offset..end]) {
            Ok(consumed) => offset += consumed,
            Err(error) => {
                assert_eq!(error, Error::Data);
                return offset;
            }
        }
    }
}

#[test]
fn the_input_count_at_wrong_padding_does_not_depend_on_the_pieces() {
    const DATA_LEN: u8 = 201;
    let with_crc = |bytes: &[u8]| [bytes, &lzma_sdk::crc32(bytes).to_le_bytes()].concat();
    // One block with a stored chunk, and without a check. Its data needs 3 bytes of padding.
    let mut file = [&b"\xfd7zXZ\0"[..], &with_crc(&[0, 0])].concat();
    file.extend(with_crc(&[2, 0, 0x21, 1, 0, 0, 0, 0]));
    file.extend([1, 0, DATA_LEN - 1]);
    file.extend([b'x'; DATA_LEN as usize]);
    file.push(0);
    let block_padding = file.len();
    file.extend([0; 3]);
    // The record has the sizes 217 and 201 with two bytes each, so 2 bytes of padding follow.
    let index = file.len();
    file.extend(with_crc(&[0, 1, 0xd9, 1, 0xc9, 1, 0, 0]));
    let index_padding = index + 6;
    let footer = [2, 0, 0, 0, 0, 0];
    file.extend(lzma_sdk::crc32(&footer).to_le_bytes());
    file.extend([&footer[..], b"YZ"].concat());
    let decoded = decode(&mut Decoder::new().unwrap(), &file, (1000, 1000));
    assert_eq!(decoded, (vec![b'x'; DATA_LEN.into()], Ok(())));

    let positions = (block_padding..index).chain(index_padding..index_padding + 2);
    for position in positions {
        let mut bad = file.clone();
        bad[position] = 1;
        for piece_len in [1, 2, 3, 5, bad.len()] {
            let context = format!("byte {position}, pieces of {piece_len}");
            let mut output = [0; 1000];
            let mut decoder = Decoder::new().unwrap();
            let consumed = consumed_before_error(&bad, piece_len, |input| {
                let result = decoder.process(input, &mut output, LzmaAction::Run);
                result.map(|(consumed, _)| consumed)
            });
            assert_eq!(consumed, position + 1, "{context}");
            assert_eq!(decoder.total_in(), consumed as u64, "{context}");

            // The block has no sizes in its header, so no thread decodes it.
            let threads = NonZeroU32::new(2).unwrap();
            let options = ThreadedDecoderOptions::new(DecoderOptions::new(), threads);
            let mut decoder = ThreadedDecoder::new(options).unwrap();
            let consumed = consumed_before_error(&bad, piece_len, |input| {
                let result = decoder.process(input, &mut output, LzmaAction::Run);
                result.map(|(consumed, _)| consumed)
            });
            assert_eq!(consumed, position + 1, "{context}, threaded");

            if position >= index {
                let mut decoder = IndexDecoder::new(u64::MAX);
                let consumed = consumed_before_error(&bad[index..], piece_len, |input| {
                    decoder.process(input, LzmaAction::Run)
                });
                assert_eq!(consumed, position + 1 - index, "{context}, only the index");
                assert_eq!(decoder.total_in(), consumed as u64, "{context}");
            }
        }
    }
}

fn sample_payload() -> Vec<u8> {
    b"xz incremental decode".repeat(96)
}

fn compress_by_default(data: &[u8]) -> Vec<u8> {
    let compressed = lzma_sdk::xz::compress(data, &XzOptions::default());
    compressed.unwrap().compressed
}

/// Decodes with an output buffer of the given size. Only the calls after all input is used have
/// [`LzmaAction::Finish`].
fn decode_all(decoder: &mut Decoder, compressed: &[u8], output_len: usize) -> Vec<u8> {
    let mut restored = Vec::new();
    let mut offset = 0;
    let mut output = vec![0_u8; output_len];

    while !decoder.is_finished() {
        let action = if offset == compressed.len() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        let (consumed, written) = decoder
            .process(&compressed[offset..], &mut output, action)
            .unwrap();
        assert!(
            decoder.is_finished() || consumed != 0 || written != 0,
            "decoder made no progress"
        );
        offset += consumed;
        restored.extend_from_slice(&output[..written]);
    }
    restored
}

#[test]
fn process_round_trips_incrementally_and_tracks_totals() {
    let input = sample_payload();
    let compressed = compress_by_default(&input);
    let mut decoder = Decoder::new().unwrap();

    let restored = decode_all(&mut decoder, &compressed, 53);

    assert_eq!(restored, input);
    assert!(decoder.is_finished());
    assert_eq!(decoder.total_in(), compressed.len() as u64);
    assert_eq!(decoder.total_out(), input.len() as u64);
}

#[test]
fn finish_decodes_a_whole_stream_in_one_call() {
    let input = sample_payload();
    let compressed = compress_by_default(&input);
    let mut decoder = Decoder::new().unwrap();
    let mut output = vec![0_u8; input.len()];

    let (consumed, written) = decoder
        .process(&compressed, &mut output, LzmaAction::Finish)
        .unwrap();

    assert_eq!(consumed, compressed.len());
    assert_eq!(written, input.len());
    assert_eq!(output, input);
    assert!(decoder.is_finished());
}

#[test]
fn decodes_a_stream_written_by_xz_utils() {
    let mut decoder = Decoder::new().unwrap();

    let restored = decode_all(&mut decoder, XZ_UTILS_FILE, 7);

    assert_eq!(restored, XZ_UTILS_DATA);
    assert_eq!(decoder.total_in(), XZ_UTILS_FILE.len() as u64);
}

#[test]
fn finish_does_not_report_a_truncated_stream_as_finished() {
    for len in 0..XZ_UTILS_FILE.len() {
        let mut decoder = Decoder::new().unwrap();
        let mut output = [0_u8; XZ_UTILS_DATA.len()];

        // The first call may use the input that there is.
        let result = decoder
            .process(&XZ_UTILS_FILE[..len], &mut output, LzmaAction::Finish)
            .and_then(|_| decoder.process(&[], &mut output, LzmaAction::Finish));

        assert_eq!(result, Err(Error::InputEof), "first {len} bytes");
        assert!(!decoder.is_finished(), "first {len} bytes");
    }
}

#[test]
fn reset_clears_state_for_a_new_stream() {
    let input = sample_payload();
    let compressed = compress_by_default(&input);
    let mut decoder = Decoder::new().unwrap();

    let restored = decode_all(&mut decoder, &compressed, 47);
    assert_eq!(restored, input);

    decoder.reset();
    assert!(!decoder.is_finished());
    assert_eq!(decoder.total_in(), 0);
    assert_eq!(decoder.total_out(), 0);

    let restored = decode_all(&mut decoder, &compressed, 31);
    assert_eq!(restored, input);
}

#[test]
fn reset_drops_a_partly_decoded_stream() {
    let mut decoder = Decoder::new().unwrap();
    let mut output = [0_u8; XZ_UTILS_DATA.len()];
    decoder
        .process(&XZ_UTILS_FILE[..40], &mut output, LzmaAction::Run)
        .unwrap();

    decoder.reset();

    assert_eq!(decode_all(&mut decoder, XZ_UTILS_FILE, 7), XZ_UTILS_DATA);
}

#[test]
fn decodes_highly_compressible_payload() {
    let input = vec![0_u8; 10_000];
    let compressed = compress_by_default(&input);
    let mut decoder = Decoder::new().unwrap();

    let restored = decode_all(&mut decoder, &compressed, 257);

    assert_eq!(restored, input);
    assert!(decoder.is_finished());
}
