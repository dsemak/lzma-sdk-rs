//! The list of all streams and blocks of a file.

use std::fmt;
use std::mem;

use crate::check::MAX_CHECK_ID;
use crate::error::{Error, Result};
use crate::sdk::OutputQueue;

use super::container::{BlockTotals, Index, MAX_SIZE, STREAM_HEADER_SIZE};
use super::index::{Record, MIN_UNPADDED_SIZE};
use super::list::ChunkedList;

/// What the index says about one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StreamInfo {
    /// Number of the stream in the file. The first one is 1.
    pub number: u64,
    /// Number of blocks in the stream.
    pub block_count: u64,
    /// Offset of the stream header in the file.
    pub compressed_offset: u64,
    /// Offset of the data of the stream in the uncompressed data of the file.
    pub uncompressed_offset: u64,
    /// Size of the stream from the header to the footer, without the padding after it.
    pub compressed_size: u64,
    /// Size of the uncompressed data.
    pub uncompressed_size: u64,
    /// Size of the padding after the stream.
    pub padding: u64,
    /// The check ID if it is known. See [`Check::from_id`](super::Check::from_id).
    pub check_id: Option<u8>,
}

/// What the index says about one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockInfo {
    /// Number of the stream in the file. The first one is 1.
    pub stream_number: u64,
    /// Number of the block in its stream. The first one is 1.
    pub number_in_stream: u64,
    /// Number of the block in the file. The first one is 1.
    pub number_in_file: u64,
    /// Offset of the block header in the file.
    pub compressed_offset: u64,
    /// Offset of the data of the block in the uncompressed data of the file.
    pub uncompressed_offset: u64,
    /// Size of the block from the header to the check, with the padding in it.
    pub total_size: u64,
    /// The same size without the padding.
    pub unpadded_size: u64,
    /// Size of the uncompressed data.
    pub uncompressed_size: u64,
}

/// Where a block ends, counted from the start of the first block of the stream.
#[derive(Clone, Copy, Default)]
struct BlockEnd {
    /// The end without the padding of the block.
    unpadded: u64,
    uncompressed: u64,
}

// The size of the index of a file with many blocks depends only on this.
const _: () = assert!(mem::size_of::<BlockEnd>() == 16);

/// A place between two streams.
#[derive(Clone, Copy, Default)]
struct Position {
    file_offset: u64,
    uncompressed_offset: u64,
    /// Number of blocks before it.
    block_count: u64,
}

impl Position {
    /// Returns the position after a stream with these blocks and its padding.
    fn after(&self, blocks: &BlockTotals, padding: u64) -> Self {
        Self {
            file_offset: self
                .file_offset
                .saturating_add(blocks.stream_size())
                .saturating_add(padding),
            uncompressed_offset: self
                .uncompressed_offset
                .saturating_add(blocks.uncompressed_size),
            block_count: self.block_count.saturating_add(blocks.count),
        }
    }

    /// Checks the limits of the format.
    fn check(&self) -> Result<()> {
        if self.file_offset > MAX_SIZE || self.uncompressed_offset > MAX_SIZE {
            return Err(Error::SizeOverflow);
        }
        Ok(())
    }
}

/// A stream in [`FileIndex`].
pub(super) struct StreamEntry {
    start: Position,
    pub(super) totals: BlockTotals,
    pub(super) padding: u64,
    pub(super) check_id: Option<u8>,
    blocks: ChunkedList<BlockEnd>,
}

impl StreamEntry {
    pub(super) fn new() -> Self {
        Self::at(Position::default())
    }

    fn at(start: Position) -> Self {
        Self {
            start,
            totals: BlockTotals::default(),
            padding: 0,
            check_id: None,
            blocks: ChunkedList::new(),
        }
    }

    fn end(&self) -> Position {
        self.start.after(&self.totals, self.padding)
    }

    /// Adds a block and checks the limits of the stream, but not those of the file. After an error
    /// nothing has changed.
    ///
    /// `expected` is the number of blocks that follow with this one, or 0 if it is not known.
    pub(super) fn add_block(&mut self, block: Record, expected: u64) -> Result<()> {
        let totals = self.totals_with(block)?;
        let end = BlockEnd {
            unpadded: self.totals.blocks_size + block.unpadded_size,
            uncompressed: totals.uncompressed_size,
        };
        self.blocks.push(end, expected)?;
        self.totals = totals;
        Ok(())
    }

