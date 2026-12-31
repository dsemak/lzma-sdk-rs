//! Compares `ThreadedDecoder` with `Decoder`.

mod common;

use std::num::NonZeroU32;

use lzma_sdk::{
    BranchFilter, CheckNotice, Decoder, DecoderOptions, Error, Filter, Lzma2Options, LzmaAction,
    LzmaOptions, ThreadedDecoder, ThreadedDecoderOptions, XzOptions,
};

use common::{decode, file_names, raise_limit, read_file, text, BUFFER_SIZES, HELLO};

/// Most output of truncated data that a decoder may leave out.
const MAX_MISSING: usize = 273;

fn options(threads: u32) -> ThreadedDecoderOptions {
    with_options(DecoderOptions::new(), threads)
}

fn with_options(options: DecoderOptions, threads: u32) -> ThreadedDecoderOptions {
    ThreadedDecoderOptions::new(options, NonZeroU32::new(threads).unwrap())
}

fn new_decoder(threads: u32) -> ThreadedDecoder {
    ThreadedDecoder::new(options(threads)).unwrap()
}

fn compress(data: &[u8], block_size: u64, filters: &[Filter], has_sizes: bool) -> Vec<u8> {
    let lzma = LzmaOptions::default().with_dict_size(1 << 16).unwrap();
    let options = XzOptions::default()
        .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma))
        .with_filters(filters)
        .with_block_size(block_size)
        .with_force_write_sizes_in_header(has_sizes);
    lzma_sdk::xz::compress(data, &options).unwrap().compressed
}

/// Returns a file with streams of blocks with and without sizes, padding and another check, and its
/// data.
fn mixed_file(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let block_size = data.len() as u64 / 5;
    let x86 = [Filter::Delta { distance: 3 }, BranchFilter::X86.into()];
    let input = [
        compress(data, block_size, &[], true),
        compress(data, block_size, &x86, false),
        vec![0; 8],
        compress(data, block_size, &x86, true),
        read_file("unsupported-check.xz"),
        read_file("good-0-empty.xz"),
        compress(data, block_size / 7, &[], true),
    ];
    (input.concat(), [&data.repeat(3), HELLO, data].concat())
}

/// Compares the output and the error for one file.
fn assert_same(input: &[u8], threads: u32, sizes: (usize, usize), context: &str) {
    let expected = decode(&mut Decoder::new().unwrap(), input, sizes);
    let decoded = decode(&mut new_decoder(threads), input, sizes);
    let context = format!("{context}, {threads} threads, buffers of {sizes:?}");
    assert_eq!(decoded.1, expected.1, "{context}");
    // How much comes before the error depends on the buffers here.
    let is_exact = match expected.1 {
        Ok(()) => true,
        Err(Error::InputEof) => false,
        Err(_) => cfg!(not(feature = "sdk-9-20")),
    };
    if is_exact {
        assert!(decoded.0 == expected.0, "{context}");
    } else {
        let len = decoded.0.len().min(expected.0.len());
        assert!(decoded.0[..len] == expected.0[..len], "{context}");
        if expected.1 == Err(Error::InputEof) {
            let missing = decoded.0.len().abs_diff(expected.0.len());
            assert!(missing <= MAX_MISSING, "{context}: {missing} bytes");
        }
    }
}

#[test]
fn all_test_files_give_the_same_result() {
    let first = compress(&text(5000, 100), 1000, &[], true);
    for name in file_names("xz") {
        let input = read_file(&name);
        for threads in [1, 4] {
            for sizes in BUFFER_SIZES {
                // One file is much larger than the others and takes long byte by byte.
                if input.len() > 10_000 && sizes.1 == 1 {
                    continue;
                }
                assert_same(&input, threads, sizes, &name);
            }
        }
        // The file after another one, whose blocks are still in work.
        assert_same(&[&first[..], &input].concat(), 4, BUFFER_SIZES[0], &name);
    }
}

#[test]
fn files_with_all_kinds_of_blocks_decode() {
    let (input, data) = mixed_file(&text(200_000, 5000));
    for threads in [1, 2, 8] {
        for sizes in [(usize::MAX / 2, 1 << 20), (4099, 777), (100, 1 << 16)] {
            let mut decoder = new_decoder(threads);
            for _ in 0..2 {
                let (output, result) = decode(&mut decoder, &input, sizes);
                assert_eq!(result, Ok(()));
                assert!(output == data);
                let totals = (decoder.total_in(), decoder.total_out());
                assert_eq!(decoder.progress(), totals);
                decoder.reset();
            }
        }
    }
    let (input, data) = mixed_file(&text(2000, 500));
    for sizes in BUFFER_SIZES {
        let decoded = decode(&mut new_decoder(3), &input, sizes);
        assert!(decoded == (data.clone(), Ok(())));
    }
}

