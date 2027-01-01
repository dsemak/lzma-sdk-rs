//! Headers, checks, index and footer of the `.xz` format.

use crate::checksum::{Crc32, Crc64, Sha256};
use crate::error::{Error, Result};
use crate::stream::OutputQueue;

use super::Check;

pub(super) const HEADER_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];
pub(super) const FOOTER_MAGIC: [u8; 2] = *b"YZ";

/// Size of a stream header, and also of a stream footer.
pub const STREAM_HEADER_SIZE: usize = 12;

/// Largest check ID that fits in the stream flags.
pub(super) const MAX_CHECK_ID: u8 = 15;

/// Filter ID of LZMA2.
pub(super) const LZMA2_ID: u64 = 0x21;

/// Largest value of a variable-length integer. The format has the same limit for the size of a stream
/// and for the uncompressed size of its data.
pub(super) const MAX_SIZE: u64 = (1 << 63) - 1;

/// Largest number of bytes in a variable-length integer.
const MAX_INTEGER_LEN: usize = 9;

/// Largest index size that fits in the footer.
pub(super) const MAX_INDEX_SIZE: u64 = 1 << 34;

/// Largest size of a block header.
pub const MAX_BLOCK_HEADER_SIZE: usize = 1024;

/// Returns the size of a variable-length integer.
pub(super) fn integer_len(value: u64) -> u64 {
    u64::from((value | 1).ilog2() / 7 + 1)
}