    fn totals_with(&self, block: Record) -> Result<BlockTotals> {
        let mut totals = self.totals;
        let block = BlockTotals::of_block(block.unpadded_size, block.uncompressed_size)?;
        totals.add(&block)?;
        Ok(totals)
    }

    fn records(&self) -> impl Iterator<Item = Record> + '_ {
        let mut start = BlockEnd::default();
        self.blocks.iter().map(move |end| {
            let record = record_between(start, *end);
            start = *end;
            record
        })
    }

    fn info(&self, index: usize) -> StreamInfo {
        StreamInfo {
            number: index as u64 + 1,
            block_count: self.totals.count,
            compressed_offset: self.start.file_offset,
            uncompressed_offset: self.start.uncompressed_offset,
            compressed_size: self.totals.stream_size(),
            uncompressed_size: self.totals.uncompressed_size,
            padding: self.padding,
            check_id: self.check_id,
        }
    }

    /// Returns the block between two ends. `index` is its place in the stream.
    fn block_info(
        &self,
        stream_index: usize,
        index: usize,
        start: BlockEnd,
        end: BlockEnd,
    ) -> BlockInfo {
        let record = record_between(start, end);
        let number_in_stream = index as u64 + 1;
        BlockInfo {
            stream_number: stream_index as u64 + 1,
            number_in_stream,
            number_in_file: self.start.block_count + number_in_stream,
            compressed_offset: self.start.file_offset
                + STREAM_HEADER_SIZE as u64
                + padded(start.unpadded),
            uncompressed_offset: self.start.uncompressed_offset + start.uncompressed,
            total_size: padded(record.unpadded_size),
            unpadded_size: record.unpadded_size,
            uncompressed_size: record.uncompressed_size,
        }
    }
}

fn padded(size: u64) -> u64 {
    size.next_multiple_of(4)
}

fn record_between(start: BlockEnd, end: BlockEnd) -> Record {
    Record {
        unpadded_size: end.unpadded - padded(start.unpadded),
        uncompressed_size: end.uncompressed - start.uncompressed,
    }
}

/// Returns the most memory that a decoder needs for an index with these numbers.
pub(super) fn index_memory(stream_count: u64, block_count: u64) -> u64 {
    ChunkedList::<StreamEntry>::memory_usage(stream_count)
        .saturating_add(ChunkedList::<StreamEntry>::spare_memory(stream_count))
        .saturating_add(ChunkedList::<BlockEnd>::memory_usage(block_count))
}

/// The streams of an `.xz` file in their order, with the sizes of their blocks.
///
/// [`FileInfoDecoder`](super::FileInfoDecoder) and [`Self::from_reader`] read it from a file, and
/// [`IndexDecoder`](super::IndexDecoder) reads the index of one stream. A block takes 16 bytes of
/// memory.
///
/// An index can also be built from its parts. A method that returns an error leaves the index as it was.
#[derive(Default)]
pub struct FileIndex {
    streams: ChunkedList<StreamEntry>,
}

impl FileIndex {
    /// Creates an index without streams.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the index of one stream that has only been read from its index field.
    pub(super) fn from_stream(stream: StreamEntry) -> Result<Self> {
        let mut index = Self::new();
        index.streams.push(stream, 1)?;
        Ok(index)
    }

    /// Returns the index of these streams, of which the last one comes first. The file must keep the
    /// limits of the format.
    pub(super) fn from_reversed(mut streams: ChunkedList<StreamEntry>) -> Self {
        streams.reverse();
        let mut start = Position::default();
        for stream in streams.iter_mut() {
            stream.start = start;
            start = stream.end();
        }
        Self { streams }
    }

    /// Returns the number of streams.
    pub fn stream_count(&self) -> u64 {
        self.streams.len() as u64
    }

    /// Returns the number of blocks in all streams.
    pub fn block_count(&self) -> u64 {
        self.end().block_count
    }

    /// Returns the size of the file with all headers, indexes and padding.
    pub fn file_size(&self) -> u64 {
        self.end().file_offset
    }

