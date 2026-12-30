//! Reads the indexes of `.xz` files without decoding the data.

use std::fs;
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use lzma_sdk::xz::{BlockHeader, BlockInfo, Check, StreamFlags, StreamFooter, StreamInfo};
use lzma_sdk::{
    Decoder, Error, FileIndex, FileInfoDecoder, FileInfoStatus, IndexDecoder, LzmaAction, Preset,
    XzOptions,
};

const MAX_SIZE: u64 = (1 << 63) - 1;

/// Files that `xz --list` from XZ Utils 5.8.5 refuses. The others have only errors in their blocks.
const REFUSED: [&str; 19] = [
    "bad-0-backward_size.xz",
    "bad-0-empty-truncated.xz",
    "bad-0-footer_magic.xz",
    "bad-0-header_magic.xz",
    "bad-0-index-1.xz",
    "bad-0-nonempty_index.xz",
    "bad-0cat-alone.xz",
    "bad-0cat-header_magic.xz",
    "bad-0catpad-empty.xz",
    "bad-0pad-empty.xz",
    "bad-1-block_header-1.xz",
    "bad-1-block_header-2.xz",
    "bad-1-stream_flags-1.xz",
    "bad-1-stream_flags-2.xz",
    "bad-1-stream_flags-3.xz",
    "bad-2-index-3.xz",
    "bad-2-index-4.xz",
    "bad-2-index-5.xz",
    "bad-3-index-uncomp-overflow.xz",
];

/// The other files with the numbers of `xz --robot --list`: streams, blocks, uncompressed size, check
/// ID and padding.
const LISTED: [(&str, [u64; 5]); 53] = [
    ("bad-1-block_header-3.xz", [1, 1, 13, 1, 0]),
    ("bad-1-block_header-4.xz", [1, 1, 13, 1, 0]),
    ("bad-1-block_header-5.xz", [1, 1, 13, 1, 0]),
    ("bad-1-block_header-6.xz", [1, 1, 13, 1, 0]),
    ("bad-1-check-crc32-2.xz", [1, 1, 13, 1, 0]),
    ("bad-1-check-crc32.xz", [1, 1, 13, 1, 0]),
    ("bad-1-check-crc64.xz", [1, 1, 13, 4, 0]),
    ("bad-1-check-sha256.xz", [1, 1, 13, 10, 0]),
    (
        "bad-1-index-huge-uncomp.xz",
        [1, 1, 6148914691236517206, 0, 0],
    ),
    ("bad-1-lzma2-1.xz", [1, 1, 13, 0, 0]),
    ("bad-1-lzma2-10.xz", [1, 1, 48, 0, 0]),
    ("bad-1-lzma2-11.xz", [1, 1, 13, 0, 0]),
    ("bad-1-lzma2-2.xz", [1, 1, 457, 1, 0]),
    ("bad-1-lzma2-3.xz", [1, 1, 457, 1, 0]),
    ("bad-1-lzma2-4.xz", [1, 1, 457, 1, 0]),
    ("bad-1-lzma2-5.xz", [1, 1, 457, 1, 0]),
    ("bad-1-lzma2-6.xz", [1, 1, 13, 1, 0]),
    ("bad-1-lzma2-7.xz", [1, 1, 457, 4, 0]),
    ("bad-1-lzma2-8.xz", [1, 1, 457, 4, 0]),
    ("bad-1-lzma2-9.xz", [1, 1, 13, 1, 0]),
    ("bad-1-powerpc-1.xz", [1, 1, 4, 1, 0]),
    ("bad-1-vli-1.xz", [1, 1, 13, 1, 0]),
    ("bad-1-vli-2.xz", [1, 1, 13, 1, 0]),
    ("bad-2-compressed_data_padding.xz", [1, 2, 13, 1, 0]),
    ("bad-2-index-1.xz", [1, 2, 13, 1, 0]),
    ("bad-2-index-2.xz", [1, 2, 13, 1, 0]),
    ("good-0-empty.xz", [1, 0, 0, 1, 0]),
    ("good-0cat-empty.xz", [2, 0, 0, 1, 0]),
    ("good-0catpad-empty.xz", [2, 0, 0, 1, 4]),
    ("good-0pad-empty.xz", [1, 0, 0, 1, 4]),
    ("good-1-3delta-lzma2.xz", [1, 1, 457, 4, 0]),
    ("good-1-arm64-lzma2-1.xz", [1, 1, 8576, 1, 0]),
    ("good-1-arm64-lzma2-2.xz", [1, 1, 8576, 1, 0]),
    ("good-1-block_header-1.xz", [1, 1, 13, 1, 0]),
    ("good-1-block_header-2.xz", [1, 1, 13, 1, 0]),
    ("good-1-block_header-3.xz", [1, 1, 13, 1, 0]),
    ("good-1-check-crc32.xz", [1, 1, 13, 1, 0]),
    ("good-1-check-crc64.xz", [1, 1, 13, 4, 0]),
    ("good-1-check-none.xz", [1, 1, 13, 0, 0]),
    ("good-1-check-sha256.xz", [1, 1, 13, 10, 0]),
    ("good-1-delta-lzma2.tiff.xz", [1, 1, 929138, 1, 0]),
    ("good-1-empty-bcj-lzma2.xz", [1, 1, 0, 1, 0]),
    ("good-1-lzma2-1.xz", [1, 1, 457, 1, 0]),
    ("good-1-lzma2-2.xz", [1, 1, 457, 1, 0]),
    ("good-1-lzma2-3.xz", [1, 1, 457, 1, 0]),
    ("good-1-lzma2-4.xz", [1, 1, 457, 4, 0]),
    ("good-1-lzma2-5.xz", [1, 1, 0, 1, 0]),
    ("good-2-lzma2.xz", [1, 2, 13, 1, 0]),
    ("unsupported-block_header.xz", [1, 1, 13, 1, 0]),
    ("unsupported-check.xz", [1, 1, 13, 2, 0]),
    ("unsupported-filter_flags-1.xz", [1, 1, 13, 1, 0]),
    ("unsupported-filter_flags-2.xz", [1, 1, 13, 1, 0]),
    ("unsupported-filter_flags-3.xz", [1, 1, 13, 1, 0]),
];

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/xz")
}

