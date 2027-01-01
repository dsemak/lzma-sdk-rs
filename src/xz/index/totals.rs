//! Totals of the blocks of a stream and the limits of the format for them.

use crate::error::{Error, Result};
use crate::xz::format::{integer_len, MAX_SIZE, STREAM_HEADER_SIZE};

/// Largest index size that fits in the footer.
pub(super) const MAX_INDEX_SIZE: u64 = 1 << 34;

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
    use super::{check_stream_size, MAX_INDEX_SIZE, MAX_SIZE};
    use crate::Error;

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
}
