//! Reads the index of one stream into a list of blocks.

use std::fmt;

use crate::decode::{Progress, Step, StepState};
use crate::error::{Error, Result};
use crate::{fmt_coder, LzmaAction};

use super::container::{integer_len, MAX_INDEX_SIZE};
use super::file_index::{index_memory, FileIndex, StreamEntry};
use super::index::{IndexItem, IndexParser};

/// Memory for the decoder itself, if it is on the heap.
const BASE_MEMORY: u64 = 1 << 9;

/// Reads an index in pieces of any size. The caller decides if there is enough memory for its blocks.
pub(super) struct IndexReader {
    parser: IndexParser,
    stream: StreamEntry,
    /// Largest size that the index can have.
    max_size: u64,
    /// The number of blocks that the index has promised, or 0 if it is not known yet.
    block_count: u64,
    is_memory_checked: bool,
}

impl IndexReader {
    pub(super) fn new(max_size: u64) -> Self {
        Self {
            parser: IndexParser::new(),
            stream: StreamEntry::new(),
            max_size,
            block_count: 0,
            is_memory_checked: true,
        }
    }

    pub(super) fn block_count(&self) -> u64 {
        self.block_count
    }

    /// Takes the index from `input` and returns `true` at its end.
    ///
    /// `check_memory` gets the number of blocks before any memory is allocated for them. The reader can
    /// go on after its error.
    pub(super) fn read(
        &mut self,
        input: &mut &[u8],
        check_memory: impl Fn(u64) -> Result<()>,
    ) -> Result<bool> {
        loop {
            if !self.is_memory_checked {
                check_memory(self.block_count)?;
                self.is_memory_checked = true;
            }
            match self.parser.next(input)? {
                None => return Ok(false),
                Some(IndexItem::RecordCount(count)) => {
                    if smallest_index_size(count) > self.max_size {
                        return Err(Error::Data);
                    }
                    self.block_count = count;
                    self.is_memory_checked = false;
                }
                Some(IndexItem::Record(record)) => {
                    let expected = self.block_count - self.stream.totals.count;
                    self.stream
                        .add_block(record, expected)
                        .map_err(|error| match error {
                            Error::SizeOverflow => Error::Data,
                            error => error,
                        })?;
                }
                Some(IndexItem::End) => return Ok(true),
            }
        }
    }

    /// Returns the stream with the blocks so far.
    pub(super) fn into_stream(self) -> StreamEntry {
        self.stream
    }

    pub(super) fn stream(&self) -> &StreamEntry {
        &self.stream
    }
}

/// Returns the smallest size of an index with this number of blocks, without its padding.
fn smallest_index_size(block_count: u64) -> u64 {
    // The first byte, the count, two integers for every block and the CRC32.
    block_count
        .saturating_mul(2)
        .saturating_add(1 + integer_len(block_count) + 4)
}

/// Returns an error if `required` is over the limit. `u64::MAX` means no limit.
pub(super) fn check_memory_limit(required: u64, limit: u64) -> Result<()> {
    if required > limit {
        return Err(Error::MemoryLimit { required, limit });
    }
    Ok(())
}

/// Decoder of the index field of one stream, from its first byte to its CRC32.
///
/// [`FileInfoDecoder`](super::FileInfoDecoder) finds the indexes of a whole file.
pub struct IndexDecoder {
    memory_limit: u64,
    progress: Progress,
    reader: Option<IndexReader>,
    index: Option<FileIndex>,
}

impl IndexDecoder {
    /// Creates a decoder.
    ///
    /// # Arguments
    ///
    /// * `memory_limit` - The largest number of bytes that the decoder may request. `u64::MAX` means no
    ///   limit.
    pub fn new(memory_limit: u64) -> Self {
        Self {
            memory_limit,
            progress: Progress::default(),
            reader: Some(IndexReader::new(MAX_INDEX_SIZE)),
            index: None,
        }
    }

    /// Decodes a piece of the index of any size and returns the number of bytes used. The decoder does
    /// not use bytes after the end of the index.
    ///
    /// # Errors
    ///
    /// - [`Error::Data`] if the index is damaged
    /// - [`Error::Mem`] if there is not enough memory
    ///
    /// After one of them every call returns the same error. The errors that follow do not change the
    /// decoder:
    ///
    /// - [`Error::MemoryLimit`] if the index has too many blocks for the limit. This is found before
    ///   memory is allocated for them. Go on after [`Self::set_memory_limit`]
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`] if the index is truncated
    /// - [`Error::Param`] for an action that only encoders have
    ///
    /// If a call uses input before it finds an error, it returns the number of bytes, and the next call
    /// returns the error.
    pub fn process(&mut self, input: &[u8], action: LzmaAction) -> Result<usize> {
        let Self {
            memory_limit,
            progress,
            reader,
            index,
        } = self;
        let (consumed, _) = progress.process(input, &mut [], action, |input, _| {
            let mut rest = input;
            let state = match decode(reader, index, &mut rest, *memory_limit) {
                Ok(true) => StepState::Finished,
                Ok(false) => StepState::InProgress,
                Err(error @ Error::MemoryLimit { .. }) => StepState::Blocked(error),
                Err(error) => StepState::Failed(error),
            };
            Step {
                consumed: input.len() - rest.len(),
                written: 0,
                state,
            }
        })?;
        Ok(consumed)
    }

    /// Returns `true` once the whole index is decoded.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns the index when the decoder has finished. It has one stream, whose check and padding are
    /// not known.
    pub fn index(&self) -> Option<&FileIndex> {
        self.index.as_ref()
    }

    /// Returns the index when the decoder has finished. See [`Self::index`].
    pub fn into_index(self) -> Option<FileIndex> {
        self.index
    }

    /// Returns the memory limit in bytes. `u64::MAX` means no limit.
    pub fn memory_limit(&self) -> u64 {
        self.memory_limit
    }

    /// Changes the memory limit, at any time. `u64::MAX` means no limit.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`] if `limit` is less than [`Self::memory_usage`]. The old limit
    /// stays then.
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        check_memory_limit(self.memory_usage(), limit)?;
        self.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder needs for the number of blocks that it has read
    /// from the index.
    ///
    /// After [`Error::MemoryLimit`] this is the smallest limit that is enough. The number does not
    /// include the overhead of the system allocator.
    pub fn memory_usage(&self) -> u64 {
        let block_count = match (&self.reader, &self.index) {
            (Some(reader), _) => reader.block_count(),
            (None, Some(index)) => index.block_count(),
            (None, None) => 0,
        };
        required_memory(block_count)
    }

    /// Returns the total number of bytes used so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }
}