fn read_file(name: &str) -> Vec<u8> {
    fs::read(data_dir().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// Runs the decoder until it has finished or fails, with input of `piece_len` bytes. Returns the number
/// of seeks.
fn run(decoder: &mut FileInfoDecoder, file: &[u8], piece_len: usize) -> Result<usize, Error> {
    run_in_pieces(decoder, file, || piece_len)
}

fn run_in_pieces(
    decoder: &mut FileInfoDecoder,
    file: &[u8],
    mut piece_len: impl FnMut() -> usize,
) -> Result<usize, Error> {
    let mut position = 0;
    let mut seeks = 0;
    loop {
        let rest = file.get(position..).unwrap_or_default();
        let input = &rest[..rest.len().min(piece_len())];
        let action = if input.is_empty() {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };
        match decoder.process(input, action)? {
            FileInfoStatus::Consumed(count) => {
                assert_eq!(count, input.len());
                position += count;
            }
            FileInfoStatus::Seek(offset) => {
                assert!(offset < decoder.file_size());
                let offset = usize::try_from(offset).unwrap();
                let end = position + input.len();
                assert!(!(position..=end).contains(&offset), "needless seek");
                position = offset;
                seeks += 1;
            }
            FileInfoStatus::Finished => {
                assert!(decoder.is_finished());
                return Ok(seeks);
            }
        }
    }
}

fn decode(file: &[u8], piece_len: usize) -> Result<FileIndex, Error> {
    decode_with_size(file, file.len() as u64, piece_len)
}

fn decode_with_size(file: &[u8], size: u64, piece_len: usize) -> Result<FileIndex, Error> {
    let mut decoder = FileInfoDecoder::new(size, u64::MAX);
    run(&mut decoder, file, piece_len)?;
    Ok(decoder.into_index().unwrap())
}

/// Everything that an index says.
fn contents(index: &FileIndex) -> (Vec<StreamInfo>, Vec<BlockInfo>, [u64; 4]) {
    let totals = [
        index.stream_count(),
        index.block_count(),
        index.file_size(),
        index.uncompressed_size(),
    ];
    (index.streams().collect(), index.blocks().collect(), totals)
}

/// Returns the CRC32 of `fields` as it is stored in the file.
fn crc(fields: &[u8]) -> [u8; 4] {
    lzma_sdk::crc32(fields).to_le_bytes()
}

/// Returns a stream with this index field. The blocks have only zeros.
fn stream_with_field(blocks_size: usize, field: &[u8], check_id: u8) -> Vec<u8> {
    let flags = [0, check_id];
    let index_size = u32::try_from(field.len() / 4 - 1).unwrap();
    let footer = [&index_size.to_le_bytes()[..], &flags].concat();
    [
        &b"\xfd7zXZ\0"[..],
        &flags,
        &crc(&flags),
        &vec![0; blocks_size],
        field,
        &crc(&footer),
        &footer,
        b"YZ",
    ]
    .concat()
}

/// Returns a stream with blocks of these unpadded and uncompressed sizes.
fn stream(blocks: &[(u64, u64)], check_id: u8) -> Vec<u8> {
    let mut index = FileIndex::new();
    index.add_stream().unwrap();
    let mut blocks_size = 0;
    for (unpadded_size, uncompressed_size) in blocks {
        index.add_block(*unpadded_size, *uncompressed_size).unwrap();
        blocks_size += usize::try_from(unpadded_size.next_multiple_of(4)).unwrap();
    }
    stream_with_field(blocks_size, &index.to_index_field().unwrap(), check_id)
}

/// Returns an index field with these integers, padding and the right CRC32.
fn raw_field(fields: &[u8]) -> Vec<u8> {
    let mut field = [&[0], fields].concat();
    field.resize(field.len().next_multiple_of(4), 0);
    let crc = crc(&field);
    field.extend_from_slice(&crc);
    field
}

/// Three streams with different checks. The second one has no blocks.
fn three_streams() -> Vec<u8> {
    [
        stream(&[(101, 1000), (5, 0), (200, 24)], 1),
        vec![0; 8],
        stream(&[], 0),
        stream(&[(33, 7)], 10),
        vec![0; 4],
    ]
    .concat()
}

#[test]
fn all_files_give_the_numbers_of_xz_utils() {
    let mut count = 0;
    for entry in fs::read_dir(data_dir()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if !name.ends_with(".xz") {
            continue;
        }
        count += 1;
        let file = read_file(&name);
        let listed = LISTED.iter().find(|(listed, _)| *listed == name);
        for piece_len in [1, 7, 100, usize::MAX] {
            let result = decode(&file, piece_len).map(|index| {
                assert_eq!(index.file_size(), file.len() as u64, "{name}");
                let padding = index.streams().map(|stream| stream.padding).sum();
                let checks = u64::from(index.checks());
                let streams = index.stream_count();
                let blocks = index.block_count();
                [streams, blocks, index.uncompressed_size(), checks, padding]
            });
            let expected = match listed {
                Some((_, [streams, blocks, size, check_id, padding])) => {
                    Ok([*streams, *blocks, *size, 1 << check_id, *padding])
                }
                None if name == "bad-0-header_magic.xz" => Err(Error::NoArchive),
                None => {
                    assert!(REFUSED.contains(&name.as_str()), "{name}");
                    Err(Error::Data)
                }
            };
            assert_eq!(result, expected, "{name} by {piece_len}");
        }
    }
    assert_eq!(count, REFUSED.len() + LISTED.len());
}

#[test]
fn streams_and_blocks_have_the_right_places() {
    let file = three_streams();
    let index = decode(&file, usize::MAX).unwrap();

    assert_eq!(index.stream_count(), 3);
    assert_eq!(index.block_count(), 4);
    assert_eq!(index.file_size(), file.len() as u64);
    assert_eq!(index.uncompressed_size(), 1031);
    assert_eq!(index.checks(), 1 | 1 << 1 | 1 << 10);

    let streams: Vec<_> = index
        .streams()
        .map(|stream| {
            let offsets = (stream.compressed_offset, stream.uncompressed_offset);
            let sizes = (stream.compressed_size, stream.uncompressed_size);
            let counts = (stream.number, stream.block_count, stream.padding);
            (counts, offsets, sizes, stream.check_id)
        })
        .collect();
    // The blocks have 104, 8 and 200 bytes, and the index has 16. Header and footer have 24.
    let expected = [
        ((1, 3, 8), (0, 0), (352, 1024), Some(1)),
        ((2, 0, 0), (360, 1024), (32, 0), Some(0)),
        ((3, 1, 4), (392, 1024), (68, 7), Some(10)),
    ];
    assert_eq!(streams, expected);
    assert_eq!(index.stream(3), index.streams().last());
    assert_eq!(index.stream(0), None);
    assert_eq!(index.stream(4), None);

    let blocks: Vec<_> = index
        .blocks()
        .map(|block| {
            let numbers = [
                block.stream_number,
                block.number_in_stream,
                block.number_in_file,
            ];
            let offsets = (block.compressed_offset, block.uncompressed_offset);
            let sizes = [
                block.total_size,
                block.unpadded_size,
                block.uncompressed_size,
            ];
            (numbers, offsets, sizes)
        })
        .collect();
    let expected = [
        ([1, 1, 1], (12, 0), [104, 101, 1000]),
        ([1, 2, 2], (116, 1000), [8, 5, 0]),
        ([1, 3, 3], (124, 1000), [200, 200, 24]),
        ([3, 1, 4], (404, 1024), [36, 33, 7]),
    ];
    assert_eq!(blocks, expected);
}

#[test]
fn the_size_of_the_pieces_does_not_matter() {
    let many_blocks: Vec<_> = (0..10_000)
        .map(|number| (5 + number % 50, number))
        .collect();
    let files = [
        three_streams(),
        stream(&many_blocks, 4),
        [
            stream(&many_blocks[..3000], 4),
            vec![0; 20_000],
            three_streams(),
            stream(&many_blocks[..100], 1),
        ]
        .concat(),
    ];
    let mut state = 1_u32;
    for file in files {
        let expected = contents(&decode(&file, usize::MAX).unwrap());
        assert_eq!(expected.2[2], file.len() as u64);
        for piece_len in [1, 11, 12, 13, 1000, 8192, 8193] {
            let index = decode(&file, piece_len).unwrap();
            assert_eq!(contents(&index), expected, "by {piece_len}");
        }
        for max_len in [20, 9000] {
            let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
            let result = run_in_pieces(&mut decoder, &file, || {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                1 + (state >> 16) as usize % max_len
            });
            result.unwrap();
            assert_eq!(contents(decoder.index().unwrap()), expected);
        }
        let index = FileIndex::from_reader(Cursor::new(&file), u64::MAX).unwrap();
        assert_eq!(contents(&index), expected);
    }
}

#[test]
fn no_seek_is_needed_if_the_whole_file_is_given() {
    let blocks = vec![(1000, 1); 5000];
    let file = [stream(&blocks, 1), stream(&blocks, 1)].concat();
    let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
    assert_eq!(run(&mut decoder, &file, usize::MAX), Ok(0));
    assert_eq!(decoder.total_in(), file.len() as u64);
}

#[test]
fn seeks_are_rare_for_small_streams_and_long_padding() {
    for file in [
        stream(&[], 1).repeat(20_000),
        stream(&[(5, 1)], 1).repeat(20_000),
        [stream(&[], 1), vec![0; 640_000]].concat(),
    ] {
        let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
        let seeks = run(&mut decoder, &file, 4096).unwrap();
        // Every part of 8 KiB needs one seek. The parts overlap a little if a stream is at their edge.
        assert_eq!(seeks, file.len().div_ceil(8192));
        assert_eq!(decoder.index().unwrap().file_size(), file.len() as u64);
    }
}

#[test]
fn an_index_is_read_without_needless_seeks() {
    // The index has more than 8 KiB. One seek goes to the footer and one to the start of the index.
    let long_index = stream(&[(5, 1); 10_000], 1);
    // The last 8 KiB start in the index. The second seek also gets the header and the index
    // of the first stream.
    let small_index = [
        stream(&[(20_000, 1)], 1),
        stream(&[(5, 1); 300], 1),
        vec![0; 8192 - 12 - 300],
    ]
    .concat();
    for (file, block_count) in [(long_index, 10_000), (small_index, 301)] {
        for piece_len in [1, 1000, 4096, 8192] {
            let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
            let seeks = run(&mut decoder, &file, piece_len);
            assert_eq!(seeks, Ok(2), "{block_count} blocks by {piece_len}");
            assert_eq!(decoder.index().unwrap().block_count(), block_count);
        }
    }
}

#[test]
fn files_from_the_encoder_have_the_expected_blocks() {
    let block_size = 1 << 16;
    let mut data = b"some text for the encoder ".repeat(10_000);
    data.truncate(2 * block_size + 1000);
    let mut file = Vec::new();
    for check in [Check::Crc32, Check::Sha256] {
        for force_sizes in [false, true] {
            let options = XzOptions::from_preset(Preset::new(0).unwrap())
                .with_check(check)
                .with_block_size(block_size as u64)
                .with_force_write_sizes_in_header(force_sizes);
            file.extend(lzma_sdk::xz::compress(&data, &options).unwrap().compressed);
        }
    }

    let index = decode(&file, 1000).unwrap();
    assert_eq!(index.stream_count(), 4);
    assert_eq!(index.block_count(), 12);
    assert_eq!(index.file_size(), file.len() as u64);
    assert_eq!(index.uncompressed_size(), 4 * data.len() as u64);
    assert_eq!(index.checks(), 1 << 1 | 1 << 10);

    for block in index.blocks() {
        let expected = [block_size, block_size, 1000][(block.number_in_stream - 1) as usize];
        assert_eq!(block.uncompressed_size, expected as u64);

        let check_id = index.stream(block.stream_number).unwrap().check_id.unwrap();
        let start = usize::try_from(block.compressed_offset).unwrap();
        let end = start + usize::try_from(block.total_size).unwrap();
        let header = BlockHeader::parse(&file[start..end], check_id).unwrap();
        let has_sizes = block.stream_number % 2 == 0;
        let compressed_size = header.compressed_size_for(block.unpadded_size).unwrap();
        assert_eq!(
            header.compressed_size(),
            has_sizes.then_some(compressed_size)
        );
        assert_eq!(
            header.uncompressed_size(),
            has_sizes.then_some(expected as u64)
        );
        assert!(header.dict_size() >= 1 << 16);
        assert!(header.filters().is_empty());
        let check_size = Check::size_from_id(check_id).unwrap() as u64;
        assert_eq!(
            header.header_size() + compressed_size + check_size,
            block.unpadded_size
        );
    }
}

#[test]
fn a_wrong_file_size_is_an_error() {
    let file = three_streams();
    let size = file.len() as u64;
    for (wrong_size, expected) in [
        (0, Error::NoArchive),
        (11, Error::NoArchive),
        (12, Error::Data),
        (20, Error::Data),
        (size - 8, Error::Data),
        (size - 1, Error::Data),
        (size + 1, Error::Data),
        (size + 4, Error::InputEof),
        (size + 100_000, Error::InputEof),
        (MAX_SIZE - 3, Error::InputEof),
        (MAX_SIZE + 1, Error::Data),
        (u64::MAX, Error::Data),
    ] {
        for piece_len in [1, 12, 1000] {
            // The offset of the seek does not have to fit in memory.
            let mut decoder = FileInfoDecoder::new(wrong_size, u64::MAX);
            let mut position = 0;
            let error = loop {
                let start = usize::try_from(position).unwrap_or(usize::MAX);
                let rest = file.get(start..).unwrap_or_default();
                let input = &rest[..rest.len().min(piece_len)];
                match decoder.process(input, LzmaAction::Finish) {
                    Ok(FileInfoStatus::Consumed(count)) => position += count as u64,
                    Ok(FileInfoStatus::Seek(offset)) => position = offset,
                    Ok(FileInfoStatus::Finished) => panic!("{wrong_size} is accepted"),
                    Err(error) => break error,
                }
            };
            assert_eq!(error, expected, "size {wrong_size} by {piece_len}");
            // The decoder can go on after this error.
            if error != Error::InputEof {
                assert_eq!(decoder.process(&file, LzmaAction::Run), Err(error));
            }
        }
    }
    // Without the padding this is a complete file.
    assert!(decode_with_size(&file, size - 4, 100).is_ok());
}

#[test]
fn truncated_files_are_an_error() {
    let file = three_streams();
    // Here a stream or a part of its padding ends.
    let complete = [352, 356, 360, 392, 460, 464];
    for len in 0..=file.len() {
        let result = decode(&file[..len], 50);
        if complete.contains(&len) {
            assert_eq!(result.unwrap().file_size(), len as u64);
        } else {
            let expected = if len < 12 {
                Error::NoArchive
            } else {
                Error::Data
            };
            assert_eq!(result.err(), Some(expected), "{len} bytes");
        }
    }
}

#[test]
fn padding_must_be_a_multiple_of_four() {
    let part = stream(&[(5, 1)], 1);
    for padding in 1..=9 {
        // The size of the file is right in every case.
        let end = (8 - padding % 4) % 4;
        let file = [&part[..], &vec![0; padding], &part, &vec![0; end]].concat();
        let result = decode(&file, 1000).map(|index| index.stream_count());
        let expected = if padding % 4 == 0 {
            Ok(2)
        } else {
            Err(Error::Data)
        };
        assert_eq!(result, expected, "{padding} bytes");
    }
}

#[test]
fn header_and_footer_must_have_the_same_flags() {
    let good = stream(&[(5, 1)], 1);
    let other = stream(&[(5, 1)], 4);
    let mixed = [&good[..12], &other[12..]].concat();
    assert_eq!(decode(&mixed, 1000).err(), Some(Error::Data));
    let file = [&good[..], &mixed].concat();
    assert_eq!(decode(&file, 1000).err(), Some(Error::Data));

    let reserved = stream(&[(5, 1)], 16);
    assert_eq!(decode(&reserved, 1000).err(), Some(Error::Unsupported));
    let file = [&good[..], &reserved].concat();
    assert_eq!(decode(&file, 1000).err(), Some(Error::Unsupported));
}

#[test]
fn a_damaged_index_with_the_right_crc_is_an_error() {
    let good = stream(&[], 1);
    for fields in [
        // Too few and too many blocks.
        &[1, 5, 1, 5, 1][..],
        &[3, 5, 1, 5, 1],
        // The blocks need more or less room than there is.
        &[2, 9, 1, 5, 1],
        &[1, 5, 1],
        &[2, 4, 1, 5, 1],
        &[2, 5, 1, 0x80, 0, 1],
    ] {
        let file = stream_with_field(16, &raw_field(fields), 1);
        for piece_len in [1, 1000] {
            assert_eq!(decode(&file, piece_len).err(), Some(Error::Data));
            let file = [&good[..], &file].concat();
            assert_eq!(decode(&file, piece_len).err(), Some(Error::Data));
        }
    }
    let file = stream_with_field(16, &raw_field(&[2, 5, 1, 5, 1]), 1);
    assert!(decode(&file, 1000).is_ok());

    // The size in the footer does not end at the end of the index.
    let field = [raw_field(&[2, 5, 1, 5, 1]), vec![0; 4]].concat();
    let file = stream_with_field(16, &field, 1);
    assert_eq!(decode(&file, 1000).err(), Some(Error::Data));
}

#[test]
fn every_changed_bit_outside_the_blocks_is_found() {
    let file = three_streams();
    let index = decode(&file, 1000).unwrap();
    let expected = contents(&index);
    let is_in_block = |offset| {
        let mut blocks = index.blocks();
        blocks.any(|block| {
            let end = block.compressed_offset + block.total_size;
            (block.compressed_offset..end).contains(&offset)
        })
    };
    for bit in 0..file.len() * 8 {
        let mut bad = file.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        let result = decode(&bad, 1000).map(|index| contents(&index));
        let expected = if is_in_block(bit as u64 / 8) {
            Ok(expected.clone())
        } else if bit < 6 * 8 {
            // The magic bytes of the first stream.
            Err(Error::NoArchive)
        } else {
            Err(Error::Data)
        };
        assert_eq!(result, expected, "bit {bit}");
    }
}

#[test]
fn every_changed_bit_in_an_index_field_is_found() {
    let good = raw_field(&[3, 0x85, 1, 7, 5, 0, 0x80, 2, 0x90, 3]);
    assert!(FileIndex::from_index_field(&good, u64::MAX).is_ok());
    for bit in 0..good.len() * 8 {
        let mut bad = good.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        let result = FileIndex::from_index_field(&bad, u64::MAX);
        assert_eq!(result.err(), Some(Error::Data), "bit {bit}");

        // The number of blocks can get larger, and then the field looks truncated.
        let mut decoder = IndexDecoder::new(u64::MAX);
        let mut offset = 0;
        let error = loop {
            match decoder.process(&bad[offset..], LzmaAction::Finish) {
                Ok(count) => offset += count,
                Err(error) => break error,
            }
            assert!(!decoder.is_finished(), "bit {bit}");
        };
        let is_known = matches!(error, Error::Data | Error::InputEof);
        assert!(is_known, "bit {bit}: {error}");
        // The error stays.
        let result = decoder.process(&[], LzmaAction::Finish);
        assert_eq!(result, Err(error), "bit {bit}");
        assert!(decoder.index().is_none());
    }
}

#[test]
fn sums_over_the_limits_are_an_error() {
    let half = (5, 1 << 62);
    let one = stream(&[half], 1);
    assert_eq!(
        decode(&one, 1000).unwrap().uncompressed_size(),
        half.1,
        "one stream is fine"
    );
    let file = one.repeat(2);
    assert_eq!(decode(&file, 1000).err(), Some(Error::Data));

    let size = [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x40];
    let fields = [&[2, 5][..], &size, &[5], &size].concat();
    let file = stream_with_field(16, &raw_field(&fields), 1);
    assert_eq!(decode(&file, 1000).err(), Some(Error::Data));
}

#[test]
fn a_huge_record_count_needs_no_memory() {
    for count in [
        &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f][..],
        &[0xff, 0xff, 0xff, 0xff, 0x7f],
        &[0xff, 0x7f],
    ] {
        let field = raw_field(&[count, &[5, 1]].concat());
        let file = stream_with_field(8, &field, 1);
        for limit in [20_000, u64::MAX] {
            let mut decoder = FileInfoDecoder::new(file.len() as u64, limit);
            assert_eq!(run(&mut decoder, &file, 1000), Err(Error::Data));
        }
        let result = FileIndex::from_index_field(&field, 20_000);
        assert_eq!(result.err(), Some(Error::Data));
    }

    // Without the size of the field the count may be right.
    let start = [0, 0xff, 0xff, 0xff, 0x7f, 5, 1];
    let mut decoder = IndexDecoder::new(1 << 20);
    assert_eq!(decoder.process(&start, LzmaAction::Run), Ok(5));
    let result = decoder.process(&start[5..], LzmaAction::Run);
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));
    // No index can have so many records.
    let mut decoder = IndexDecoder::new(u64::MAX);
    let start = [0, 0xff, 0xff, 0xff, 0xff, 0x7f];
    assert_eq!(decoder.process(&start, LzmaAction::Run), Ok(6));
    assert_eq!(decoder.process(&[5], LzmaAction::Run), Err(Error::Data));
}

