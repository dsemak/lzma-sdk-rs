//! Finds the indexes of all streams in a file.

use std::fmt;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::mem;

use crate::coder::{check_memory_limit, fmt_coder};
use crate::error::{Error, Result};
use crate::xz::format::{MAX_SIZE, STREAM_HEADER_SIZE};
use crate::xz::header::{StreamFlags, StreamFooter};
use crate::LzmaAction;

use super::decoder::IndexReader;
use super::file_index::{index_memory, FileIndex, StreamEntry};
use super::list::ChunkedList;

/// Size of the parts in which the decoder reads the file.
const WINDOW_SIZE: usize = 1 << 13;

/// Size of the stream header as a file offset.
const HEADER_SIZE: u64 = STREAM_HEADER_SIZE as u64;

/// Memory for the decoder itself, if it is on the heap.
const BASE_MEMORY: u64 = WINDOW_SIZE as u64 + (1 << 10);

/// What the caller of [`FileInfoDecoder::process`] must do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileInfoStatus {
    /// The decoder has used this number of bytes, which is all of the input. Go on with the bytes that
    /// follow in the file.
    Consumed(usize),
    /// Drop the input and go on with the bytes at this offset from the start of the file.
    Seek(u64),
    /// The index of the file is complete.
    Finished,
}

/// A part of the file that is read in one go.
struct Window {
    bytes: [u8; WINDOW_SIZE],
    /// Offset of the first byte in the file.
    offset: u64,
    len: usize,
    /// Number of bytes that are already there.
    filled: usize,
}

impl Window {
    /// Starts to read `len` bytes, which must be at most [`WINDOW_SIZE`].
    fn start(&mut self, offset: u64, len: usize) {
        self.offset = offset;
        self.len = len;
        self.filled = 0;
    }

    /// Starts to read the bytes before `end`. The header at the start of the file is left out, because
    /// it is read before everything else.
    fn start_before(&mut self, end: u64) {
        let size = end.saturating_sub(HEADER_SIZE).min(WINDOW_SIZE as u64);
        self.start(end - size, size as usize);
    }

    fn is_complete(&self) -> bool {
        self.filled == self.len
    }

    /// Returns the file offset of the next byte that is missing.
    fn next_offset(&self) -> u64 {
        self.offset + self.filled as u64
    }

    fn fill(&mut self, input: &[u8]) {
        let missing = self.bytes.get_mut(self.filled..self.len);
        let missing = missing.unwrap_or_default();
        let count = missing.len().min(input.len());
        let (slots, _) = missing.split_at_mut(count);
        let (bytes, _) = input.split_at(count);
        slots.copy_from_slice(bytes);
        self.filled += count;
    }

    /// Returns the bytes from one file offset to another, or `None` if not all of them are here.
    fn get(&self, start: u64, end: u64) -> Option<&[u8]> {
        let start = usize::try_from(start.checked_sub(self.offset)?).ok()?;
        let end = usize::try_from(end.checked_sub(self.offset)?).ok()?;
        self.bytes.get(..self.filled)?.get(start..end)
    }

    /// Returns all bytes before a file offset. There may be none.
    fn get_before(&self, end: u64) -> &[u8] {
        self.get(self.offset, end).unwrap_or_default()
    }
}

/// The part of the file that comes next. After the first header the decoder goes from the end to the
/// start.
#[derive(Clone, Copy)]
enum Stage {
    /// The header of the first stream, which shows if this is an `.xz` file.
    FirstHeader,
    Padding,
    Footer,
    Index {
        start: u64,
        /// Offset of the next byte for the index reader.
        next: u64,
    },
    Header,
    Finished,
}

/// Decoder that reads the indexes of all streams of a file, without the compressed data.
///
/// It needs only small parts of the file and asks the caller to seek to them. This is what `xz --list`
/// does. [`FileIndex::from_reader`] is simpler for a file that implements [`Read`] and [`Seek`].
pub struct FileInfoDecoder {
    file_size: u64,
    memory_limit: u64,
    /// File offset of the first byte of the next input.
    position: u64,
    total_in: u64,
    error: Option<Error>,
    stage: Stage,
    /// Everything from this file offset on is done.
    end: u64,
    window: Window,
    first_header: Option<StreamFlags>,
    /// Size of the padding after the current stream.
    padding: u64,
    /// The flags in the footer of the current stream.
    footer: Option<StreamFlags>,
    /// The index of the current stream.
    reader: Option<IndexReader>,
    /// The streams that are done. The last one of the file comes first.
    streams: ChunkedList<StreamEntry>,
    block_count: u64,
    uncompressed_size: u64,
    index: Option<FileIndex>,
}