#[test]
fn a_changed_byte_gives_the_same_result() {
    let first = compress(&text(1500, 100), 500, &[], true);
    let delta = [Filter::Delta { distance: 1 }];
    let input = [first, compress(&text(600, 100), 300, &delta, true)].concat();
    let mut decoder = new_decoder(3);
    for position in 0..input.len() {
        for mask in [0x01, 0x80] {
            let mut damaged = input.clone();
            damaged[position] ^= mask;
            for sizes in [(usize::MAX / 2, 1 << 12), (50, 30)] {
                let expected = decode(&mut Decoder::new().unwrap(), &damaged, sizes);
                decoder.reset();
                let decoded = decode(&mut decoder, &damaged, sizes);
                let context = format!("byte {position} by {mask}, {sizes:?}");
                assert_eq!(decoded.1, expected.1, "{context}");
                if cfg!(not(feature = "sdk-9-20")) && decoded.1 != Err(Error::InputEof) {
                    assert!(decoded.0 == expected.0, "{context}");
                }
            }
        }
    }
}

#[test]
fn a_file_cut_at_any_byte_is_truncated_and_can_go_on() {
    let data = text(1500, 100);
    let input = compress(&data, 500, &[], true);
    for len in 0..input.len() {
        for sizes in [(usize::MAX / 2, 1 << 12), (1, 7)] {
            let mut decoder = new_decoder(3);
            let (mut output, result) = decode(&mut decoder, &input[..len], sizes);
            assert_eq!(result, Err(Error::InputEof), "{len} bytes");
            assert_eq!(decoder.total_in(), len as u64);
            let expected = decode(&mut Decoder::new().unwrap(), &input[..len], sizes).0;
            assert!(output.len() + MAX_MISSING >= expected.len(), "{len} bytes");

            let (rest, result) = decode(&mut decoder, &input[len..], sizes);
            assert_eq!(result, Ok(()), "{len} bytes");
            output.extend_from_slice(&rest);
            assert!(output == data, "{len} bytes");
        }
    }
}

#[test]
fn one_call_decodes_all_of_the_input() {
    let (input, data) = mixed_file(&text(50_000, 5000));
    let mut output = vec![0; data.len()];
    let mut decoder = new_decoder(4);
    let result = decoder.process(&input, &mut output, LzmaAction::Finish);
    assert_eq!(result, Ok((input.len(), data.len())));
    assert!(decoder.is_finished());
    assert!(output == data);

    // The file ends in the last block.
    let len = input.len() - 300;
    let mut decoder = new_decoder(4);
    let result = decoder.process(&input[..len], &mut output, LzmaAction::Finish);
    let (consumed, written) = result.unwrap();
    assert_eq!(consumed, len);
    let expected = decode(&mut Decoder::new().unwrap(), &input[..len], BUFFER_SIZES[0]).0;
    assert!(written + MAX_MISSING >= expected.len());
    for _ in 0..2 {
        let result = decoder.process(&[], &mut output, LzmaAction::Finish);
        assert_eq!(result, Err(Error::InputEof));
    }
}

#[test]
fn a_call_without_room_does_not_lose_output() {
    let data = text(5000, 100);
    let input = compress(&data, 1000, &[], true);
    let mut decoder = new_decoder(3);
    let mut offset = 0;
    loop {
        match decoder.process(&input[offset..], &mut [], LzmaAction::Finish) {
            Ok((consumed, 0)) => offset += consumed,
            result => {
                assert_eq!(result, Err(Error::OutputEof));
                break;
            }
        }
    }
    let result = decoder.process(&[], &mut [], LzmaAction::Run);
    assert_eq!(result, Ok((0, 0)));
    let (output, result) = decode(&mut decoder, &input[offset..], (100, 1));
    assert_eq!(result, Ok(()));
    assert!(output == data);
}