#[test]
fn the_memory_limit_counts_all_streams_and_can_be_raised() {
    let blocks: Vec<_> = (0..5000).map(|number| (5 + number % 9, number)).collect();
    let file = [
        stream(&blocks, 1),
        stream(&blocks[..100], 4),
        vec![0; 4],
        stream(&blocks[..2000], 10),
    ]
    .concat();
    let expected = contents(&decode(&file, 1000).unwrap());

    for piece_len in [1, 1000, usize::MAX] {
        let mut decoder = FileInfoDecoder::new(file.len() as u64, 1);
        let mut position = 0;
        let mut required_sizes = Vec::new();
        while !decoder.is_finished() {
            let rest = &file[position..];
            let input = &rest[..rest.len().min(piece_len)];
            match decoder.process(input, LzmaAction::Run) {
                Ok(FileInfoStatus::Consumed(count)) => position += count,
                Ok(FileInfoStatus::Seek(offset)) => position = usize::try_from(offset).unwrap(),
                Ok(FileInfoStatus::Finished) => {}
                Err(Error::MemoryLimit { required, limit }) => {
                    assert_eq!(limit, decoder.memory_limit());
                    assert_eq!(required, decoder.memory_usage());
                    let error = Error::MemoryLimit { required, limit };
                    let again = decoder.process(input, LzmaAction::Finish);
                    assert_eq!(again, Err(error));
                    let limit = required - 1;
                    let error = Error::MemoryLimit { required, limit };
                    assert_eq!(decoder.set_memory_limit(limit), Err(error));
                    decoder.set_memory_limit(required).unwrap();
                    required_sizes.push(required);
                }
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(contents(decoder.index().unwrap()), expected);
        assert_eq!(required_sizes.len(), 3);
        assert!(required_sizes[0] >= 2000 * 16);
        assert!(required_sizes[1] >= required_sizes[0] + 100 * 16);
        assert!(required_sizes[2] >= required_sizes[1] + 5000 * 16);
        assert!(required_sizes[2] < 7100 * 16 + 20_000);

        // The last number is enough from the start.
        let mut decoder = FileInfoDecoder::new(file.len() as u64, required_sizes[2]);
        run(&mut decoder, &file, piece_len).unwrap();
    }
}

#[test]
fn an_index_field_is_decoded_in_pieces_of_any_size() {
    for block_count in [0, 1, 2, 3, 5000] {
        let blocks: Vec<_> = (0..block_count)
            .map(|number| (5 + number, number))
            .collect();
        let mut index = FileIndex::new();
        index.add_stream().unwrap();
        for (unpadded_size, uncompressed_size) in &blocks {
            index.add_block(*unpadded_size, *uncompressed_size).unwrap();
        }
        let field = index.to_index_field().unwrap();
        let expected = contents(&index);

        let read = FileIndex::from_index_field(&field, u64::MAX).unwrap();
        assert_eq!(contents(&read), expected);
        assert_eq!(read.to_index_field().unwrap(), field);
        let truncated = FileIndex::from_index_field(&field[..field.len() - 1], u64::MAX);
        assert_eq!(truncated.err(), Some(Error::Data));

        let input = [&field[..], &[0; 9]].concat();
        let result = FileIndex::from_index_field(&input, u64::MAX);
        assert_eq!(result.err(), Some(Error::Data));
        for piece_len in [1, 2, 7, input.len()] {
            let mut decoder = IndexDecoder::new(1);
            let mut offset = 0;
            let mut raised = 0;
            while !decoder.is_finished() {
                assert!(decoder.index().is_none());
                let end = input.len().min(offset + piece_len);
                match decoder.process(&input[offset..end], LzmaAction::Run) {
                    Ok(count) => offset += count,
                    Err(Error::MemoryLimit { required, .. }) => {
                        assert_eq!(required, decoder.memory_usage());
                        assert!(decoder.set_memory_limit(required - 1).is_err());
                        decoder.set_memory_limit(required).unwrap();
                        raised += 1;
                    }
                    Err(error) => panic!("{error}"),
                }
            }
            assert_eq!(raised, 1);
            assert_eq!(offset, field.len());
            assert_eq!(decoder.total_in(), field.len() as u64);
            assert_eq!(decoder.process(&input, LzmaAction::Finish), Ok(0));
            assert_eq!(contents(&decoder.into_index().unwrap()), expected);
        }

        let mut decoder = IndexDecoder::new(u64::MAX);
        let truncated = &field[..field.len() - 1];
        assert_eq!(
            decoder.process(truncated, LzmaAction::Finish),
            Ok(truncated.len())
        );
        assert_eq!(
            decoder.process(&[], LzmaAction::Finish),
            Err(Error::InputEof)
        );
        // More input can still follow.
        let last = &field[field.len() - 1..];
        assert_eq!(decoder.process(last, LzmaAction::Finish), Ok(1));
        assert!(decoder.is_finished());
    }
}

#[test]
fn only_decoder_actions_are_accepted() {
    let file = three_streams();
    let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
    let mut index_decoder = IndexDecoder::new(u64::MAX);
    for action in [LzmaAction::SyncFlush, LzmaAction::FullFlush] {
        assert_eq!(decoder.process(&file, action), Err(Error::Param));
        assert_eq!(index_decoder.process(&[0], action), Err(Error::Param));
    }
    assert!(run(&mut decoder, &file, 1000).is_ok());
}

/// A file that fails after a number of reads and returns few bytes at a time.
struct SlowFile {
    file: Cursor<Vec<u8>>,
    reads_left: usize,
    seeks_left: usize,
    is_interrupted: bool,
}

impl Read for SlowFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.is_interrupted = !self.is_interrupted;
        if self.is_interrupted {
            return Err(ErrorKind::Interrupted.into());
        }
        if self.reads_left == 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.reads_left -= 1;
        let len = buffer.len().min(100);
        self.file.read(&mut buffer[..len])
    }
}

