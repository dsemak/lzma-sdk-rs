//! The index of a stream that is being written.

use crate::checksum::Crc32;
use crate::error::{Error, Result};
use crate::sdk::OutputQueue;
use crate::xz::format::{padding_size, push_integer, MAX_SIZE};
use crate::xz::header::write_stream_footer;
use crate::xz::Check;

use super::totals::BlockTotals;

/// Largest number of bytes in a variable-length integer.
const MAX_INTEGER_LEN: usize = 9;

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
        write_stream_footer(check, self.totals.index_field_size(), output)
    }
}

#[cfg(test)]
mod tests {
    use super::{Index, MAX_SIZE};
    use crate::sdk::OutputQueue;
    use crate::xz::Check;
    use crate::Error;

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
