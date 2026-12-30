//! Parsers of the headers and the footer of the `.xz` format.
//!
//! The bytes come from untrusted files. Every parser gets a complete field.

use std::mem;

use crate::error::{Error, Result};
use crate::{Filter, Lzma2Property};

use super::container::{
    check_size, FOOTER_MAGIC, HEADER_MAGIC, LZMA2_ID, MAX_CHECK_ID, MAX_SIZE, STREAM_HEADER_SIZE,
};

/// Largest size of a block without its padding, so that the padded size is still a valid integer.
pub(super) const MAX_UNPADDED_SIZE: u64 = MAX_SIZE & !3;

/// IDs from here on are reserved and never appear in a file.
const FIRST_RESERVED_FILTER_ID: u64 = 1 << 62;

/// A variable-length integer that is read byte by byte.
#[derive(Default)]
pub(super) struct IntegerReader {
    value: u64,
    /// Number of bits in `value`.
    len: u32,
}

impl IntegerReader {
    /// Adds a byte and returns the integer if this was the last one. The reader is empty again then.
    pub(super) fn push(&mut self, byte: u8) -> Result<Option<u64>> {
        self.value |= u64::from(byte & 0x7f) << self.len;
        self.len += 7;
        if byte & 0x80 != 0 {
            // A tenth byte would not fit in 63 bits.
            return if self.len < 63 {
                Ok(None)
            } else {
                Err(Error::Data)
            };
        }
        if byte == 0 && self.len > 7 {
            // The integer would be shorter without this byte.
            return Err(Error::Data);
        }
        Ok(Some(mem::take(self).value))
    }
}

/// Reads the fields of a block header one after the other.
struct FieldReader<'a>(&'a [u8]);

impl<'a> FieldReader<'a> {
    fn integer(&mut self) -> Result<u64> {
        let mut reader = IntegerReader::default();
        while let Some((&byte, rest)) = self.0.split_first() {
            self.0 = rest;
            if let Some(value) = reader.push(byte)? {
                return Ok(value);
            }
        }
        Err(Error::Data)
    }

    fn bytes(&mut self, len: u64) -> Result<&'a [u8]> {
        let len = usize::try_from(len).map_err(|_| Error::Data)?;
        let (bytes, rest) = self.0.split_at_checked(len).ok_or(Error::Data)?;
        self.0 = rest;
        Ok(bytes)
    }
}

fn check_crc(bytes: &[u8], stored: &[u8]) -> Result<()> {
    if stored != crate::crc32(bytes).to_le_bytes() {
        return Err(Error::Data);
    }
    Ok(())
}

/// The stream flags, which are the same in the header and the footer of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFlags {
    pub(super) check_id: u8,
}

impl StreamFlags {
    /// Parses a stream header.
    ///
    /// # Errors
    ///
    /// - [`Error::NoArchive`] if the magic bytes are wrong
    /// - [`Error::Data`] if the CRC32 is wrong
    /// - [`Error::Unsupported`] if the flags have a bit that the format does not define
    pub fn parse_header(header: &[u8; STREAM_HEADER_SIZE]) -> Result<Self> {
        let &[ref magic @ .., f0, f1, c0, c1, c2, c3] = header;
        if *magic != HEADER_MAGIC {
            return Err(Error::NoArchive);
        }
        check_crc(&[f0, f1], &[c0, c1, c2, c3])?;
        Self::parse([f0, f1])
    }

    /// Returns the check ID, from 0 to 15. See [`Check::from_id`](super::Check::from_id).
    pub fn check_id(self) -> u8 {
        self.check_id
    }

    fn parse(flags: [u8; 2]) -> Result<Self> {
        match flags {
            [0, check_id @ 0..=15] => Ok(Self { check_id }),
            _ => Err(Error::Unsupported),
        }
    }
}

/// The footer of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFooter {
    pub(super) flags: StreamFlags,
    pub(super) index_size: u64,
}

impl StreamFooter {
    /// Parses a stream footer.
    ///
    /// # Errors
    ///
    /// - [`Error::Data`] if the magic bytes or the CRC32 are wrong
    /// - [`Error::Unsupported`] if the flags have a bit that the format does not define
    pub fn parse(footer: &[u8; STREAM_HEADER_SIZE]) -> Result<Self> {
        let &[c0, c1, c2, c3, s0, s1, s2, s3, f0, f1, ref magic @ ..] = footer;
        if *magic != FOOTER_MAGIC {
            return Err(Error::Data);
        }
        check_crc(&[s0, s1, s2, s3, f0, f1], &[c0, c1, c2, c3])?;
        Ok(Self {
            flags: StreamFlags::parse([f0, f1])?,
            index_size: (u64::from(u32::from_le_bytes([s0, s1, s2, s3])) + 1) * 4,
        })
    }