/// Appends a variable-length integer.
fn push_integer(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

/// Returns the size of the check with the number `id` in the stream flags. Reserved checks also have a
/// fixed size.
pub(super) fn check_size(id: u8) -> usize {
    match id {
        0 => 0,
        1..=3 => 4,
        4..=6 => 8,
        7..=9 => 16,
        10..=12 => 32,
        _ => 64,
    }
}

/// Returns the number of zero bytes after `size` bytes of data.
pub(crate) fn padding_size(size: u64) -> usize {
    (size.wrapping_neg() % 4) as usize
}

/// Takes up to `left` bytes of padding from `input` and returns their number. A wrong byte is taken
/// too, so that the position of the error does not depend on the size of the input.
pub(super) fn take_padding(input: &mut &[u8], left: usize) -> Result<usize> {
    let (padding, rest) = input.split_at(input.len().min(left));
    if let Some(wrong) = padding.iter().position(|byte| *byte != 0) {
        *input = &input[wrong + 1..];
        return Err(Error::Data);
    }
    *input = rest;
    Ok(padding.len())
}

fn stream_flags(check: Check) -> [u8; 2] {
    [0, check.id()]
}

pub(crate) fn stream_header(check: Check) -> Vec<u8> {
    let flags = stream_flags(check);
    let crc = crate::crc32(&flags).to_le_bytes();
    [&HEADER_MAGIC[..], &flags, &crc].concat()
}

/// The list of filters in a block header.
pub(crate) struct FilterFlags {
    count: u8,
    bytes: Vec<u8>,
}

impl FilterFlags {
    pub(crate) fn new() -> Self {
        Self {
            count: 0,
            bytes: Vec::new(),
        }
    }

    /// Adds a filter. The format allows up to four, and the last one must be LZMA2.
    pub(crate) fn push(&mut self, id: u64, props: &[u8]) {
        self.count += 1;
        push_integer(&mut self.bytes, id);
        push_integer(&mut self.bytes, props.len() as u64);
        self.bytes.extend_from_slice(props);
    }
}

/// Compressed and uncompressed size of a block.
#[derive(Clone, Copy)]
pub(crate) struct BlockSizes {
    pub(crate) compressed: u64,
    pub(crate) uncompressed: u64,
}

/// Returns a block header, with the sizes if they are given.
pub(crate) fn block_header(filters: &FilterFlags, sizes: Option<BlockSizes>) -> Vec<u8> {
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

/// Computes the check of a block.
pub(crate) enum BlockCheck {
    None,
    Crc32(Crc32),
    Crc64(Crc64),
    Sha256(Sha256),
}

impl BlockCheck {
    pub(crate) fn new(check: Check) -> Self {
        match check {
            Check::None => Self::None,
            Check::Crc32 => Self::Crc32(Crc32::new()),
            Check::Crc64 => Self::Crc64(Crc64::new()),
            Check::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Self::None => {}
            Self::Crc32(hasher) => hasher.update(data),
            Self::Crc64(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
        }
    }

    /// Whether `stored` is the check of the data. [`Self::None`] accepts everything.
    pub(super) fn matches(self, stored: &[u8]) -> bool {
        match self {
            Self::None => true,
            Self::Crc32(hasher) => stored == hasher.finish().to_le_bytes(),
            Self::Crc64(hasher) => stored == hasher.finish().to_le_bytes(),
            Self::Sha256(hasher) => stored == hasher.finish(),
        }
    }

    /// Writes the check and returns its size.
    pub(crate) fn write(self, output: &mut OutputQueue) -> Result<u64> {
        match self {
            Self::None => Ok(0),
            Self::Crc32(hasher) => push_check(output, &hasher.finish().to_le_bytes()),
            Self::Crc64(hasher) => push_check(output, &hasher.finish().to_le_bytes()),
            Self::Sha256(hasher) => push_check(output, &hasher.finish()),
        }
    }
}

fn push_check(output: &mut OutputQueue, check: &[u8]) -> Result<u64> {
    output.push(check)?;
    Ok(check.len() as u64)
}

/// Number and sizes of the blocks in an index.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BlockTotals {
    pub(super) count: u64,
    /// Size of all blocks with their padding.
    pub(super) blocks_size: u64,
    pub(super) uncompressed_size: u64,
    /// Encoded size of the records.
    pub(super) records_size: u64,
}

impl BlockTotals {
    /// Returns the totals of one block. `unpadded_size` is its size from the header to the check,
    /// without the padding.
    pub(super) fn of_block(unpadded_size: u64, uncompressed_size: u64) -> Result<Self> {
        let blocks_size = unpadded_size
            .checked_next_multiple_of(4)
            .ok_or(Error::SizeOverflow)?;
        Ok(Self {
            count: 1,
            blocks_size,
            uncompressed_size,
            records_size: integer_len(unpadded_size) + integer_len(uncompressed_size),
        })
    }

    /// Adds `other` and checks the limits of the format. After an error nothing has changed.
    pub(super) fn add(&mut self, other: &Self) -> Result<()> {
        let blocks_size = self.blocks_size.checked_add(other.blocks_size);
        let sum = Self {
            count: self.count + other.count,
            blocks_size: blocks_size.ok_or(Error::SizeOverflow)?,
            uncompressed_size: self
                .uncompressed_size
                .saturating_add(other.uncompressed_size),
            records_size: self.records_size + other.records_size,
        };
        if sum.uncompressed_size > MAX_SIZE {
            return Err(Error::SizeOverflow);
        }
        check_stream_size(sum.blocks_size, sum.index_size())?;
        *self = sum;
        Ok(())
    }

    /// Returns the size of the index without padding and CRC32.
    fn index_size(&self) -> u64 {
        1 + integer_len(self.count) + self.records_size
    }

    /// Returns the size of the index with padding and CRC32.
    pub(super) fn index_field_size(&self) -> u64 {
        self.index_size().next_multiple_of(4) + 4
    }

    /// Returns the size of the stream from its header to its footer.
    pub(super) fn stream_size(&self) -> u64 {
        2 * STREAM_HEADER_SIZE as u64 + self.blocks_size + self.index_field_size()
    }
}

/// The list of finished blocks.
pub(crate) struct Index {
    /// Encoded sizes of the blocks, as they go to the output.
    records: Vec<u8>,
    totals: BlockTotals,
    /// Makes every new record fail as if there was no memory.
    #[cfg(test)]
    pub(crate) fails: bool,
}

impl Index {
    pub(crate) fn new() -> Self {
        Self {
            records: Vec::new(),
            totals: BlockTotals::default(),
            #[cfg(test)]
            fails: false,
        }
    }

    /// Returns the number of input bytes that the stream can still take after the finished blocks.
    pub(crate) fn uncompressed_left(&self) -> u64 {
        MAX_SIZE - self.totals.uncompressed_size
    }

    /// Adds a block. `unpadded_size` is its size from the header to the check, without the padding.
    pub(crate) fn push(&mut self, unpadded_size: u64, uncompressed_size: u64) -> Result<()> {
        let block = BlockTotals::of_block(unpadded_size, uncompressed_size)?;
        self.reserve(2 * MAX_INTEGER_LEN)?;
        self.totals.add(&block)?;
        push_integer(&mut self.records, unpadded_size);
        push_integer(&mut self.records, uncompressed_size);
        Ok(())
    }

    /// Adds all blocks of `other` after the ones that are there.
    pub(crate) fn append(&mut self, other: &Self) -> Result<()> {
        self.reserve(other.records.len())?;
        self.totals.add(&other.totals)?;
        self.records.extend_from_slice(&other.records);
        Ok(())
    }

    fn reserve(&mut self, size: usize) -> Result<()> {
        let is_reserved = self.records.try_reserve(size).is_ok();
        #[cfg(test)]
        let is_reserved = is_reserved && !self.fails;
        if !is_reserved {
            return Err(Error::Mem);
        }
        Ok(())
    }

    /// Returns the bytes before the records.
    fn start(&self) -> Vec<u8> {
        let mut start = vec![0];
        push_integer(&mut start, self.totals.count);
        start
    }

    /// Writes the index with its padding and CRC32, without the stream footer.
    pub(super) fn write_field(&self, output: &mut OutputQueue) -> Result<()> {
        let start = self.start();
        let size = start.len() as u64 + self.records.len() as u64;
        let padding = &[0; 3][..padding_size(size)];
        let mut crc = Crc32::new();
        for part in [&start, &self.records, padding] {
            crc.update(part);
            output.push(part)?;
        }
        output.push(&crc.finish().to_le_bytes())
    }

    /// Writes the index and the stream footer.
    pub(crate) fn write(&self, check: Check, output: &mut OutputQueue) -> Result<()> {
        self.write_field(output)?;

        // The footer has the size of the index in units of four bytes, minus one.
        let backward_size = u32::try_from(self.totals.index_field_size() / 4 - 1)
            .map_err(|_| Error::SizeOverflow)?;
        let mut fields = backward_size.to_le_bytes().to_vec();
        fields.extend_from_slice(&stream_flags(check));
        output.push(&crate::crc32(&fields).to_le_bytes())?;
        output.push(&fields)?;
        output.push(&FOOTER_MAGIC)
    }
}

/// Checks the limits of the format. `index_size` is the size of the index without padding and CRC32.
fn check_stream_size(blocks_size: u64, index_size: u64) -> Result<()> {
    let index_size = index_size.next_multiple_of(4) + 4;
    let max_blocks_size = MAX_SIZE - 2 * STREAM_HEADER_SIZE as u64;
    if index_size > MAX_INDEX_SIZE || blocks_size > max_blocks_size - index_size {
        return Err(Error::SizeOverflow);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_stream_size, integer_len, push_integer, Index, MAX_INDEX_SIZE, MAX_SIZE};
    use crate::stream::OutputQueue;
    use crate::xz::Check;
    use crate::Error;

    #[test]
    fn integers_are_encoded_as_in_the_specification() {
        for (value, expected) in [
            (0, &[0][..]),
            (0x7f, &[0x7f]),
            (0x80, &[0x80, 1]),
            (0x1234, &[0xb4, 0x24]),
            (
                MAX_SIZE,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            ),
        ] {
            let mut bytes = Vec::new();
            push_integer(&mut bytes, value);
            assert_eq!(bytes, expected);
            assert_eq!(integer_len(value), expected.len() as u64);
        }
    }

    #[test]
    fn the_stream_size_has_a_limit() {
        // 24 bytes for the header and the footer and 8 for the smallest index.
        let max_blocks_size = MAX_SIZE - 32;
        assert_eq!(check_stream_size(max_blocks_size, 2), Ok(()));
        assert_eq!(
            check_stream_size(max_blocks_size + 1, 2),
            Err(Error::SizeOverflow)
        );
    }

    #[test]
    fn the_index_size_has_a_limit() {
        assert_eq!(check_stream_size(0, MAX_INDEX_SIZE - 4), Ok(()));
        assert_eq!(
            check_stream_size(0, MAX_INDEX_SIZE - 3),
            Err(Error::SizeOverflow)
        );
    }

    #[test]
    fn appended_blocks_are_the_same_as_pushed_ones() {
        let mut pushed = Index::new();
        let mut appended = Index::new();
        for sizes in [(100, 1), (200, 1 << 40), (301, 7)] {
            pushed.push(sizes.0, sizes.1).unwrap();
            let mut block = Index::new();
            block.push(sizes.0, sizes.1).unwrap();
            appended.append(&block).unwrap();
        }
        appended.append(&Index::new()).unwrap();

        let [pushed, appended] = [pushed, appended].map(|index| {
            let mut output = OutputQueue::new();
            index.write(Check::Crc32, &mut output).unwrap();
            let mut bytes = [0; 64];
            let written = output.drain(&mut bytes);
            bytes[..written].to_vec()
        });
        assert_eq!(pushed, appended);

        let mut index = Index::new();
        index.push(100, MAX_SIZE).unwrap();
        let mut block = Index::new();
        block.push(100, 1).unwrap();
        assert_eq!(index.append(&block), Err(Error::SizeOverflow));
    }

    #[test]
    fn block_sizes_over_the_limit_are_an_error() {
        let mut index = Index::new();
        index.push(100, MAX_SIZE - 5).unwrap();
        assert_eq!(index.uncompressed_left(), 5);
        assert_eq!(index.push(100, 6), Err(Error::SizeOverflow));
        index.push(100, 5).unwrap();

        for unpadded_size in [MAX_SIZE, u64::MAX - 3, u64::MAX] {
            let result = Index::new().push(unpadded_size, 1);
            assert_eq!(result, Err(Error::SizeOverflow));
        }
    }
}