    /// Returns the size of the uncompressed data of all streams.
    pub fn uncompressed_size(&self) -> u64 {
        self.end().uncompressed_offset
    }

    /// Returns the check IDs of all streams as a bit mask. Bit 1 stands for the ID 1, which is CRC32.
    ///
    /// A stream whose check is not known sets no bit.
    pub fn checks(&self) -> u32 {
        self.streams
            .iter()
            .filter_map(|stream| stream.check_id)
            .fold(0, |checks, id| checks | 1 << id)
    }

    /// Returns how much memory in bytes an index with this number of streams and blocks needs.
    ///
    /// Spare room for blocks that were added with [`Self::add_block`] and the overhead of the system
    /// allocator are not included.
    pub fn memory_usage(&self) -> u64 {
        index_memory(self.stream_count(), self.block_count())
    }

    /// Returns the streams in the order of the file.
    pub fn streams(&self) -> impl Iterator<Item = StreamInfo> + '_ {
        self.streams
            .iter()
            .enumerate()
            .map(|(index, stream)| stream.info(index))
    }

    /// Returns the blocks of all streams in the order of the file.
    pub fn blocks(&self) -> impl Iterator<Item = BlockInfo> + '_ {
        let streams = self.streams.iter().enumerate();
        streams.flat_map(|(stream_index, stream)| {
            let mut start = BlockEnd::default();
            let blocks = stream.blocks.iter().enumerate();
            blocks.map(move |(index, end)| {
                let info = stream.block_info(stream_index, index, start, *end);
                start = *end;
                info
            })
        })
    }

    /// Returns the stream with this number, or `None` if there is none. The first one is 1.
    pub fn stream(&self, number: u64) -> Option<StreamInfo> {
        let index = usize::try_from(number.checked_sub(1)?).ok()?;
        Some(self.streams.get(index)?.info(index))
    }

    /// Returns the block that has the byte at `uncompressed_offset` of the uncompressed data, or `None`
    /// if the data ends before it. Blocks without data are never returned.
    ///
    /// This is a binary search.
    pub fn find_block(&self, uncompressed_offset: u64) -> Option<BlockInfo> {
        if uncompressed_offset >= self.uncompressed_size() {
            return None;
        }
        // Several streams can start at the same offset. Only the last one of them has data.
        let stream_index = self
            .streams
            .partition_point(|stream| stream.start.uncompressed_offset <= uncompressed_offset)
            .checked_sub(1)?;
        let stream = self.streams.get(stream_index)?;
        let offset = uncompressed_offset - stream.start.uncompressed_offset;
        let index = stream
            .blocks
            .partition_point(|block| block.uncompressed <= offset);
        let end = stream.blocks.get(index)?;
        let previous = index.checked_sub(1);
        let start = previous.and_then(|previous| stream.blocks.get(previous));
        let start = start.copied().unwrap_or_default();
        Some(stream.block_info(stream_index, index, start, *end))
    }

    /// Adds a stream without blocks at the end. Its check is not known yet.
    ///
    /// # Errors
    ///
    /// - [`Error::SizeOverflow`] if the file would be larger than the format allows
    /// - [`Error::Mem`] if there is not enough memory
    pub fn add_stream(&mut self) -> Result<()> {
        let stream = StreamEntry::at(self.end());
        stream.end().check()?;
        self.streams.push(stream, 0)
    }

    /// Adds a block to the last stream.
    ///
    /// # Arguments
    ///
    /// * `unpadded_size` - Size of the block from the header to the check, without the padding.
    /// * `uncompressed_size` - Size of its uncompressed data.
    ///
    /// # Errors
    ///
    /// - [`Error::Param`] if there is no stream, or if `unpadded_size` is less than 5
    /// - [`Error::SizeOverflow`] if the file, its data or the index of the stream would be larger than
    ///   the format allows
    /// - [`Error::Mem`] if there is not enough memory
    pub fn add_block(&mut self, unpadded_size: u64, uncompressed_size: u64) -> Result<()> {
        let stream = self.streams.last_mut().ok_or(Error::Param)?;
        if unpadded_size < MIN_UNPADDED_SIZE {
            return Err(Error::Param);
        }
        let block = Record {
            unpadded_size,
            uncompressed_size,
        };
        let totals = stream.totals_with(block)?;
        stream.start.after(&totals, stream.padding).check()?;
        stream.add_block(block, 0)
    }

    /// Sets the size of the padding after the last stream.
    ///
    /// # Errors
    ///
    /// - [`Error::Param`] if there is no stream, or if `padding` is not a multiple of four
    /// - [`Error::SizeOverflow`] if the file would be larger than the format allows
    pub fn set_padding(&mut self, padding: u64) -> Result<()> {
        let stream = self.streams.last_mut().ok_or(Error::Param)?;
        if padding % 4 != 0 {
            return Err(Error::Param);
        }
        stream.start.after(&stream.totals, padding).check()?;
        stream.padding = padding;
        Ok(())
    }

    /// Sets the check ID of the last stream. See [`Check::id`](super::Check::id).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`] if there is no stream, or if `check_id` is more than 15.
    pub fn set_check_id(&mut self, check_id: u8) -> Result<()> {
        let stream = self.streams.last_mut().ok_or(Error::Param)?;
        if check_id > MAX_CHECK_ID {
            return Err(Error::Param);
        }
        stream.check_id = Some(check_id);
        Ok(())
    }

    /// Adds the streams of `other` at the end. The time does not depend on the number of streams that
    /// are already there, and the blocks are not copied.
    ///
    /// # Errors
    ///
    /// After an error `other` is lost.
    ///
    /// - [`Error::SizeOverflow`] if the file or its data would be larger than the format allows
    /// - [`Error::Mem`] if there is not enough memory
    pub fn append(&mut self, other: Self) -> Result<()> {
        let start = self.end();
        let added = other.end();
        let end = Position {
            file_offset: start.file_offset.saturating_add(added.file_offset),
            uncompressed_offset: start
                .uncompressed_offset
                .saturating_add(added.uncompressed_offset),
            block_count: 0,
        };
        end.check()?;

        let old_len = self.streams.len();
        for mut stream in other.streams.into_items() {
            stream.start = self.end();
            if let Err(error) = self.streams.push(stream, 0) {
                self.streams.truncate(old_len);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Returns the index field of the only stream, from its first byte to its CRC32.
    ///
    /// # Errors
    ///
    /// - [`Error::Param`] if there is not exactly one stream
    /// - [`Error::Mem`] if there is not enough memory
    pub fn to_index_field(&self) -> Result<Vec<u8>> {
        let stream = self.streams.last().ok_or(Error::Param)?;
        if self.streams.len() != 1 {
            return Err(Error::Param);
        }
        let mut index = Index::new();
        for block in stream.records() {
            index.push(block.unpadded_size, block.uncompressed_size)?;
        }
        let mut output = OutputQueue::new();
        index.write_field(&mut output)?;
        drop(index);

        let mut field = Vec::new();
        field
            .try_reserve_exact(output.len())
            .map_err(|_| Error::Mem)?;
        field.resize(output.len(), 0);
        output.drain(&mut field);
        Ok(field)
    }

    fn end(&self) -> Position {
        self.streams
            .last()
            .map(StreamEntry::end)
            .unwrap_or_default()
    }
}

impl fmt::Debug for FileIndex {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileIndex")
            .field("stream_count", &self.stream_count())
            .field("block_count", &self.block_count())
            .field("file_size", &self.file_size())
            .field("uncompressed_size", &self.uncompressed_size())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockInfo, FileIndex, StreamInfo};
    use crate::testing::alloc::{measure_memory, with_allocations};
    use crate::xz::container::{MAX_INDEX_SIZE, MAX_SIZE};
    use crate::xz::parse::MAX_UNPADDED_SIZE;
    use crate::{Error, Result};

    fn contents(index: &FileIndex) -> (Vec<StreamInfo>, Vec<BlockInfo>, [u64; 4], u32) {
        let totals = [
            index.stream_count(),
            index.block_count(),
            index.file_size(),
            index.uncompressed_size(),
        ];
        let streams = index.streams().collect();
        (streams, index.blocks().collect(), totals, index.checks())
    }

    /// Returns an index with one stream.
    fn stream(blocks: &[(u64, u64)]) -> FileIndex {
        let mut index = FileIndex::new();
        index.add_stream().unwrap();
        for (unpadded_size, uncompressed_size) in blocks {
            index.add_block(*unpadded_size, *uncompressed_size).unwrap();
        }
        index
    }

    /// Runs `change`, which must fail, and checks that the index stays the same and can still be used.
    fn assert_fails(
        index: &mut FileIndex,
        expected: Error,
        change: impl FnOnce(&mut FileIndex) -> Result<()>,
    ) {
        let old = contents(index);
        assert_eq!(change(index), Err(expected));
        assert_eq!(contents(index), old);
    }

    #[test]
    fn an_index_without_streams_is_empty() {
        let mut index = FileIndex::new();
        assert_eq!(contents(&index), (vec![], vec![], [0; 4], 0));
        assert_eq!(index.find_block(0), None);
        assert_eq!(index.stream(1), None);
        assert_eq!(index.to_index_field(), Err(Error::Param));
        assert_fails(&mut index, Error::Param, |index| index.add_block(5, 1));
        assert_fails(&mut index, Error::Param, |index| index.set_padding(4));
        assert_fails(&mut index, Error::Param, |index| index.set_check_id(1));

        index.append(FileIndex::new()).unwrap();
        assert_eq!(index.stream_count(), 0);
        index.append(stream(&[(5, 1)])).unwrap();
        index.append(FileIndex::new()).unwrap();
        assert_eq!(contents(&index), contents(&stream(&[(5, 1)])));
    }

    #[test]
    fn appended_streams_are_the_same_as_added_ones() {
        let mut added = FileIndex::new();
        let mut appended = FileIndex::new();
        for (number, padding) in [(1, 0), (2, 8), (3, 4), (4, 0)] {
            let mut part = FileIndex::new();
            for index in [&mut added, &mut part] {
                index.add_stream().unwrap();
                for block in 1..number {
                    index.add_block(5 * block, 100 * block).unwrap();
                }
                index.set_padding(padding).unwrap();
                index.set_check_id(number as u8).unwrap();
            }
            appended.append(part).unwrap();
        }
        assert_eq!(contents(&appended), contents(&added));
        assert_eq!(added.checks(), 0b11110);
        assert_eq!(added.to_index_field(), Err(Error::Param));

        // All streams of both sides stay.
        let mut twice = FileIndex::new();
        for _ in 0..2 {
            let mut part = FileIndex::new();
            for number in 1..=2 {
                part.append(stream(&[(5 * number, number)])).unwrap();
            }
            twice.append(part).unwrap();
        }
        assert_eq!(twice.stream_count(), 4);
        assert_eq!(twice.uncompressed_size(), 6);
        let numbers: Vec<_> = twice.blocks().map(|block| block.number_in_file).collect();
        assert_eq!(numbers, [1, 2, 3, 4]);
    }

    #[test]
    fn blocks_are_found_at_their_edges() {
        let mut index = FileIndex::new();
        for blocks in [
            &[][..],
            &[(5, 0)],
            &[(9, 10), (5, 0), (5, 0), (7, 1), (5, 0)],
            &[],
            &[(5, 0)],
            &[(5, 0), (100, 5)],
            &[(5, 0)],
            &[],
        ] {
            index.append(stream(blocks)).unwrap();
        }
        assert_eq!(index.uncompressed_size(), 16);
        for offset in 0..16 {
            let expected = index.blocks().find(|block| {
                (block.uncompressed_offset..block.uncompressed_offset + block.uncompressed_size)
                    .contains(&offset)
            });
            assert!(expected.is_some());
            assert_eq!(index.find_block(offset), expected, "offset {offset}");
        }
        assert_eq!(index.find_block(16), None);
        assert_eq!(index.find_block(u64::MAX), None);
    }

    #[test]
    fn blocks_are_found_in_a_long_stream() {
        let blocks: Vec<_> = (0..20_000)
            .map(|number| (5 + number % 7, number % 3))
            .collect();
        let index = stream(&blocks);
        for block in index.blocks().filter(|block| block.uncompressed_size != 0) {
            let last = block.uncompressed_offset + block.uncompressed_size - 1;
            assert_eq!(index.find_block(block.uncompressed_offset), Some(block));
            assert_eq!(index.find_block(last), Some(block));
        }
    }

    #[test]
    fn a_change_over_the_limits_leaves_the_index_as_it_was() {
        // 32 bytes for the empty stream, and 16 more for the longer index.
        let largest_block = MAX_UNPADDED_SIZE - 32 - 16;
        let mut index = stream(&[]);
        assert_fails(&mut index, Error::Param, |index| index.add_block(4, 1));
        for size in [largest_block + 1, MAX_UNPADDED_SIZE, MAX_SIZE, u64::MAX] {
            assert_fails(&mut index, Error::SizeOverflow, |index| {
                index.add_block(size, MAX_SIZE)
            });
        }
        for size in [MAX_SIZE + 1, u64::MAX] {
            assert_fails(&mut index, Error::SizeOverflow, |index| {
                index.add_block(5, size)
            });
        }
        index.add_block(largest_block, MAX_SIZE).unwrap();
        assert_eq!(index.file_size(), MAX_SIZE - 3);
        assert_eq!(index.uncompressed_size(), MAX_SIZE);

        let overflow = Error::SizeOverflow;
        assert_fails(&mut index, overflow.clone(), FileIndex::add_stream);
        assert_fails(&mut index, overflow.clone(), |index| index.add_block(5, 0));
        assert_fails(&mut index, overflow.clone(), |index| index.set_padding(4));
        assert_fails(&mut index, overflow.clone(), |index| {
            index.append(stream(&[]))
        });

        // The padding counts, and it can get smaller again.
        let mut index = stream(&[(5, MAX_SIZE)]);
        let largest_padding = MAX_SIZE - 3 - index.file_size();
        for (padding, expected) in [
            (1, Error::Param),
            (largest_padding + 4, overflow.clone()),
            (u64::MAX - 3, overflow.clone()),
        ] {
            assert_fails(&mut index, expected, |index| index.set_padding(padding));
        }
        index.set_padding(largest_padding).unwrap();
        assert_fails(&mut index, overflow.clone(), FileIndex::add_stream);
        assert_fails(&mut index, overflow.clone(), |index| index.add_block(5, 0));
        index.set_padding(0).unwrap();
        assert_fails(&mut index, overflow, |index| {
            index.append(stream(&[(5, 0), (5, 1)]))
        });
        assert_fails(&mut index, Error::Param, |index| index.set_check_id(16));
        index.append(stream(&[(5, 0)])).unwrap();
        assert_eq!(index.stream_count(), 2);
    }

    #[test]
    fn the_index_size_of_a_stream_has_a_limit() {
        let mut index = stream(&[(5, 1)]);
        let last = index.streams.last_mut().unwrap();
        last.totals.records_size = MAX_INDEX_SIZE - 8;
        assert_fails(&mut index, Error::SizeOverflow, |index| {
            index.add_block(5, 1 << 20)
        });
        index.add_block(5, 1).unwrap();
    }

    #[test]
    fn a_failed_allocation_leaves_the_index_as_it_was() {
        let blocks = [(5, 1), (6, 2), (7, 3)];
        for count in 0..3 {
            let mut other = FileIndex::new();
            for _ in 0..5 {
                other.append(stream(&blocks)).unwrap();
            }
            let mut index = stream(&blocks);
            assert_fails(&mut index, Error::Mem, |index| {
                with_allocations(count, || index.append(other))
            });
        }
        let mut index = stream(&blocks[..2]);
        assert_fails(&mut index, Error::Mem, |index| {
            with_allocations(0, || index.add_block(5, 1))
        });
        assert_fails(&mut index, Error::Mem, |index| {
            with_allocations(0, || index.add_stream())
        });
    }

    #[test]
    fn blocks_take_16_bytes() {
        let count = 200_000;
        let (index, used) = measure_memory(|| {
            let mut index = stream(&[]);
            for _ in 0..count {
                index.add_block(1000, 1000).unwrap();
            }
            index
        });
        assert!(used < count * 16 + (1 << 18), "{used} bytes");
        assert!(index.memory_usage() < count * 16 + (1 << 14));
        assert!(index.memory_usage() >= count * 16);
    }
}