fn required_memory(block_count: u64) -> u64 {
    index_memory(1, block_count).saturating_add(BASE_MEMORY)
}

/// Returns `true` if `index` is complete.
fn decode(
    reader: &mut Option<IndexReader>,
    index: &mut Option<FileIndex>,
    input: &mut &[u8],
    memory_limit: u64,
) -> Result<bool> {
    if let Some(current) = reader {
        let is_complete = current.read(input, |block_count| {
            check_memory_limit(required_memory(block_count), memory_limit)
        })?;
        if !is_complete {
            return Ok(false);
        }
    }
    if let Some(reader) = reader.take() {
        *index = Some(FileIndex::from_stream(reader.into_stream())?);
    }
    Ok(true)
}

impl fmt::Debug for IndexDecoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), 0);
        fmt_coder(formatter, "IndexDecoder", totals, self.is_finished())
    }
}

impl FileIndex {
    /// Reads the index field of one stream, from its first byte to its CRC32. The check and the padding
    /// of the stream are not known then.
    ///
    /// # Errors
    ///
    /// - [`Error::Data`] if the index is damaged, or if `field` has a wrong length
    /// - [`Error::MemoryLimit`] if [`IndexDecoder`] needs more memory than `memory_limit`
    /// - [`Error::Mem`] if there is not enough memory
    pub fn from_index_field(field: &[u8], memory_limit: u64) -> Result<Self> {
        let mut index = None;
        let mut reader = Some(IndexReader::new(field.len() as u64));
        let mut rest = field;
        decode(&mut reader, &mut index, &mut rest, memory_limit)?;
        index.filter(|_| rest.is_empty()).ok_or(Error::Data)
    }
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::{required_memory, IndexDecoder, BASE_MEMORY};
    use crate::test_alloc::{measure_memory, with_allocations};
    use crate::{Error, FileIndex, LzmaAction, Result};

    fn field(block_count: u64) -> Vec<u8> {
        let mut index = FileIndex::new();
        index.add_stream().unwrap();
        for number in 0..block_count {
            index.add_block(5 + number, number).unwrap();
        }
        index.to_index_field().unwrap()
    }

    fn decode(field: &[u8], memory_limit: u64) -> Result<Box<IndexDecoder>> {
        let mut decoder = Box::new(IndexDecoder::new(memory_limit));
        let mut offset = 0;
        while !decoder.is_finished() {
            offset += decoder.process(&field[offset..], LzmaAction::Finish)?;
        }
        Ok(decoder)
    }

    #[test]
    fn the_memory_usage_is_the_most_that_the_decoder_requests() {
        assert!(size_of::<IndexDecoder>() as u64 <= BASE_MEMORY);
        for block_count in [0, 1, 100, 4096, 4097, 100_000] {
            let field = field(block_count);
            let (decoder, used) = measure_memory(|| decode(&field, u64::MAX).unwrap());
            let usage = decoder.memory_usage();
            assert!(used <= usage, "{block_count} blocks: {used} of {usage}");
            assert!(usage <= used + used / 50 + 1024, "{used} of {usage}");
            assert!(decode(&field, usage).is_ok());

            let limit = usage - 1;
            let (result, used) = measure_memory(|| decode(&field, limit).err());
            let required = usage;
            assert_eq!(result, Some(Error::MemoryLimit { required, limit }));
            assert!(used <= BASE_MEMORY, "{used} bytes over the limit");
        }
    }

    #[test]
    fn memory_grows_with_the_blocks_that_have_arrived() {
        // The indicator and a count of 2^32 blocks.
        let start = [0, 0x80, 0x80, 0x80, 0x80, 0x10];
        let (_, used) = measure_memory(|| {
            let mut decoder = IndexDecoder::new(u64::MAX);
            decoder.process(&start, LzmaAction::Run).unwrap();
            for _ in 0..10_000 {
                decoder.process(&[5, 1], LzmaAction::Run).unwrap();
            }
            assert_eq!(decoder.memory_usage(), required_memory(1 << 32));
        });
        assert!(used < 10_000 * 16 + (1 << 17), "{used} bytes");
    }

    #[test]
    fn a_failed_allocation_is_an_error() {
        let field = field(5000);
        // Two chunks of blocks and the list of streams.
        for count in 0..3 {
            let result = with_allocations(count, || decode(&field, u64::MAX));
            assert_eq!(result.err(), Some(Error::Mem));
        }
        assert!(with_allocations(3, || decode(&field, u64::MAX)).is_ok());
    }
}