#[test]
fn notices_come_after_the_output_of_the_streams_before() {
    let (input, _) = mixed_file(&text(20_000, 5000));
    let decoder_options = DecoderOptions::new()
        .with_tell_any_check(true)
        .with_tell_unsupported_check(true);
    let mut expected = Vec::new();
    let mut single = Decoder::with_options(decoder_options.clone()).unwrap();
    let mut decoder = ThreadedDecoder::new(with_options(decoder_options, 3)).unwrap();
    let mut buffer = [0; 1000];
    while !single.is_finished() {
        let offset = single.total_in() as usize;
        let result = single.process(&input[offset..], &mut buffer, LzmaAction::Finish);
        result.unwrap();
        if let Some(notice) = single.check_notice() {
            expected.push((
                notice,
                single.check_id(),
                single.total_in(),
                single.total_out(),
            ));
        }
    }
    assert_eq!(expected.len(), 6);
    assert_eq!(expected[3].0, CheckNotice::UnsupportedCheck(2));

    let mut notices = Vec::new();
    while !decoder.is_finished() {
        let offset = decoder.total_in() as usize;
        let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
        result.unwrap();
        if let Some(notice) = decoder.check_notice() {
            notices.push((
                notice,
                decoder.check_id(),
                decoder.total_in(),
                decoder.total_out(),
            ));
        }
    }
    assert_eq!(notices, expected);
}

#[test]
fn a_notice_does_not_come_before_the_last_byte_of_a_stream() {
    let data = text(1000, 100);
    let input = compress(&data, 1000, &[], true).repeat(2);
    let decoder_options = DecoderOptions::new().with_tell_any_check(true);
    for threads in [1, 3] {
        let options = with_options(decoder_options.clone(), threads);
        let mut decoder = ThreadedDecoder::new(options).unwrap();
        // The first stream has one byte more than there is room for.
        let mut buffer = vec![0; data.len() - 1];
        let mut positions = Vec::new();
        while !decoder.is_finished() {
            let offset = decoder.total_in() as usize;
            let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
            result.unwrap();
            if decoder.check_notice().is_some() {
                positions.push(decoder.total_out());
            }
        }
        assert_eq!(positions, [0, data.len() as u64], "{threads} threads");
    }
}

#[test]
fn the_other_options_mean_the_same() {
    let data = text(3000, 100);
    let first = compress(&data, 1000, &[], true);
    let input = [&first[..], b"other data"].concat();
    let one_stream = DecoderOptions::new().with_concatenated(false);
    for sizes in BUFFER_SIZES {
        let mut decoder = ThreadedDecoder::new(with_options(one_stream.clone(), 3)).unwrap();
        assert!(decode(&mut decoder, &input, sizes) == (data.clone(), Ok(())));
        assert_eq!(decoder.total_in(), first.len() as u64);
    }

    // The CRC32 at the end of the first block.
    let mut input = first;
    let header = lzma_sdk::xz::BlockHeader::parse(&input[12..], input[7]).unwrap();
    let data_size = header.compressed_size().unwrap().next_multiple_of(4);
    input[12 + (header.header_size() + data_size) as usize] ^= 1;
    for ignore in [false, true] {
        let options = DecoderOptions::new().with_ignore_check(ignore);
        let mut decoder = ThreadedDecoder::new(with_options(options, 3)).unwrap();
        let (output, result) = decode(&mut decoder, &input, BUFFER_SIZES[0]);
        let expected = if ignore { Ok(()) } else { Err(Error::Crc) };
        assert_eq!(result, expected);
        assert!(output == data[..if ignore { 3000 } else { 1000 }]);
    }
}

#[test]
fn decoding_goes_on_after_the_memory_limit_was_raised() {
    let data = text(300_000, 5000);
    let large = LzmaOptions::default().with_dict_size(1 << 17).unwrap();
    let large = XzOptions::default()
        .with_lzma2_options(Lzma2Options::default().with_lzma_options(large))
        .with_force_write_sizes_in_header(true)
        .with_block_size(150_000);
    let input = [
        compress(&data, 50_000, &[], true),
        lzma_sdk::xz::compress(&data, &large).unwrap().compressed,
        compress(&data, 50_000, &[], false),
    ]
    .concat();

    for sizes in [BUFFER_SIZES[0], (100, 1000)] {
        let options = DecoderOptions::new().with_memory_limit(1);
        let mut decoder = ThreadedDecoder::new(with_options(options, 4)).unwrap();
        let mut output = Vec::new();
        let mut positions = Vec::new();
        loop {
            let offset = decoder.total_in() as usize;
            let (part, result) = decode(&mut decoder, &input[offset..], sizes);
            output.extend_from_slice(&part);
            assert!(decoder.memory_usage() <= decoder.memory_limit() || result.is_err());
            match result {
                Ok(()) => break,
                Err(error) => {
                    positions.push(output.len());
                    raise_limit(&mut decoder, error);
                }
            }
        }
        assert_eq!(positions, [0, data.len()]);
        assert!(output == data.repeat(3));
    }
}
