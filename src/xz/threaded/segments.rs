//! Block data in pieces of a limited size.

use std::collections::VecDeque;
use std::mem;

use crate::drain_pending;
use crate::error::{Error, Result};

/// Size of the pieces in which the data of a block is allocated and passed on.
pub(super) const SEGMENT_SIZE: usize = 1 << 16;

/// Returns an empty buffer with room for `size` bytes.
pub(super) fn new_segment(size: usize) -> Result<Vec<u8>> {
    let mut segment = Vec::new();
    let is_reserved = segment.try_reserve_exact(size).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::test_alloc::take_allocation();
    if !is_reserved {
        return Err(Error::Mem);
    }
    Ok(segment)
}

pub(super) fn push_back<T>(queue: &mut VecDeque<T>, value: T) -> Result<()> {
    queue.try_reserve(1).map_err(|_| Error::Mem)?;
    queue.push_back(value);
    Ok(())
}

/// Output of a block in pieces, which are freed one by one.
pub(super) struct Segments {
    segments: VecDeque<Vec<u8>>,
    /// Number of bytes of the first segment that the caller has got.
    offset: usize,
}

impl Segments {
    pub(super) fn new() -> Self {
        Self {
            segments: VecDeque::new(),
            offset: 0,
        }
    }

    pub(super) fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let segment = match self.segments.back_mut() {
                Some(segment) if segment.len() < segment.capacity() => segment,
                _ => {
                    push_back(&mut self.segments, new_segment(SEGMENT_SIZE)?)?;
                    continue;
                }
            };
            let count = bytes.len().min(segment.capacity() - segment.len());
            segment.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
        }
        Ok(())
    }

    /// Puts `bytes` before the data. Nothing may have been drained yet.
    pub(super) fn push_front(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.segments.try_reserve(1).map_err(|_| Error::Mem)?;
        self.segments.push_front(bytes);
        Ok(())
    }

    /// Adds the first `len` bytes of `buffer` after the data. The buffer is empty or can be used again
    /// after this. If the last segment has room for the bytes, they are copied.
    pub(super) fn push_buffer(&mut self, buffer: &mut Vec<u8>, len: usize) -> Result<()> {
        match self.segments.back_mut() {
            Some(segment) if segment.capacity() - segment.len() >= len => {
                segment.extend_from_slice(&buffer[..len]);
            }
            _ => {
                self.segments.try_reserve(1).map_err(|_| Error::Mem)?;
                buffer.truncate(len);
                self.segments.push_back(mem::take(buffer));
            }
        }
        Ok(())
    }

    /// Moves bytes to `output` and returns their number.
    pub(super) fn drain(&mut self, output: &mut [u8]) -> usize {
        let mut written = 0;
        while let Some(segment) = self.segments.front() {
            written += drain_pending(segment, &mut self.offset, &mut output[written..]);
            if self.offset < segment.len() {
                break;
            }
            self.segments.pop_front();
            self.offset = 0;
        }
        written
    }

    pub(super) fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Returns the memory for the data.
    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.segments.iter().map(Vec::capacity).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{Segments, SEGMENT_SIZE};

    #[test]
    fn a_buffer_is_copied_only_if_it_fits_in_the_last_segment() {
        let mut segments = Segments::new();
        let mut buffer = vec![1; 10];
        segments.push_buffer(&mut buffer, 4).unwrap();
        assert_eq!(buffer.capacity(), 0);

        let mut buffer = vec![2; 10];
        segments.push_buffer(&mut buffer, 6).unwrap();
        assert_eq!(buffer.len(), 10);
        segments.push_buffer(&mut buffer, 1).unwrap();
        assert_eq!(buffer.capacity(), 0);

        let mut output = [0; 20];
        assert_eq!(segments.drain(&mut output), 11);
        assert_eq!(output[..11], [1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2]);
    }

    #[test]
    fn segments_keep_the_order_and_free_what_is_drained() {
        let data: Vec<u8> = (0..3 * SEGMENT_SIZE + 5).map(|i| (i / 7) as u8).collect();
        let mut segments = Segments::new();
        for part in data.chunks(40_000) {
            segments.push(part).unwrap();
        }
        segments.push_front(b"head".to_vec()).unwrap();
        assert_eq!(segments.segments.len(), 5);

        let mut output = vec![0; data.len() + 100];
        assert_eq!(segments.drain(&mut []), 0);
        assert_eq!(segments.drain(&mut output[..4]), 4);
        assert_eq!(&output[..4], b"head");
        assert_eq!(segments.segments.len(), 4);
        assert_eq!(segments.drain(&mut output), data.len());
        assert!(output[..data.len()] == data);
        assert!(segments.is_empty());
    }
}
