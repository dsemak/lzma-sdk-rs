//! Tests of the limits, the search and the memory of `FileIndex`.

use super::{BlockInfo, FileIndex, StreamInfo};
use crate::testing::alloc::{measure_memory, with_allocations};
use crate::xz::format::{MAX_SIZE, MAX_UNPADDED_SIZE};
use crate::xz::index::totals::MAX_INDEX_SIZE;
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