    /// Returns the flags, which must be the same as in the stream header.
    pub fn flags(&self) -> StreamFlags {
        self.flags
    }

    /// Returns the size of the index before the footer, with its padding and CRC32. The format calls
    /// it the backward size.
    pub fn index_size(&self) -> u64 {
        self.index_size
    }
}

/// Returns the size of the block header that starts with `first`, or `None` if the byte starts the
/// index.
pub(super) fn block_header_size(first: u8) -> Option<usize> {
    (first != 0).then_some((usize::from(first) + 1) * 4)
}

/// Everything that a block header says about the block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockHeader {
    /// Size of the header itself.
    pub(super) size: u64,
    pub(super) check_id: u8,
    pub(super) compressed_size: Option<u64>,
    pub(super) uncompressed_size: Option<u64>,
    /// The filters before LZMA2, in the order in which the encoder has applied them.
    pub(super) filters: Vec<Filter>,
    /// The property byte of LZMA2, which is always the last filter.
    pub(super) property: Lzma2Property,
    pub(super) dict_size: u32,
}

impl BlockHeader {
    /// Parses the block header at the start of `bytes`. Other data may follow after it.
    ///
    /// A header has at most [`MAX_BLOCK_HEADER_SIZE`](super::MAX_BLOCK_HEADER_SIZE) bytes.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The start of the block with the whole header.
    /// * `check_id` - The check ID of the stream.
    ///
    /// # Errors
    ///
    /// - [`Error::Data`] if the header is damaged or does not end in `bytes`, or if this is not a block
    /// - [`Error::Unsupported`] if it uses an option or a filter that is not known, or a filter that the
    ///   selected SDK version does not have
    /// - [`Error::Param`] if `check_id` is more than 15
    pub fn parse(bytes: &[u8], check_id: u8) -> Result<Self> {
        if check_id > MAX_CHECK_ID {
            return Err(Error::Param);
        }
        let header = bytes
            .first()
            .and_then(|first| block_header_size(*first))
            .and_then(|size| bytes.get(..size))
            .ok_or(Error::Data)?;
        parse_block_header(header, check_id)
    }

    /// Returns the size of the header in bytes.
    pub fn header_size(&self) -> u64 {
        self.size
    }

    /// Returns the size of the compressed data if the header has it.
    pub fn compressed_size(&self) -> Option<u64> {
        self.compressed_size
    }

    /// Returns the size of the uncompressed data if the header has it.
    pub fn uncompressed_size(&self) -> Option<u64> {
        self.uncompressed_size
    }

    /// Returns the filters before `LZMA2`, in the order in which the encoder has applied them.
    pub fn filters(&self) -> &[Filter] {
        &self.filters
    }

    /// Returns the property byte of `LZMA2`, which is always the last filter.
    pub fn lzma2_property(&self) -> Lzma2Property {
        self.property
    }

    /// Returns the dictionary size in bytes.
    pub fn dict_size(&self) -> u32 {
        self.dict_size
    }

    /// Returns the memory limit in bytes that a [`Decoder`](super::Decoder) needs for this block.
    pub fn memory_usage(&self) -> u64 {
        super::decoder::required_memory(self)
    }

    /// Returns the size of the compressed data of a block that has `unpadded_size` bytes in the index.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Data`] if a block with this header cannot have this size.
    pub fn compressed_size_for(&self, unpadded_size: u64) -> Result<u64> {
        let compressed_size = unpadded_size
            .checked_sub(self.size + check_size(self.check_id) as u64)
            .filter(|size| *size != 0 && unpadded_size <= MAX_UNPADDED_SIZE)
            .ok_or(Error::Data)?;
        if self
            .compressed_size
            .is_some_and(|size| size != compressed_size)
        {
            return Err(Error::Data);
        }
        Ok(compressed_size)
    }
}

