//! A list in chunks, which never copies all of its items to grow.

use std::mem;

use crate::error::{Error, Result};

/// Number of items in a full chunk.
const CHUNK_LEN: usize = 1 << 12;

/// Most memory that the list of chunks needs for each full chunk, also while it grows.
const CHUNK_OVERHEAD: u64 = 4 * mem::size_of::<Vec<u8>>() as u64;

/// Items in chunks of the same length. A long list never needs memory for a second copy of itself.
pub(super) struct ChunkedList<T> {
    full: Vec<Vec<T>>,
    /// Has the end of the list. It is empty only if the list is.
    last: Vec<T>,
}

impl<T> ChunkedList<T> {
    pub(super) fn new() -> Self {
        Self {
            full: Vec::new(),
            last: Vec::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.full.len() * CHUNK_LEN + self.last.len()
    }

    /// Returns the most memory that a list of `len` items requests if every call of [`Self::push`] has
    /// got the right number of items.
    pub(super) fn memory_usage(len: u64) -> u64 {
        let chunks = len / CHUNK_LEN as u64 * CHUNK_OVERHEAD;
        len.saturating_mul(mem::size_of::<T>() as u64)
            .saturating_add(chunks)
    }

    /// Returns the most memory that a list needs above [`Self::memory_usage`] if the number of items
    /// was not known.
    pub(super) fn spare_memory(len: u64) -> u64 {
        2 * len.min(CHUNK_LEN as u64) * mem::size_of::<T>() as u64
    }

    /// Adds an item. After an error the list has not changed.
    ///
    /// `expected` is the number of items that will follow with this one, or 0 if it is not known. A
    /// wrong number costs at most the memory for one chunk.
    pub(super) fn push(&mut self, item: T, expected: u64) -> Result<()> {
        let expected = usize::try_from(expected).unwrap_or(CHUNK_LEN);
        if self.last.len() == CHUNK_LEN {
            let mut chunk = Vec::new();
            reserve(&mut chunk, expected.clamp(1, CHUNK_LEN))?;
            self.full.try_reserve(1).map_err(|_| Error::Mem)?;
            self.full.push(mem::replace(&mut self.last, chunk));
        } else if self.last.len() == self.last.capacity() {
            let room = if expected == 0 {
                self.last.len().max(1)
            } else {
                expected
            };
            let room = room.min(CHUNK_LEN - self.last.len());
            reserve(&mut self.last, room)?;
        }
        self.last.push(item);
        Ok(())
    }

    /// Removes the items after the first `len` ones.
    pub(super) fn truncate(&mut self, len: usize) {
        while self.len() > len {
            let chunk_start = self.full.len() * CHUNK_LEN;
            self.last.truncate(len.saturating_sub(chunk_start));
            if self.last.is_empty() {
                self.last = self.full.pop().unwrap_or_default();
            }
        }
    }

    pub(super) fn get(&self, index: usize) -> Option<&T> {
        let chunk = match self.full.get(index / CHUNK_LEN) {
            Some(chunk) => chunk,
            None if index / CHUNK_LEN == self.full.len() => &self.last,
            None => return None,
        };
        chunk.get(index % CHUNK_LEN)
    }

    pub(super) fn last(&self) -> Option<&T> {
        self.last.last()
    }

    pub(super) fn last_mut(&mut self) -> Option<&mut T> {
        self.last.last_mut()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.full.iter().chain([&self.last]).flatten()
    }

    pub(super) fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut T> {
        self.full.iter_mut().chain([&mut self.last]).flatten()
    }

    pub(super) fn into_items(self) -> impl Iterator<Item = T> {
        self.full.into_iter().chain([self.last]).flatten()
    }

    pub(super) fn reverse(&mut self) {
        let mut items = self.iter_mut();
        while let (Some(first), Some(last)) = (items.next(), items.next_back()) {
            mem::swap(first, last);
        }
    }

    /// Returns the number of items at the start for which `is_before` is true. All of them must come
    /// before the others.
    pub(super) fn partition_point(&self, is_before: impl Fn(&T) -> bool) -> usize {
        let full_count = self
            .full
            .partition_point(|chunk| chunk.last().is_some_and(&is_before));
        let chunk = self.full.get(full_count).unwrap_or(&self.last);
        full_count * CHUNK_LEN + chunk.partition_point(is_before)
    }
}

impl<T> Default for ChunkedList<T> {
    fn default() -> Self {
        Self::new()
    }
}

fn reserve<T>(chunk: &mut Vec<T>, room: usize) -> Result<()> {
    let is_reserved = chunk.try_reserve_exact(room).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::test_alloc::take_allocation();
    if !is_reserved {
        return Err(Error::Mem);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ChunkedList, CHUNK_LEN};
    use crate::test_alloc::{measure_memory, without_memory};
    use crate::Error;

    /// Lengths around the ends of the chunks.
    const LENGTHS: [usize; 9] = [
        0,
        1,
        2,
        5,
        CHUNK_LEN - 1,
        CHUNK_LEN,
        CHUNK_LEN + 1,
        3 * CHUNK_LEN,
        3 * CHUNK_LEN + 7,
    ];

    fn list(len: usize) -> ChunkedList<usize> {
        let mut list = ChunkedList::new();
        for item in 0..len {
            list.push(item, 0).unwrap();
        }
        list
    }

    fn items(list: &ChunkedList<usize>) -> Vec<usize> {
        list.iter().copied().collect()
    }

    #[test]
    fn items_are_found_in_all_chunks() {
        for len in LENGTHS {
            let mut list = list(len);
            assert_eq!(list.len(), len);
            assert_eq!(items(&list), Vec::from_iter(0..len));
            assert_eq!(list.last().copied(), len.checked_sub(1));
            for index in [0, 1, CHUNK_LEN - 1, CHUNK_LEN, len, len + CHUNK_LEN] {
                assert_eq!(list.get(index).copied(), (index < len).then_some(index));
                let point = list.partition_point(|item| *item < index);
                assert_eq!(point, index.min(len));
            }
            list.reverse();
            assert_eq!(items(&list), Vec::from_iter((0..len).rev()));
            assert_eq!(Vec::from_iter(list.into_items()).len(), len);
        }
    }

    #[test]
    fn a_shorter_list_can_grow_again() {
        for len in LENGTHS {
            for new_len in LENGTHS {
                let mut list = list(len);
                list.truncate(new_len);
                let new_len = new_len.min(len);
                assert_eq!(items(&list), Vec::from_iter(0..new_len));
                assert_eq!(list.last().copied(), new_len.checked_sub(1));
                list.push(7, 0).unwrap();
                assert_eq!(list.get(new_len), Some(&7));
            }
        }
    }

    #[test]
    fn a_failed_push_changes_nothing() {
        for len in [0, 1, 4, CHUNK_LEN, 2 * CHUNK_LEN] {
            let mut list = list(len);
            assert_eq!(without_memory(|| list.push(7, 0)), Err(Error::Mem));
            assert_eq!(items(&list), Vec::from_iter(0..len));
            list.push(7, 0).unwrap();
            assert_eq!(list.len(), len + 1);
        }
    }

    #[test]
    fn the_memory_is_as_computed() {
        for len in LENGTHS.into_iter().chain([100 * CHUNK_LEN + 1]) {
            let count = len as u64;
            let (_list, used) = measure_memory(|| {
                let mut list = ChunkedList::new();
                for item in 0..len {
                    list.push(item, count - item as u64).unwrap();
                }
                list
            });
            let usage = ChunkedList::<usize>::memory_usage(count);
            assert!(used <= usage, "{len} items: {used} of {usage}");
            assert!(usage - used <= usage / 50, "{len} items: {used} of {usage}");

            let (_list, used) = measure_memory(|| list(len));
            let usage = usage + ChunkedList::<usize>::spare_memory(count);
            assert!(used <= usage, "{len} items: {used} of {usage}");
        }
    }
}
