//! Headers, checks, index and footer of the `.xz` format.

use crate::checksum::{Crc32, Crc64, Sha256};
use crate::error::{Error, Result};
use crate::stream::OutputQueue;

use super::Check;

const HEADER_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];
const FOOTER_MAGIC: [u8; 2] = *b"YZ";
const STREAM_HEADER_SIZE: u64 = 12;
const STREAM_FOOTER_SIZE: u64 = 12;

/// Largest value of a variable-length integer. The format has the same limit for the size of a stream
/// and for the uncompressed size of its data.
const MAX_SIZE: u64 = (1 << 63) - 1;

/// Largest number of bytes in a variable-length integer.
const MAX_INTEGER_LEN: usize = 9;

/// Largest index size that fits in the footer.
const MAX_INDEX_SIZE: u64 = 1 << 34;

/// Largest size of a block header.
pub(crate) const MAX_BLOCK_HEADER_SIZE: usize = 1024;

/// Appends a variable-length integer.
fn push_integer(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

/// Returns the number of zero bytes after `size` bytes of data.
pub(crate) fn padding_size(size: u64) -> usize {
    (size.wrapping_neg() % 4) as usize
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

/// The list of finished blocks.
pub(crate) struct Index {
    /// Encoded sizes of the blocks, as they go to the output.
    records: Vec<u8>,
    block_count: u64,
    /// Size of all blocks with their padding.
    blocks_size: u64,
    uncompressed_size: u64,
    /// Makes every new record fail as if there was no memory.
    #[cfg(test)]
    pub(crate) fails: bool,
}

impl Index {
    pub(crate) fn new() -> Self {
        Self {
            records: Vec::new(),
            block_count: 0,
            blocks_size: 0,
            uncompressed_size: 0,
            #[cfg(test)]
            fails: false,
        }
    }

    /// Returns the number of input bytes that the stream can still take after the finished blocks.
    pub(crate) fn uncompressed_left(&self) -> u64 {
        MAX_SIZE - self.uncompressed_size
    }

    /// Adds a block. `unpadded_size` is its size from the header to the check, without the padding.
    pub(crate) fn push(&mut self, unpadded_size: u64, uncompressed_size: u64) -> Result<()> {
        let blocks_size = unpadded_size
            .checked_next_multiple_of(4)
            .and_then(|size| self.blocks_size.checked_add(size))
            .ok_or(Error::SizeOverflow)?;
        if uncompressed_size > self.uncompressed_left() {
            return Err(Error::SizeOverflow);
        }

        self.reserve(2 * MAX_INTEGER_LEN)?;
        push_integer(&mut self.records, unpadded_size);
        push_integer(&mut self.records, uncompressed_size);
        self.add(1, blocks_size, uncompressed_size)
    }

    /// Adds all blocks of `other` after the ones that are there.
    pub(crate) fn append(&mut self, other: &Self) -> Result<()> {
        let blocks_size = self
            .blocks_size
            .checked_add(other.blocks_size)
            .ok_or(Error::SizeOverflow)?;
        if other.uncompressed_size > self.uncompressed_left() {
            return Err(Error::SizeOverflow);
        }

        self.reserve(other.records.len())?;
        self.records.extend_from_slice(&other.records);
        self.add(other.block_count, blocks_size, other.uncompressed_size)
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

    /// Counts blocks whose records are in the list. `blocks_size` is the new size of all blocks.
    fn add(&mut self, block_count: u64, blocks_size: u64, uncompressed_size: u64) -> Result<()> {
        self.block_count += block_count;
        self.blocks_size = blocks_size;
        self.uncompressed_size += uncompressed_size;

        let start_size = self.start().len() as u64;
        check_stream_size(blocks_size, start_size + self.records.len() as u64)
    }

    /// Returns the bytes before the records.
    fn start(&self) -> Vec<u8> {
        let mut start = vec![0];
        push_integer(&mut start, self.block_count);
        start
    }

    /// Writes the index and the stream footer.
    pub(crate) fn write(&self, check: Check, output: &mut OutputQueue) -> Result<()> {
        let start = self.start();
        let size = start.len() as u64 + self.records.len() as u64;
        let padding = &[0; 3][..padding_size(size)];
        let mut crc = Crc32::new();
        for part in [&start, &self.records, padding] {
            crc.update(part);
            output.push(part)?;
        }
        output.push(&crc.finish().to_le_bytes())?;

        // The footer has the size of the index with its CRC32 in units of four bytes, minus one.
        let backward_size = u32::try_from(size.div_ceil(4)).map_err(|_| Error::SizeOverflow)?;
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
    let max_blocks_size = MAX_SIZE - STREAM_HEADER_SIZE - STREAM_FOOTER_SIZE;
    if index_size > MAX_INDEX_SIZE || blocks_size > max_blocks_size - index_size {
        return Err(Error::SizeOverflow);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_stream_size, push_integer, Index, MAX_INDEX_SIZE, MAX_SIZE};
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

        for unpadded_size in [MAX_SIZE, u64::MAX] {
            let result = Index::new().push(unpadded_size, 1);
            assert_eq!(result, Err(Error::SizeOverflow));
        }
    }
}
