//! Filters that change the data before `LZMA2`.

use crate::error::{Error, Result};
use crate::stream::InputQueue;
use crate::{BranchConverter, BranchFilter, BranchMode, DeltaFilter};

use super::container::FilterFlags;
use super::Filter;

/// Size of the buffer in which data is converted.
const BUFFER_SIZE: usize = 1 << 14;

enum Converter {
    Delta(Box<DeltaFilter>),
    Branch(BranchConverter),
}

/// A filter that gets its input in pieces.
pub(crate) struct PreFilter {
    converter: Converter,
    /// Bytes that the converter needs more input for.
    buffer: Vec<u8>,
}

impl PreFilter {
    /// Creates the filter and adds it to `flags`. Returns `None` for [`Filter::None`].
    pub(crate) fn new(filter: Filter, flags: &mut FilterFlags) -> Result<Option<Self>> {
        let (id, branch_filter) = match filter {
            Filter::None => return Ok(None),
            Filter::Delta { distance } => {
                let converter = Converter::Delta(Box::new(DeltaFilter::new(distance)?));
                flags.push(3, &[(distance - 1) as u8]);
                return Self::with_converter(converter).map(Some);
            }
            Filter::X86 => (4, BranchFilter::X86),
            Filter::PowerPc => (5, BranchFilter::PowerPc),
            Filter::IA64 => (6, BranchFilter::Ia64),
            Filter::Arm => (7, BranchFilter::Arm),
            Filter::ArmThumb => (8, BranchFilter::ArmThumb),
            Filter::Sparc => (9, BranchFilter::Sparc),
            Filter::Arm64 => (10, BranchFilter::Arm64),
            Filter::RiscV => (11, BranchFilter::RiscV),
        };
        let converter = BranchConverter::try_new(branch_filter, BranchMode::Encode, 0)?;
        flags.push(id, &[]);
        Self::with_converter(Converter::Branch(converter)).map(Some)
    }

    fn with_converter(converter: Converter) -> Result<Self> {
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(BUFFER_SIZE)
            .map_err(|_| Error::Mem)?;
        Ok(Self { converter, buffer })
    }

    /// Prepares the filter for a new block.
    pub(crate) fn reset(&mut self) {
        self.buffer.clear();
        match &mut self.converter {
            Converter::Delta(filter) => filter.reset(),
            Converter::Branch(converter) => converter.reset(0),
        }
    }

    /// Converts `input` and returns the number of bytes added to `queue`.
    pub(crate) fn push(&mut self, mut input: &[u8], queue: &mut InputQueue) -> Result<usize> {
        let mut queued = 0;
        while !input.is_empty() {
            let count = input.len().min(BUFFER_SIZE - self.buffer.len());
            self.buffer.extend_from_slice(&input[..count]);
            input = &input[count..];
            queued += self.convert(queue)?;
        }
        Ok(queued)
    }

    /// Ends the block and returns the number of bytes added to `queue`. The last bytes, which are too
    /// few to convert, stay as they are.
    pub(crate) fn finish(&mut self, queue: &mut InputQueue) -> Result<usize> {
        let queued = self.buffer.len();
        queue.push(&self.buffer)?;
        self.buffer.clear();
        Ok(queued)
    }

    /// Converts as much of the buffer as possible and moves it to `queue`.
    fn convert(&mut self, queue: &mut InputQueue) -> Result<usize> {
        let count = match &mut self.converter {
            Converter::Delta(filter) => {
                filter.encode_in_place(&mut self.buffer);
                self.buffer.len()
            }
            Converter::Branch(converter) => converter.transform_in_place(&mut self.buffer),
        };
        queue.push(&self.buffer[..count])?;
        self.buffer.drain(..count);
        Ok(count)
    }
}
