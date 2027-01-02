//! Tests of the stream headers, block headers and stream footers.

use super::*;
use crate::xz::format::MAX_SIZE;
use crate::BranchFilter;

const LZMA2: (u64, &[u8]) = (LZMA2_ID, &[8]);
const X86: (u64, &[u8]) = (4, &[]);

fn header(filters: &[(u64, &[u8])], sizes: Option<BlockSizes>) -> Vec<u8> {
    let mut flags = FilterFlags::empty();
    for (id, properties) in filters {
        flags.push(*id, properties);
    }
    block_header(&flags, sizes)
}

fn parse(filters: &[(u64, &[u8])]) -> Result<BlockHeader> {
    parse_block_header(&header(filters, None), 0)
}

/// Returns a header with these flags and fields, zeros up to `size` bytes and the right CRC32.
fn raw_header(flags: u8, fields: &[u8], size: usize) -> Vec<u8> {
    let mut header = vec![(size / 4 - 1) as u8, flags];
    header.extend_from_slice(fields);
    header.resize(size - 4, 0);
    header.extend_from_slice(&crate::crc32(&header).to_le_bytes());
    header
}

fn read_integer(bytes: &[u8]) -> Result<u64> {
    FieldReader(bytes).integer()
}

#[test]
fn integers_have_one_encoding_and_a_limit() {
    assert_eq!(read_integer(&[0]), Ok(0));
    assert_eq!(read_integer(&[0x7f, 1]), Ok(0x7f));
    assert_eq!(read_integer(&[0xb4, 0x24]), Ok(0x1234));
    let largest = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
    assert_eq!(read_integer(&largest), Ok(MAX_SIZE));
    for bytes in [
        &[][..],
        &[0x80],
        &[0x80, 0],
        &[0xff, 0x80, 0],
        &[0xff; 9],
        &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
    ] {
        assert_eq!(read_integer(bytes), Err(Error::Data), "{bytes:x?}");
    }
}

#[test]
fn stream_flags_are_checked() {
    let header = |flags: [u8; 2]| {
        let crc = crate::crc32(&flags).to_le_bytes();
        let bytes = [&HEADER_MAGIC[..], &flags, &crc].concat();
        StreamFlags::parse_header(bytes.first_chunk().unwrap())
    };
    let footer = |flags: [u8; 2], magic: [u8; 2]| {
        let fields = [&[0xff; 4][..], &flags].concat();
        let crc = crate::crc32(&fields).to_le_bytes();
        let bytes = [&crc[..], &fields, &magic].concat();
        StreamFooter::parse(bytes.first_chunk().unwrap())
    };
    for check_id in 0..=15 {
        let flags = StreamFlags { check_id };
        assert_eq!(header([0, check_id]), Ok(flags));
        let index_size = 1 << 34;
        let expected = StreamFooter { flags, index_size };
        assert_eq!(footer([0, check_id], FOOTER_MAGIC), Ok(expected));
    }
    for flags in [[1, 1], [0x80, 1], [0, 0x10], [0, 0x81]] {
        assert_eq!(header(flags), Err(Error::Unsupported));
        assert_eq!(footer(flags, FOOTER_MAGIC), Err(Error::Unsupported));
    }
    assert_eq!(footer([0, 1], *b"YY"), Err(Error::Data));
}

#[test]
fn every_changed_bit_in_a_block_header_is_found() {
    let good = header(&[X86, LZMA2], None);
    assert!(parse_block_header(&good, 0).is_ok());
    for bit in 0..good.len() * 8 {
        let mut bad = good.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(parse_block_header(&bad, 0), Err(Error::Data));
    }
    for len in 0..good.len() {
        assert_eq!(parse_block_header(&good[..len], 0), Err(Error::Data));
    }
}

#[test]
fn all_filters_are_read_with_their_properties() {
    let branch_filters = [
        (4, BranchFilter::X86),
        (5, BranchFilter::PowerPc),
        (6, BranchFilter::Ia64),
        (7, BranchFilter::Arm),
        (8, BranchFilter::ArmThumb),
        (9, BranchFilter::Sparc),
        (10, BranchFilter::Arm64),
        (11, BranchFilter::RiscV),
    ];
    for (id, filter) in branch_filters {
        for (properties, start_offset) in [
            (&[][..], 0),
            (&[0; 4], 0),
            (&[0x10, 0, 0, 0xf0], 0xf000_0010),
        ] {
            let filter = Filter::Branch {
                filter,
                start_offset,
            };
            let result = parse(&[(id, properties), LZMA2]);
            if filter.check().is_ok() {
                assert_eq!(result.unwrap().filters, [filter]);
            } else {
                assert_eq!(result, Err(Error::Unsupported));
            }
        }
        for properties in [&[0][..], &[0; 3], &[0; 5]] {
            let result = parse(&[(id, properties), LZMA2]);
            assert_eq!(result, Err(Error::Unsupported));
        }
    }
    // The start offset must have the alignment of the instructions.
    for (id, start_offset) in [(5, 2), (6, 8), (7, 1), (8, 1), (9, 2)] {
        let result = parse(&[(id, &[start_offset, 0, 0, 0]), LZMA2]);
        assert_eq!(result, Err(Error::Unsupported));
    }

    for (property, distance) in [(0, 1), (255, 256)] {
        let result = parse(&[(3, &[property]), LZMA2]);
        assert_eq!(result.unwrap().filters, [Filter::Delta { distance }]);
    }
    for properties in [&[][..], &[0; 2]] {
        let result = parse(&[(3, properties), LZMA2]);
        assert_eq!(result, Err(Error::Unsupported));
    }
}