impl FileInfoDecoder {
    /// Creates a decoder. The first input must be the start of the file.
    ///
    /// # Arguments
    ///
    /// * `file_size` - Size of the file in bytes.
    /// * `memory_limit` - The largest number of bytes that the decoder may request. `u64::MAX` means no
    ///   limit.
    pub fn new(file_size: u64, memory_limit: u64) -> Self {
        Self {
            file_size,
            memory_limit,
            position: 0,
            total_in: 0,
            error: None,
            stage: Stage::FirstHeader,
            end: file_size,
            window: Window {
                bytes: [0; WINDOW_SIZE],
                offset: 0,
                len: STREAM_HEADER_SIZE,
                filled: 0,
            },
            first_header: None,
            padding: 0,
            footer: None,
            reader: None,
            streams: ChunkedList::new(),
            block_count: 0,
            uncompressed_size: 0,
            index: None,
        }
    }

    /// Decodes bytes from the current position in the file.
    ///
    /// The position is 0 at first. [`FileInfoStatus::Consumed`] moves it by the number of bytes, and
    /// [`FileInfoStatus::Seek`] sets it. The input may have any size. The decoder does not ask for a
    /// seek if it finds the bytes in `input` or directly after it.
    ///
    /// # Arguments
    ///
    /// * `input` - Bytes of the file from the current position.
    /// * `action` - [`LzmaAction::Finish`] says that the file ends after `input`. The decoder can still
    ///   ask for a seek. It is enough to use this when a read returns no more bytes.
    ///
    /// # Errors
    ///
    /// - [`Error::NoArchive`] if the file does not start like an `.xz` file or has less than 12 bytes
    /// - [`Error::Data`] if a header, a footer or an index is damaged, or if they do not fit together
    ///   or to the file size
    /// - [`Error::Unsupported`] if a stream has flags that are not known
    /// - [`Error::Mem`] if there is not enough memory
    ///
    /// After one of them every call returns the same error. The errors that follow do not change the
    /// decoder and leave the position where it was:
    ///
    /// - [`Error::MemoryLimit`] if the indexes together need more memory than the limit. This is found
    ///   before memory is allocated for the blocks of an index. Go on after [`Self::set_memory_limit`]
    ///   with the same input
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`] if the file is shorter than its size. A call that
    ///   still uses input returns [`FileInfoStatus::Consumed`], and the next one with no input returns
    ///   this error
    /// - [`Error::Param`] for an action that only encoders have
    pub fn process(&mut self, input: &[u8], action: LzmaAction) -> Result<FileInfoStatus> {
        if action.is_flush() {
            return Err(Error::Param);
        }
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.is_finished() {
            return Ok(FileInfoStatus::Finished);
        }
        let status = match self.decode(input) {
            Ok(status) => status,
            Err(error) => {
                if !matches!(error, Error::MemoryLimit { .. }) {
                    self.error = Some(error.clone());
                }
                return Err(error);
            }
        };
        match status {
            FileInfoStatus::Consumed(0) if action.is_finish() => return Err(Error::InputEof),
            FileInfoStatus::Consumed(count) => self.position += count as u64,
            FileInfoStatus::Seek(offset) => self.position = offset,
            FileInfoStatus::Finished => {}
        }
        self.total_in += input.len() as u64;
        Ok(status)
    }

    /// Returns `true` once the index of the file is complete.
    pub fn is_finished(&self) -> bool {
        self.index.is_some()
    }

    /// Returns the index of the file when the decoder has finished.
    pub fn index(&self) -> Option<&FileIndex> {
        self.index.as_ref()
    }

    /// Returns the index of the file when the decoder has finished.
    pub fn into_index(self) -> Option<FileIndex> {
        self.index
    }

    /// Returns the size of the file that was passed to [`Self::new`].
    pub fn file_size(&self) -> u64 {
        self.file_size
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

    /// Returns how much memory in bytes the decoder needs for the indexes that it has found so far.
    ///
    /// After [`Error::MemoryLimit`] this is the smallest limit that is enough to go on. The number does
    /// not include the overhead of the system allocator.
    pub fn memory_usage(&self) -> u64 {
        match (&self.reader, &self.index) {
            (Some(reader), _) => self.memory_with(1, reader.block_count()),
            (None, Some(index)) => {
                index_memory(index.stream_count(), index.block_count()).saturating_add(BASE_MEMORY)
            }
            (None, None) => self.memory_with(0, 0),
        }
    }

    /// Returns the number of bytes in all input so far. Bytes that the decoder did not need count,
    /// too.
    pub fn total_in(&self) -> u64 {
        self.total_in
    }

    /// Returns the memory for the finished streams and these additional ones.
    fn memory_with(&self, stream_count: u64, block_count: u64) -> u64 {
        let stream_count = self.streams.len() as u64 + stream_count;
        index_memory(stream_count, self.block_count.saturating_add(block_count))
            .saturating_add(BASE_MEMORY)
    }

    fn decode(&mut self, input: &[u8]) -> Result<FileInfoStatus> {
        if self.file_size < HEADER_SIZE {
            return Err(Error::NoArchive);
        }
        loop {
            if !self.window.is_complete() {
                let offset = self.window.next_offset();
                let Some(input_part) = self.input_at(input, offset) else {
                    return Ok(FileInfoStatus::Seek(offset));
                };
                self.window.fill(input_part);
                if !self.window.is_complete() {
                    return Ok(FileInfoStatus::Consumed(input.len()));
                }
            }
            match self.stage {
                Stage::FirstHeader => self.read_first_header()?,
                Stage::Padding => self.read_padding()?,
                Stage::Footer => self.read_footer()?,
                Stage::Index { start, next } => {
                    if let Some(status) = self.read_index(input, start, next)? {
                        return Ok(status);
                    }
                }
                Stage::Header => self.read_header()?,
                Stage::Finished => return Ok(FileInfoStatus::Finished),
            }
        }
    }

    /// Returns the input from this file offset on. There is none if the offset is directly after the
    /// input, and `None` means that the caller must seek.
    fn input_at<'a>(&self, input: &'a [u8], offset: u64) -> Option<&'a [u8]> {
        let skipped = offset.checked_sub(self.position)?;
        input.get(usize::try_from(skipped).ok()?..)
    }

    fn read_first_header(&mut self) -> Result<()> {
        let header = self.window.get(0, HEADER_SIZE);
        let header = header.and_then(|header| header.first_chunk());
        self.first_header = Some(StreamFlags::parse_header(header.ok_or(Error::Data)?)?);
        if self.file_size > MAX_SIZE || self.file_size % 4 != 0 {
            return Err(Error::Data);
        }
        self.stage = Stage::Padding;
        Ok(())
    }

    /// Checks that a stream with a header and a footer fits before the current end.
    fn check_end(&self) -> Result<()> {
        if self.end < 2 * HEADER_SIZE {
            return Err(Error::Data);
        }
        Ok(())
    }

    /// Looks for the start of the padding.
    fn read_padding(&mut self) -> Result<()> {
        self.check_end()?;
        let bytes = self.window.get_before(self.end);
        if bytes.is_empty() {
            self.window.start_before(self.end);
            return Ok(());
        }
        let zeros = bytes.iter().rev().take_while(|byte| **byte == 0).count();
        let is_start_found = zeros != bytes.len();
        self.end -= zeros as u64;
        self.padding += zeros as u64;
        if is_start_found {
            if self.padding % 4 != 0 {
                return Err(Error::Data);
            }
            self.check_end()?;
            self.stage = Stage::Footer;
        }
        Ok(())
    }

    fn read_footer(&mut self) -> Result<()> {
        let footer_start = self.end - HEADER_SIZE;
        let footer = self.window.get(footer_start, self.end);
        let Some(footer) = footer.and_then(|footer| footer.first_chunk()) else {
            self.window.start_before(self.end);
            return Ok(());
        };
        let footer = StreamFooter::parse(footer)?;
        let start = footer_start
            .checked_sub(footer.index_size())
            .filter(|start| *start >= HEADER_SIZE)
            .ok_or(Error::Data)?;

        self.footer = Some(footer.flags());
        self.end = footer_start;
        self.reader = Some(IndexReader::new(footer.index_size()));
        self.stage = Stage::Index { start, next: start };
        // A longer index goes from the input to the reader.
        let is_small = footer.index_size() <= WINDOW_SIZE as u64;
        if is_small && self.window.get(start, footer_start).is_none() {
            self.window.start_before(footer_start);
        }
        Ok(())
    }

    /// Reads the index from the window or from `input`. Returns `None` if it is complete.
    fn read_index(
        &mut self,
        input: &[u8],
        start: u64,
        next: u64,
    ) -> Result<Option<FileInfoStatus>> {
        let Some(mut reader) = self.reader.take() else {
            return Err(Error::Data);
        };
        let bytes = match self.window.get(next, self.end) {
            Some(bytes) => bytes,
            None => {
                let Some(input) = self.input_at(input, next) else {
                    self.reader = Some(reader);
                    return Ok(Some(FileInfoStatus::Seek(next)));
                };
                let left = usize::try_from(self.end - next).unwrap_or(usize::MAX);
                input.get(..left).unwrap_or(input)
            }
        };
        let mut rest = bytes;
        let result = reader.read(&mut rest, |block_count| {
            check_memory_limit(self.memory_with(1, block_count), self.memory_limit)
        });
        let next = next + (bytes.len() - rest.len()) as u64;
        self.stage = Stage::Index { start, next };
        let blocks_size = reader.stream().totals.blocks_size;
        self.reader = Some(reader);

        // The footer must have the real size of the index.
        match (result?, next == self.end) {
            (true, true) => {}
            (false, false) => return Ok(Some(FileInfoStatus::Consumed(input.len()))),
            _ => return Err(Error::Data),
        }
        let header_start = start
            .checked_sub(HEADER_SIZE)
            .and_then(|blocks_start| blocks_start.checked_sub(blocks_size))
            .ok_or(Error::Data)?;
        if header_start != 0 && header_start < HEADER_SIZE {
            return Err(Error::Data);
        }
        self.end = header_start + HEADER_SIZE;
        self.stage = Stage::Header;
        if header_start != 0 && self.window.get(header_start, self.end).is_none() {
            self.window.start_before(self.end);
        }
        Ok(None)
    }

    /// Compares the header with the footer and adds the stream.
    fn read_header(&mut self) -> Result<()> {
        let header_start = self.end - HEADER_SIZE;
        let header = if header_start == 0 {
            self.first_header
        } else {
            let header = self.window.get(header_start, self.end);
            let header = header.and_then(|header| header.first_chunk());
            // The start of the file has shown that this is an `.xz` file.
            let flags = StreamFlags::parse_header(header.ok_or(Error::Data)?);
            Some(flags.map_err(|error| match error {
                Error::NoArchive => Error::Data,
                error => error,
            })?)
        };
        if header != self.footer {
            return Err(Error::Data);
        }

        let reader = self.reader.take().ok_or(Error::Data)?;
        let mut stream = reader.into_stream();
        stream.check_id = header.map(StreamFlags::check_id);
        stream.padding = self.padding;
        let block_count = self.block_count + stream.totals.count;
        let uncompressed_size = self
            .uncompressed_size
            .saturating_add(stream.totals.uncompressed_size);
        if uncompressed_size > MAX_SIZE {
            return Err(Error::Data);
        }
        self.streams.push(stream, 0)?;
        self.block_count = block_count;
        self.uncompressed_size = uncompressed_size;

        self.padding = 0;
        self.end = header_start;
        self.stage = Stage::Padding;
        if header_start == 0 {
            let streams = mem::take(&mut self.streams);
            self.index = Some(FileIndex::from_reversed(streams));
            self.stage = Stage::Finished;
        }
        Ok(())
    }
}

impl fmt::Debug for FileInfoDecoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in, 0);
        fmt_coder(formatter, "FileInfoDecoder", totals, self.is_finished())
    }
}

impl FileIndex {
    /// Reads the index of a whole `.xz` file with [`FileInfoDecoder`].
    ///
    /// The position of `reader` does not matter and is not restored.
    ///
    /// # Arguments
    ///
    /// * `reader` - The file.
    /// * `memory_limit` - The memory limit of the decoder in bytes. `u64::MAX` means no limit.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if `reader` fails, and the errors of [`FileInfoDecoder::process`] if
    /// something is wrong with the file.
    pub fn from_reader<R: Read + Seek>(mut reader: R, memory_limit: u64) -> Result<Self> {
        let file_size = seek(&mut reader, SeekFrom::End(0))?;
        seek(&mut reader, SeekFrom::Start(0))?;
        let mut decoder = FileInfoDecoder::new(file_size, memory_limit);
        let mut buffer = [0_u8; WINDOW_SIZE];
        loop {
            let len = match reader.read(&mut buffer) {
                Ok(len) => len,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(error.kind(), "read file")),
            };
            let action = if len == 0 {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            // A wrong reader can return more than there is room for.
            let input = buffer
                .get(..len)
                .ok_or_else(|| io_error(ErrorKind::InvalidData, "read file"))?;
            if let FileInfoStatus::Seek(offset) = decoder.process(input, action)? {
                seek(&mut reader, SeekFrom::Start(offset))?;
            }
            if decoder.is_finished() {
                return decoder.into_index().ok_or(Error::Fail);
            }
        }
    }
}

fn seek(reader: &mut impl Seek, position: SeekFrom) -> Result<u64> {
    reader
        .seek(position)
        .map_err(|error| io_error(error.kind(), "seek in file"))
}

fn io_error(kind: ErrorKind, context: &str) -> Error {
    Error::Io {
        kind,
        context: context.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::{FileInfoDecoder, FileInfoStatus, BASE_MEMORY};
    use crate::testing::alloc::{measure_memory, with_allocations};
    use crate::{Error, FileIndex, LzmaAction, Result};

    /// Returns a file of streams with these numbers of blocks. The blocks have 8 zeros and no output.
    fn file(block_counts: &[u64]) -> Vec<u8> {
        let mut file = Vec::new();
        for block_count in block_counts {
            let mut index = FileIndex::new();
            index.add_stream().unwrap();
            for _ in 0..*block_count {
                index.add_block(5, 0).unwrap();
            }
            let field = index.to_index_field().unwrap();
            let flags = [0, 1];
            let footer = [&(field.len() as u32 / 4 - 1).to_le_bytes()[..], &flags].concat();
            file.extend_from_slice(b"\xfd7zXZ\0");
            file.extend_from_slice(&flags);
            file.extend_from_slice(&crate::crc32(&flags).to_le_bytes());
            file.resize(file.len() + 8 * *block_count as usize, 0);
            file.extend_from_slice(&field);
            file.extend_from_slice(&crate::crc32(&footer).to_le_bytes());
            file.extend_from_slice(&footer);
            file.extend_from_slice(b"YZ");
        }
        file
    }

    fn decode(file: &[u8], memory_limit: u64) -> Result<Box<FileInfoDecoder>> {
        let mut decoder = Box::new(FileInfoDecoder::new(file.len() as u64, memory_limit));
        let status = decoder.process(file, LzmaAction::Finish)?;
        assert_eq!(status, FileInfoStatus::Finished);
        Ok(decoder)
    }

    #[test]
    fn the_memory_usage_is_the_most_that_the_decoder_requests() {
        assert!(size_of::<FileInfoDecoder>() as u64 <= BASE_MEMORY);
        for block_counts in [
            vec![0],
            vec![1],
            vec![20_000],
            vec![5000, 0, 1, 10_000, 4096],
            vec![0; 10_000],
            vec![1; 10_000],
        ] {
            let file = file(&block_counts);
            let (decoder, used) = measure_memory(|| decode(&file, u64::MAX).unwrap());
            let usage = decoder.memory_usage();
            let context = format!("{} streams: {used} of {usage}", block_counts.len());
            assert!(used <= usage, "{context}");
            assert!(usage <= 2 * used, "{context}");
            assert!(decode(&file, usage).is_ok(), "{context}");

            let limit = usage - 1;
            let (result, used) = measure_memory(|| decode(&file, limit).err());
            let required = usage;
            assert_eq!(result, Some(Error::MemoryLimit { required, limit }));
            assert!(used <= limit, "{context}, {used} over the limit");
        }
    }

    #[test]
    fn a_failed_allocation_is_kept() {
        let file = file(&[1, 2, 3]);
        // The blocks of each stream and three times the list of streams.
        for count in 0..6 {
            let mut decoder = FileInfoDecoder::new(file.len() as u64, u64::MAX);
            let result = with_allocations(count, || decoder.process(&file, LzmaAction::Run));
            assert_eq!(result, Err(Error::Mem), "{count} allocations");
            let result = decoder.process(&file, LzmaAction::Run);
            assert_eq!(result, Err(Error::Mem));
        }
        assert!(with_allocations(6, || decode(&file, u64::MAX)).is_ok());
    }
}