impl Seek for SlowFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if self.seeks_left == 0 {
            return Err(ErrorKind::BrokenPipe.into());
        }
        self.seeks_left -= 1;
        self.file.seek(position)
    }
}

#[test]
fn io_errors_are_not_format_errors() {
    let blocks = vec![(1000, 1); 100];
    let data = [stream(&blocks, 1), stream(&blocks, 1)].concat();
    let read = |reads_left, seeks_left| {
        let mut file = SlowFile {
            file: Cursor::new(data.clone()),
            reads_left,
            seeks_left,
            is_interrupted: false,
        };
        let index = FileIndex::from_reader(&mut file, u64::MAX)?;
        Ok((index.block_count(), file.reads_left, file.seeks_left))
    };
    let (block_count, reads_left, seeks_left) = read(1000, 1000).unwrap();
    assert_eq!(block_count, 200);
    let (reads, seeks) = (1000 - reads_left, 1000 - seeks_left);
    assert!(seeks > 2);

    for count in 0..reads {
        let kind = ErrorKind::PermissionDenied;
        let result = read(count, 1000);
        assert!(matches!(result, Err(Error::Io { kind: found, .. }) if found == kind));
    }
    for count in 0..seeks {
        let kind = ErrorKind::BrokenPipe;
        let result = read(1000, count);
        assert!(matches!(result, Err(Error::Io { kind: found, .. }) if found == kind));
    }

    let result = FileIndex::from_reader(Cursor::new(&data[..data.len() - 4]), u64::MAX);
    assert_eq!(result.err(), Some(Error::Data));
    let result = FileIndex::from_reader(Cursor::new(&data), 10_000);
    assert!(matches!(result, Err(Error::MemoryLimit { .. })));
}