/// Parses a block header of a stream with the check `check_id`.
///
/// `header` must have the size that [`block_header_size`] returns. The error is [`Error::Unsupported`]
/// for anything that a later version of the format may define, and for a filter that the selected SDK
/// version does not have.
pub(super) fn parse_block_header(header: &[u8], check_id: u8) -> Result<BlockHeader> {
    let (fields, crc) = header.split_last_chunk::<4>().ok_or(Error::Data)?;
    check_crc(fields, crc)?;
    let &[_, flags, ref fields @ ..] = fields else {
        return Err(Error::Data);
    };
    if flags & 0x3c != 0 {
        return Err(Error::Unsupported);
    }
    let mut fields = FieldReader(fields);

    let size = header.len() as u64;
    let compressed_size = if flags & 0x40 != 0 {
        let compressed_size = fields.integer()?;
        if compressed_size == 0 || compressed_size > max_compressed_size(size, check_id) {
            return Err(Error::Data);
        }
        Some(compressed_size)
    } else {
        None
    };
    let uncompressed_size = if flags & 0x80 != 0 {
        Some(fields.integer()?)
    } else {
        None
    };

    let mut filters = Vec::new();
    // The dictionary size is known only if the last filter is LZMA2.
    let mut lzma2 = None;
    let mut is_lzma2_before_last = false;
    for _ in 0..=flags & 3 {
        let id = fields.integer()?;
        if id >= FIRST_RESERVED_FILTER_ID {
            return Err(Error::Data);
        }
        let properties_size = fields.integer()?;
        let properties = fields.bytes(properties_size)?;
        is_lzma2_before_last |= lzma2.is_some();
        if id == LZMA2_ID {
            lzma2 = Some(parse_lzma2_properties(properties)?);
        } else {
            filters.try_reserve(1).map_err(|_| Error::Mem)?;
            filters.push(Filter::from_properties(id, properties)?);
        }
    }
    if fields.0.iter().any(|byte| *byte != 0) {
        return Err(Error::Unsupported);
    }

    let (property, dict_size) = lzma2
        .filter(|_| !is_lzma2_before_last)
        .ok_or(Error::Unsupported)?;
    for filter in &filters {
        filter.check().map_err(|_| Error::Unsupported)?;
    }
    Ok(BlockHeader {
        size,
        check_id,
        compressed_size,
        uncompressed_size,
        filters,
        property,
        dict_size,
    })
}

/// Returns the largest size of the compressed data in a block with a header of `header_size` bytes.
pub(super) fn max_compressed_size(header_size: u64, check_id: u8) -> u64 {
    MAX_UNPADDED_SIZE - header_size - check_size(check_id) as u64
}

fn parse_lzma2_properties(properties: &[u8]) -> Result<(Lzma2Property, u32)> {
    let &[property] = properties else {
        return Err(Error::Unsupported);
    };
    let property = Lzma2Property::new(property);
    let dict_size = property.dict_size().ok_or(Error::Unsupported)?;
    Ok((property, dict_size))
}

/// Collects a field that may arrive in pieces.
pub(super) struct FieldBuffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FieldBuffer<N> {
    pub(super) fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
    }

    /// Moves bytes from `input` until there are `size` of them, which must be at most `N`. Returns them
    /// if they are complete, and starts a new field with the next call.
    pub(super) fn fill(&mut self, input: &mut &[u8], size: usize) -> Option<&[u8]> {
        let count = size.saturating_sub(self.len).min(input.len());
        let (taken, rest) = input.split_at(count);
        for (slot, byte) in self.bytes.iter_mut().skip(self.len).zip(taken) {
            *slot = *byte;
        }
        *input = rest;
        self.len += count;
        if self.len < size {
            return None;
        }
        self.len = 0;
        self.bytes.get(..size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xz::container::{block_header, BlockSizes, FilterFlags};
    use crate::BranchFilter;

    const LZMA2: (u64, &[u8]) = (LZMA2_ID, &[8]);
    const X86: (u64, &[u8]) = (4, &[]);

    fn header(filters: &[(u64, &[u8])], sizes: Option<BlockSizes>) -> Vec<u8> {
        let mut flags = FilterFlags::new();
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

    #[test]
    fn fields_are_collected_from_pieces() {
        let bytes: Vec<u8> = (0..12).collect();
        for piece_len in 1..=12 {
            let mut buffer = FieldBuffer::<12>::new();
            for _ in 0..2 {
                let mut taken = 0;
                loop {
                    let mut input = &bytes[taken..bytes.len().min(taken + piece_len)];
                    let len = input.len();
                    let field = buffer.fill(&mut input, 10).map(<[u8]>::to_vec);
                    taken += len - input.len();
                    if let Some(field) = field {
                        assert_eq!(field, bytes[..10]);
                        break;
                    }
                }
                assert_eq!(taken, 10);
            }
        }
    }
}
