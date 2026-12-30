//! Reads the index of a stream and compares it with the blocks.

use std::mem;

use crate::checksum::{Crc32, Sha256};
use crate::error::{Error, Result};

use super::container::{padding_size, BlockTotals};
use super::parse::{IntegerReader, MAX_UNPADDED_SIZE};

/// Smallest size of a block without its padding that the format allows.
const MIN_UNPADDED_SIZE: u64 = 5;

/// Sizes of one block in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Record {
    /// Size of the block from the header to the check, without the padding.
    pub(super) unpadded_size: u64,
    pub(super) uncompressed_size: u64,
}

/// What [`IndexParser`] has found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum IndexItem {
    /// The number of records that follow.
    RecordCount(u64),
    Record(Record),
    /// The index has ended, and its padding and CRC32 are right.
    End,
}

enum IndexState {
    Indicator,
    RecordCount,
    /// The next integer is the unpadded size of a record.
    UnpaddedSize,
    /// The next integer is the uncompressed size of a record.
    UncompressedSize {
        unpadded_size: u64,
    },
    Padding,
    Crc {
        /// The bytes that must follow, in the order of the file.
        expected: [u8; 4],
        checked: usize,
    },
    End,
}

/// Reads an index in pieces of any size.
pub(super) struct IndexParser {
    state: IndexState,
    integer: IntegerReader,
    records_left: u64,
    /// Number of bytes read, without the CRC32.
    size: u64,
    crc: Crc32,
}

impl IndexParser {
    pub(super) fn new() -> Self {
        Self {
            state: IndexState::Indicator,
            integer: IntegerReader::default(),
            records_left: 0,
            size: 0,
            crc: Crc32::new(),
        }
    }

    /// Takes bytes from `input` up to the end of the next item. Returns `None` if the item needs more
    /// input.
    pub(super) fn next(&mut self, input: &mut &[u8]) -> Result<Option<IndexItem>> {
        let start = *input;
        let result = self.next_before_crc(input);
        let taken = start.len() - input.len();
        self.size += taken as u64;
        self.crc.update(start.split_at(taken).0);
        if !matches!(result, Ok(None)) {
            return result;
        }

        if matches!(self.state, IndexState::Padding) && self.has_padding() {
            self.state = IndexState::Crc {
                expected: mem::replace(&mut self.crc, Crc32::new())
                    .finish()
                    .to_le_bytes(),
                checked: 0,
            };
        }
        let IndexState::Crc { expected, checked } = &mut self.state else {
            return Ok(None);
        };
        while let Some(expected) = expected.get(*checked) {
            let Some(byte) = take_byte(input) else {
                return Ok(None);
            };
            if byte != *expected {
                return Err(Error::Data);
            }
            *checked += 1;
        }
        self.state = IndexState::End;
        Ok(Some(IndexItem::End))
    }

    /// Reads the part of the index that its CRC32 covers.
    fn next_before_crc(&mut self, input: &mut &[u8]) -> Result<Option<IndexItem>> {
        loop {
            match self.state {
                IndexState::Indicator => match take_byte(input) {
                    None => return Ok(None),
                    Some(0) => self.state = IndexState::RecordCount,
                    Some(_) => return Err(Error::Data),
                },
                IndexState::RecordCount => {
                    let Some(count) = self.read_integer(input)? else {
                        return Ok(None);
                    };
                    self.records_left = count;
                    self.state = self.state_after_record();
                    return Ok(Some(IndexItem::RecordCount(count)));
                }
                IndexState::UnpaddedSize => {
                    let Some(unpadded_size) = self.read_integer(input)? else {
                        return Ok(None);
                    };
                    if !(MIN_UNPADDED_SIZE..=MAX_UNPADDED_SIZE).contains(&unpadded_size) {
                        return Err(Error::Data);
                    }
                    self.state = IndexState::UncompressedSize { unpadded_size };
                }
                IndexState::UncompressedSize { unpadded_size } => {
                    let Some(uncompressed_size) = self.read_integer(input)? else {
                        return Ok(None);
                    };
                    self.records_left -= 1;
                    self.state = self.state_after_record();
                    return Ok(Some(IndexItem::Record(Record {
                        unpadded_size,
                        uncompressed_size,
                    })));
                }
                IndexState::Padding => {
                    // `size` gets the bytes of this call only after it returns, but the padding always
                    // starts in a new call, because an item comes before it.
                    let missing = padding_size(self.size).min(input.len());
                    let (padding, rest) = input.split_at(missing);
                    if padding.iter().any(|byte| *byte != 0) {
                        return Err(Error::Data);
                    }
                    *input = rest;
                    return Ok(None);
                }
                IndexState::Crc { .. } | IndexState::End => return Ok(None),
            }
        }
    }

    fn state_after_record(&self) -> IndexState {
        if self.records_left == 0 {
            IndexState::Padding
        } else {
            IndexState::UnpaddedSize
        }
    }

    fn has_padding(&self) -> bool {
        padding_size(self.size) == 0
    }