#[test]
fn dictionary_sizes_are_read() {
    for (property, dict_size) in [
        (0, 1 << 12),
        (1, 3 << 11),
        (24, 1 << 24),
        (39, 3 << 30),
        (40, u32::MAX),
    ] {
        let header = parse(&[(LZMA2_ID, &[property])]).unwrap();
        assert_eq!(header.dict_size, dict_size);
    }
    for properties in [&[41][..], &[0x40], &[0x80], &[], &[8, 0]] {
        let result = parse(&[(LZMA2_ID, properties)]);
        assert_eq!(result, Err(Error::Unsupported));
    }
}

#[test]
fn lzma2_must_be_the_last_filter() {
    assert_eq!(parse(&[X86, X86, X86, LZMA2]).unwrap().filters.len(), 3);
    for filters in [
        &[X86][..],
        &[X86, X86, X86, X86],
        &[LZMA2, X86],
        &[LZMA2, LZMA2],
        &[X86, LZMA2, X86, LZMA2],
        &[(0x22, &[]), LZMA2],
        &[(FIRST_RESERVED_FILTER_ID - 1, &[]), LZMA2],
    ] {
        assert_eq!(parse(filters), Err(Error::Unsupported));
    }
    let reserved = (FIRST_RESERVED_FILTER_ID, &[][..]);
    assert_eq!(parse(&[reserved, LZMA2]), Err(Error::Data));
}

#[test]
fn reserved_bits_and_padding_are_unsupported() {
    let fields = [0x21, 1, 8];
    assert!(parse_block_header(&raw_header(0, &fields, 1024), 0).is_ok());
    for bit in [4, 8, 0x10, 0x20] {
        let header = raw_header(bit, &fields, 12);
        assert_eq!(parse_block_header(&header, 0), Err(Error::Unsupported));
    }
    let header = raw_header(0, &[0x21, 1, 8, 0, 0, 1], 12);
    assert_eq!(parse_block_header(&header, 0), Err(Error::Unsupported));
    // The properties do not fit in the header.
    for properties_size in [7, 100, 0x7f] {
        let header = raw_header(0, &[0x21, properties_size, 8], 12);
        assert_eq!(parse_block_header(&header, 0), Err(Error::Data));
    }
}

#[test]
fn sizes_have_limits() {
    let parse = |compressed, uncompressed, check_id| {
        let sizes = BlockSizes {
            compressed,
            uncompressed,
        };
        parse_block_header(&header(&[LZMA2], Some(sizes)), check_id)
    };
    let result = parse(1, 0, 1).unwrap();
    assert_eq!(result.compressed_size, Some(1));
    assert_eq!(result.uncompressed_size, Some(0));
    assert_eq!(parse(0, 0, 1), Err(Error::Data));

    for (check_id, check_size) in [(0, 0), (1, 4), (6, 8), (9, 16), (10, 32), (15, 64)] {
        // The header has 28 bytes with two sizes of nine bytes.
        let largest = (1 << 63) - 4 - 28 - check_size;
        let result = parse(largest, MAX_SIZE, check_id).unwrap();
        assert_eq!(result.size, 28);
        assert_eq!(result.compressed_size, Some(largest));
        assert_eq!(result.uncompressed_size, Some(MAX_SIZE));
        assert_eq!(parse(largest + 1, MAX_SIZE, check_id), Err(Error::Data));
    }
}

#[test]
fn a_header_is_found_at_the_start_of_a_block() {
    let header = header(&[X86, LZMA2], None);
    let expected = parse_block_header(&header, 4);
    let block = [&header[..], &[1; 100]].concat();
    assert_eq!(BlockHeader::parse(&header, 4), expected);
    assert_eq!(BlockHeader::parse(&block, 4), expected);
    assert_eq!(BlockHeader::parse(&block, 16), Err(Error::Param));
    for bytes in [&[][..], &[0; 100], &header[..header.len() - 1]] {
        assert_eq!(BlockHeader::parse(bytes, 4), Err(Error::Data));
    }
}

#[test]
fn the_header_is_compared_with_the_index() {
    for (check_id, check_size) in [(0, 0), (1, 4), (10, 32), (15, 64)] {
        let parse = |sizes| {
            let header = BlockHeader::parse(&header(&[LZMA2], sizes), check_id).unwrap();
            (header.header_size() + check_size, header)
        };
        let (other_size, header) = parse(None);
        assert_eq!(header.compressed_size_for(other_size + 1), Ok(1));
        let largest = MAX_UNPADDED_SIZE - other_size;
        let result = header.compressed_size_for(MAX_UNPADDED_SIZE);
        assert_eq!(result, Ok(largest));
        for size in [
            0,
            other_size - 1,
            other_size,
            MAX_UNPADDED_SIZE + 1,
            u64::MAX,
        ] {
            assert_eq!(header.compressed_size_for(size), Err(Error::Data));
        }

        let sizes = BlockSizes {
            compressed: 300,
            uncompressed: 1,
        };
        let (other_size, header) = parse(Some(sizes));
        assert_eq!(header.compressed_size_for(other_size + 300), Ok(300));
        for size in [299, 301] {
            let result = header.compressed_size_for(other_size + size);
            assert_eq!(result, Err(Error::Data));
        }
    }
}