#[test]
fn header_and_footer_are_parsed() {
    let file = stream(&[(5, 1), (5, 1)], 10);
    let flags = StreamFlags::parse_header(file.first_chunk().unwrap()).unwrap();
    let footer = StreamFooter::parse(file.last_chunk().unwrap()).unwrap();
    assert_eq!(flags.check_id(), 10);
    assert_eq!(footer.flags(), flags);
    assert_eq!(footer.index_size(), 12);
    let result = StreamFlags::parse_header(file.last_chunk().unwrap());
    assert_eq!(result, Err(Error::NoArchive));
}

#[test]
fn the_header_of_a_block_tells_what_the_decoder_needs() {
    // One file with sizes in the header and three filters, and one without sizes.
    for (name, filter_count, sizes) in [
        ("good-1-3delta-lzma2.xz", 3, (None, None)),
        ("good-1-block_header-1.xz", 0, (Some(17), Some(13))),
        ("good-1-check-sha256.xz", 0, (None, None)),
    ] {
        let file = read_file(name);
        let index = decode(&file, 1000).unwrap();
        let block = index.blocks().next().unwrap();
        let check_id = index.stream(1).unwrap().check_id.unwrap();
        let start = usize::try_from(block.compressed_offset).unwrap();

        let header = BlockHeader::parse(&file[start..], check_id).unwrap();
        assert_eq!(header.filters().len(), filter_count, "{name}");
        assert_eq!(header.uncompressed_size(), sizes.1, "{name}");
        assert_eq!(header.compressed_size(), sizes.0, "{name}");

        let mut decoder = Decoder::new().unwrap();
        let mut output = [0; 1000];
        decoder
            .process(&file, &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(header.memory_usage(), decoder.memory_usage(), "{name}");
    }
}