    fn read_integer(&mut self, input: &mut &[u8]) -> Result<Option<u64>> {
        while let Some(byte) = take_byte(input) {
            if let Some(value) = self.integer.push(byte)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
}

fn take_byte(input: &mut &[u8]) -> Option<u8> {
    let (&byte, rest) = input.split_first()?;
    *input = rest;
    Some(byte)
}

/// A list of blocks of which only the totals and a hash are kept.
#[derive(Default)]
struct BlockList {
    totals: BlockTotals,
    hasher: Sha256,
}

impl BlockList {
    fn add(&mut self, record: Record) -> Result<()> {
        let block = BlockTotals::of_block(record.unpadded_size, record.uncompressed_size)
            .map_err(|_| Error::Data)?;
        self.totals.add(&block).map_err(|_| Error::Data)?;
        self.hasher.update(&record.unpadded_size.to_le_bytes());
        self.hasher.update(&record.uncompressed_size.to_le_bytes());
        Ok(())
    }

    /// Whether the first records of a list with the totals of `self` can have the totals of `part`.
    fn can_start_with(&self, part: &Self) -> bool {
        part.totals.blocks_size <= self.totals.blocks_size
            && part.totals.uncompressed_size <= self.totals.uncompressed_size
            && part.totals.records_size <= self.totals.records_size
    }
}

/// Compares the index of a stream with its blocks. The memory use does not depend on their number.
pub(super) struct IndexCheck {
    blocks: BlockList,
    records: BlockList,
    parser: IndexParser,
}

impl IndexCheck {
    pub(super) fn new() -> Self {
        Self {
            blocks: BlockList::default(),
            records: BlockList::default(),
            parser: IndexParser::new(),
        }
    }

    /// Adds a decoded block. Fails if the stream gets larger than the format allows.
    pub(super) fn add_block(&mut self, block: Record) -> Result<()> {
        self.blocks.add(block)
    }

    /// Takes the index from `input` and returns `true` at its end. All blocks must have been added.
    pub(super) fn read(&mut self, input: &mut &[u8]) -> Result<bool> {
        while let Some(item) = self.parser.next(input)? {
            match item {
                IndexItem::RecordCount(count) if count == self.blocks.totals.count => {}
                IndexItem::RecordCount(_) => return Err(Error::Data),
                IndexItem::Record(record) => {
                    self.records.add(record)?;
                    // A wrong index can be long, so do not wait for its end.
                    if !self.blocks.can_start_with(&self.records) {
                        return Err(Error::Data);
                    }
                    // The input may end before the CRC32, and wrong records are an error then, too.
                    if self.records.totals.count == self.blocks.totals.count {
                        self.compare()?;
                    }
                }
                IndexItem::End => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Compares the lists when all records were added.
    fn compare(&mut self) -> Result<()> {
        let [blocks, records] = [&mut self.blocks, &mut self.records]
            .map(|list| (list.totals, mem::take(&mut list.hasher).finish()));
        if blocks != records {
            return Err(Error::Data);
        }
        Ok(())
    }

    /// Returns the size that the index of the added blocks has, with its padding and CRC32.
    pub(super) fn index_size(&self) -> u64 {
        self.blocks.totals.index_size().next_multiple_of(4) + 4
    }
}

#[cfg(test)]
mod tests {
    use super::{IndexCheck, IndexItem, IndexParser, Record};
    use crate::stream::OutputQueue;
    use crate::xz::container::Index;
    use crate::xz::Check;
    use crate::{Error, Result};

    const MAX_SIZE: u64 = (1 << 63) - 1;

    fn records(sizes: &[(u64, u64)]) -> Vec<Record> {
        let record = |&(unpadded_size, uncompressed_size)| Record {
            unpadded_size,
            uncompressed_size,
        };
        sizes.iter().map(record).collect()
    }

    /// Returns an index without the stream footer.
    fn encode(sizes: &[(u64, u64)]) -> Vec<u8> {
        let mut index = Index::new();
        for (unpadded_size, uncompressed_size) in sizes {
            index.push(*unpadded_size, *uncompressed_size).unwrap();
        }
        let mut output = OutputQueue::new();
        index.write(Check::Crc32, &mut output).unwrap();
        let mut bytes = vec![0; output.len()];
        output.drain(&mut bytes);
        bytes.truncate(bytes.len() - 12);
        bytes
    }

    /// Returns an index with these integers, padding and the right CRC32.
    fn raw_index(fields: &[u8]) -> Vec<u8> {
        let mut index = [&[0], fields].concat();
        index.resize(index.len().next_multiple_of(4), 0);
        index.extend_from_slice(&crate::crc32(&index).to_le_bytes());
        index
    }

    fn check(blocks: &[(u64, u64)], index: &[u8], piece_len: usize) -> Result<bool> {
        let mut check = IndexCheck::new();
        for block in records(blocks) {
            check.add_block(block)?;
        }
        let mut read = 0;
        for piece in index.chunks(piece_len) {
            let mut input = piece;
            let is_complete = check.read(&mut input)?;
            read += piece.len() - input.len();
            if is_complete {
                assert_eq!(read as u64, check.index_size());
                return Ok(true);
            }
            assert!(input.is_empty());
        }
        Ok(false)
    }

    /// Records whose index needs 0 to 3 bytes of padding.
    const BLOCKS: [&[(u64, u64)]; 5] = [
        &[],
        &[(5, 0)],
        &[(100, 200)],
        &[(100, 1), (200, 1 << 40), (301, 7)],
        &[(1 << 20, 1 << 62), (1 << 62, 1 << 61)],
    ];

    #[test]
    fn the_index_of_the_blocks_is_accepted_in_pieces_of_any_size() {
        for blocks in BLOCKS {
            let index = encode(blocks);
            let input = [index.as_slice(), &[0; 5]].concat();
            for piece_len in 1..=input.len() {
                assert_eq!(check(blocks, &input, piece_len), Ok(true));
                let truncated = &index[..index.len() - 1];
                assert_eq!(check(blocks, truncated, piece_len), Ok(false));
            }
        }
    }

    #[test]
    fn every_changed_bit_is_found() {
        for blocks in BLOCKS {
            let index = encode(blocks);
            for bit in 0..index.len() * 8 {
                let mut bad = index.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                for piece_len in [1, bad.len()] {
                    // A larger number can make the index look longer.
                    let result = check(blocks, &bad, piece_len);
                    assert_ne!(result, Ok(true), "{blocks:?}, bit {bit}");
                }
            }
        }
    }

    #[test]
    fn other_records_with_the_same_totals_are_found() {
        let blocks = [(100, 10), (104, 20), (108, 30)];
        for other in [
            &[(104, 20), (100, 10), (108, 30)][..],
            &[(100, 20), (104, 10), (108, 30)],
            &[(99, 10), (104, 20), (108, 30)],
            &[(100, 10), (104, 20)],
            &[(100, 10), (104, 20), (108, 30), (100, 10)],
        ] {
            assert_eq!(check(&blocks, &encode(other), 100), Err(Error::Data));
        }
        assert_eq!(check(&blocks, &encode(&blocks), 100), Ok(true));
    }

    #[test]
    fn wrong_records_are_found_before_the_crc() {
        let blocks = [(100, 10), (104, 20)];
        let swapped = encode(&[(104, 20), (100, 10)]);
        let right = encode(&blocks);
        for piece_len in [1, 100] {
            let without_crc = &swapped[..swapped.len() - 4];
            assert_eq!(check(&blocks, without_crc, piece_len), Err(Error::Data));
            let without_crc = &right[..right.len() - 4];
            assert_eq!(check(&blocks, without_crc, piece_len), Ok(false));
        }
    }

    #[test]
    fn a_record_that_is_too_large_is_found_at_once() {
        let blocks = [(100, 10), (104, 20), (108, 30)];
        // The indicator, the record count and the first record.
        for start in [&[0, 3, 100, 61][..], &[0, 3, 0xbd, 2, 10]] {
            assert_eq!(check(&blocks, start, 1), Err(Error::Data));
        }
        assert_eq!(check(&blocks, &[0, 3, 100, 60], 1), Ok(false));
    }

    #[test]
    fn records_out_of_range_are_an_error() {
        let largest = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
        let blocks = [(100, 1), (100, 1)];
        for fields in [
            &[2, 4, 1, 100, 1][..],
            &[2, 0, 1, 100, 1],
            &[&[2][..], &largest, &[1, 100, 1]].concat(),
            &[&[2, 100][..], &largest, &[100, 1]].concat(),
            &[&[2, 100, 1, 100][..], &largest].concat(),
            &[&[2][..], &[0xff; 9], &[1]].concat(),
        ] {
            assert_eq!(check(&blocks, &raw_index(fields), 100), Err(Error::Data));
        }
        assert_eq!(
            check(&blocks, &raw_index(&[2, 100, 1, 100, 1]), 100),
            Ok(true)
        );
    }

    #[test]
    fn blocks_over_the_limits_of_the_format_are_an_error() {
        let mut check = IndexCheck::new();
        let [half, small] = [(1 << 62, 1 << 62), (5, 1)].map(|sizes| records(&[sizes])[0]);
        check.add_block(half).unwrap();
        assert_eq!(check.add_block(half), Err(Error::Data));

        let mut check = IndexCheck::new();
        check.add_block(records(&[(5, MAX_SIZE)])[0]).unwrap();
        assert_eq!(check.add_block(small), Err(Error::Data));
    }

    #[test]
    fn the_parser_returns_every_record() {
        let sizes = [(100, 1), (200, 1 << 40)];
        let index = encode(&sizes);
        let mut parser = IndexParser::new();
        let mut items = Vec::new();
        for byte in &index {
            let mut input = std::slice::from_ref(byte);
            while let Some(item) = parser.next(&mut input).unwrap() {
                items.push(item);
            }
        }
        let [first, second] = records(&sizes)[..] else {
            unreachable!()
        };
        let expected = [
            IndexItem::RecordCount(2),
            IndexItem::Record(first),
            IndexItem::Record(second),
            IndexItem::End,
        ];
        assert_eq!(items, expected);
    }
}
