//! Stream headers, block headers and stream footers of the `.xz` format.
//!
//! The bytes to parse come from untrusted files. Every parser gets a complete field.

#[cfg(test)]
mod tests;

use crate::check::{check_size, MAX_CHECK_ID};
use crate::error::{Error, Result};
use crate::sdk::OutputQueue;
use crate::{BranchFilter, Filter, Lzma2Property};

use super::format::{
    push_integer, IntegerReader, MAX_BLOCK_HEADER_SIZE, MAX_UNPADDED_SIZE, STREAM_HEADER_SIZE,
};
use super::Check;

const HEADER_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];
const FOOTER_MAGIC: [u8; 2] = *b"YZ";

/// Filter ID of LZMA2.
const LZMA2_ID: u64 = 0x21;

/// IDs from here on are reserved and never appear in a file.
const FIRST_RESERVED_FILTER_ID: u64 = 1 << 62;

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
        super::reader::required_memory(self)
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
            filters.push(parse_filter(id, properties)?);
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

/// Reads a filter of the `.xz` format. The caller must still use [`Filter::check`].
///
/// Fails with [`Error::Unsupported`] if the ID is not known or the properties have a wrong size.
fn parse_filter(id: u64, properties: &[u8]) -> Result<Filter> {
    let filter = match id {
        3 => {
            let &[distance] = properties else {
                return Err(Error::Unsupported);
            };
            let distance = u32::from(distance) + 1;
            return Ok(Filter::Delta { distance });
        }
        4 => BranchFilter::X86,
        5 => BranchFilter::PowerPc,
        6 => BranchFilter::Ia64,
        7 => BranchFilter::Arm,
        8 => BranchFilter::ArmThumb,
        9 => BranchFilter::Sparc,
        10 => BranchFilter::Arm64,
        11 => BranchFilter::RiscV,
        _ => return Err(Error::Unsupported),
    };
    let start_offset = match *properties {
        [] => 0,
        [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
        _ => return Err(Error::Unsupported),
    };
    Ok(Filter::Branch {
        filter,
        start_offset,
    })
}

fn stream_flags(check: Check) -> [u8; 2] {
    [0, check.id()]
}

pub(super) fn stream_header(check: Check) -> Vec<u8> {
    let flags = stream_flags(check);
    let crc = crate::crc32(&flags).to_le_bytes();
    [&HEADER_MAGIC[..], &flags, &crc].concat()
}

/// Writes the footer of a stream whose index has `index_size` bytes with its padding and CRC32.
pub(super) fn write_stream_footer(
    check: Check,
    index_size: u64,
    output: &mut OutputQueue,
) -> Result<()> {
    // The footer has the size of the index in units of four bytes, minus one.
    let backward_size = u32::try_from(index_size / 4 - 1).map_err(|_| Error::SizeOverflow)?;
    let mut fields = backward_size.to_le_bytes().to_vec();
    fields.extend_from_slice(&stream_flags(check));
    output.push(&crate::crc32(&fields).to_le_bytes())?;
    output.push(&fields)?;
    output.push(&FOOTER_MAGIC)
}

/// The list of filters in a block header.
pub(super) struct FilterFlags {
    count: u8,
    bytes: Vec<u8>,
}

impl FilterFlags {
    /// Returns the filters of a block header, with LZMA2 as the last one.
    pub(super) fn new(filters: &[Filter], property: Lzma2Property) -> Self {
        let mut flags = Self::empty();
        for filter in filters {
            flags.push(filter_id(*filter).into(), &filter_properties(*filter));
        }
        flags.push(LZMA2_ID, &[property.raw()]);
        flags
    }

    fn empty() -> Self {
        Self {
            count: 0,
            bytes: Vec::new(),
        }
    }

    /// Adds a filter. The format allows up to four, and the last one must be LZMA2.
    fn push(&mut self, id: u64, props: &[u8]) {
        self.count += 1;
        push_integer(&mut self.bytes, id);
        push_integer(&mut self.bytes, props.len() as u64);
        self.bytes.extend_from_slice(props);
    }
}

/// Compressed and uncompressed size of a block.
#[derive(Clone, Copy)]
pub(super) struct BlockSizes {
    pub(super) compressed: u64,
    pub(super) uncompressed: u64,
}

/// Returns a block header, with the sizes if they are given.
pub(super) fn block_header(filters: &FilterFlags, sizes: Option<BlockSizes>) -> Vec<u8> {
    let mut header = vec![0, filters.count - 1];
    if let Some(sizes) = sizes {
        header[1] |= 0xc0;
        push_integer(&mut header, sizes.compressed);
        push_integer(&mut header, sizes.uncompressed);
    }
    header.extend_from_slice(&filters.bytes);
    header.resize(header.len().next_multiple_of(4), 0);
    header[0] = (header.len() / 4) as u8;
    header.extend_from_slice(&crate::crc32(&header).to_le_bytes());
    debug_assert!(header.len() <= MAX_BLOCK_HEADER_SIZE);
    header
}

/// Returns the filter ID of the `.xz` format.
pub(super) fn filter_id(filter: Filter) -> u8 {
    match filter {
        Filter::Delta { .. } => 3,
        Filter::Branch { filter, .. } => match filter {
            BranchFilter::X86 => 4,
            BranchFilter::PowerPc => 5,
            BranchFilter::Ia64 => 6,
            BranchFilter::Arm => 7,
            BranchFilter::ArmThumb => 8,
            BranchFilter::Sparc => 9,
            BranchFilter::Arm64 => 10,
            BranchFilter::RiscV => 11,
        },
    }
}

/// Returns the filter properties of the `.xz` format. The filter must be valid.
pub(super) fn filter_properties(filter: Filter) -> Vec<u8> {
    match filter {
        Filter::Delta { distance } => vec![(distance - 1) as u8],
        Filter::Branch {
            start_offset: 0, ..
        } => Vec::new(),
        Filter::Branch { start_offset, .. } => start_offset.to_le_bytes().to_vec(),
    }
}
