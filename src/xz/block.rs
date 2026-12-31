//! Decodes one block: the compressed data, the padding and the check.

use std::mem;

use crate::chain::FilterDecoder;
use crate::decode::{FieldBuffer, Step, StepState};
use crate::error::{Error, Result};
use crate::lzma2::{decoder_memory, SdkDecoder};
use crate::Filter;

use super::container::{check_size, padding_size, BlockCheck, MAX_SIZE};
use super::index::Record;
use super::parse::{max_compressed_size, BlockHeader};
use super::Check;

/// Largest size of a check.
const MAX_CHECK_SIZE: usize = 64;

/// Decodes the compressed data of a block. It keeps its memory for the next block.
pub(super) struct DataDecoder {
    lzma2: SdkDecoder,
    filters: Option<FilterDecoder>,
    /// The list for which `filters` was made.
    filter_list: Vec<Filter>,
    memory_usage: u64,
}

impl DataDecoder {
    /// Creates a decoder that has not allocated any memory.
    pub(super) fn new() -> Self {
        Self {
            lzma2: SdkDecoder::new(),
            filters: None,
            filter_list: Vec::new(),
            memory_usage: 0,
        }
    }

    /// Returns the most memory that a decoder needs for the block with this header.
    pub(super) fn required_memory(header: &BlockHeader) -> u64 {
        decoder_memory(header.dict_size) + FilterDecoder::memory_usage(header.filters.len())
    }

    /// Returns the memory that the decoder holds, as [`Self::required_memory`] counts it.
    pub(super) fn memory_usage(&self) -> u64 {
        self.memory_usage
    }

    /// Prepares the decoder for the block with this header. After an error it holds no memory.
    fn start(&mut self, header: &BlockHeader) -> Result<()> {
        self.allocate(header).inspect_err(|_| *self = Self::new())
    }

    fn allocate(&mut self, header: &BlockHeader) -> Result<()> {
        // The old filters and then the old dictionary go before anything new is allocated, so that the
        // decoder never needs memory for two blocks.
        if self.filter_list != header.filters {
            self.filters = None;
        }
        self.lzma2.start(header.property)?;
        match &mut self.filters {
            Some(filters) => filters.reset(),
            None => self.filters = FilterDecoder::new(&header.filters)?,
        }
        self.filter_list.clone_from(&header.filters);
        self.memory_usage = Self::required_memory(header);
        Ok(())
    }

    fn decode(&mut self, input: &[u8], output: &mut [u8]) -> Step {
        let lzma2 = &mut self.lzma2;
        match &mut self.filters {
            Some(filters) => {
                filters.decode(input, output, |input, output| lzma2.decode(input, output))
            }
            None => lzma2.decode(input, output),
        }
    }
}

enum Phase {
    Data,
    Padding { left: usize },
    Check,
}

/// The state of a block after its header.
pub(super) struct BlockDecoder {
    phase: Phase,
    header_size: u64,
    /// Sizes from the header.
    expected_compressed: Option<u64>,
    expected_uncompressed: Option<u64>,
    compressed: u64,
    uncompressed: u64,
    /// How much compressed and uncompressed data may still follow.
    compressed_left: u64,
    uncompressed_left: u64,
    check: BlockCheck,
    check_size: usize,
    check_field: FieldBuffer<MAX_CHECK_SIZE>,
}

impl BlockDecoder {
    /// Starts a block and prepares `data` for it.
    ///
    /// The check is not verified if `is_check_ignored` is set or the stream has a reserved check ID.
    pub(super) fn new(
        header: &BlockHeader,
        is_check_ignored: bool,
        data: &mut DataDecoder,
    ) -> Result<Self> {
        data.start(header)?;
        let check_id = header.check_id;
        let check = Check::from_id(check_id)
            .filter(|_| !is_check_ignored)
            .unwrap_or(Check::None);
        Ok(Self {
            phase: Phase::Data,
            header_size: header.size,
            expected_compressed: header.compressed_size,
            expected_uncompressed: header.uncompressed_size,
            compressed: 0,
            uncompressed: 0,
            compressed_left: header
                .compressed_size
                .unwrap_or_else(|| max_compressed_size(header.size, check_id)),
            uncompressed_left: header.uncompressed_size.unwrap_or(MAX_SIZE),
            check: BlockCheck::new(check),
            check_size: check_size(check_id),
            check_field: FieldBuffer::new(),
        })
    }

    /// Decodes a part of the block. `data` must be the decoder that was passed to [`Self::new`].
    ///
    /// [`StepState::Finished`] means that the block has ended and all its output is written.
    pub(super) fn decode(
        &mut self,
        data: &mut DataDecoder,
        input: &[u8],
        output: &mut [u8],
    ) -> Step {
        let mut step = Step {
            consumed: 0,
            written: 0,
            state: StepState::Finished,
        };
        if matches!(self.phase, Phase::Data) {
            step = self.decode_data(data, input, output);
        }
        if step.state == StepState::Finished {
            let mut rest = &input[step.consumed..];
            step.state = match self.read_end(&mut rest) {
                Ok(true) => StepState::Finished,
                Ok(false) => StepState::InProgress,
                Err(error) => StepState::Failed(error),
            };
            step.consumed = input.len() - rest.len();
        }
        step
    }

    /// Returns the sizes of the block. They are complete after [`Self::decode`] has finished.
    pub(super) fn record(&self) -> Record {
        Record {
            unpadded_size: self.header_size + self.compressed + self.check_size as u64,
            uncompressed_size: self.uncompressed,
        }
    }

    fn decode_data(&mut self, data: &mut DataDecoder, input: &[u8], output: &mut [u8]) -> Step {
        let mut consumed = 0;
        let mut written = 0;
        let state = loop {
            let rest = &input[consumed..];
            let rest = &rest[..limit_len(rest.len(), self.compressed_left)];

            // After the size from the header, one more byte of output shows that the size is wrong.
            let is_output_complete = self.uncompressed_left == 0;
            let mut extra = [0_u8];
            let room = if is_output_complete {
                &mut extra
            } else {
                let room = &mut output[written..];
                let room_len = limit_len(room.len(), self.uncompressed_left);
                &mut room[..room_len]
            };
            if room.is_empty() {
                break StepState::OutputFull;
            }

            let step = data.decode(rest, room);
            consumed += step.consumed;
            self.compressed += step.consumed as u64;
            self.compressed_left -= step.consumed as u64;
            if is_output_complete && step.written != 0 {
                break StepState::Failed(Error::Data);
            }
            self.check.update(&room[..step.written]);
            written += step.written;
            self.uncompressed += step.written as u64;
            self.uncompressed_left -= step.written as u64;

            match step.state {
                StepState::InProgress if step.consumed != 0 || step.written != 0 => {}
                StepState::InProgress if consumed == input.len() && self.compressed_left != 0 => {
                    break StepState::InProgress;
                }
                // The data goes on after the size from the header. SDK 9.20 and 16.04 also stop here
                // when an LZMA2 chunk needs more input than its own header says.
                StepState::InProgress => break StepState::Failed(Error::Data),
                StepState::Finished => break self.end_data(),
                state => break state,
            }
        };
        Step {
            consumed,
            written,
            state,
        }
    }

    /// Compares the sizes at the end of the data with the header.
    fn end_data(&mut self) -> StepState {
        let is_wrong = |expected: Option<u64>, size| expected.is_some_and(|value| value != size);
        if is_wrong(self.expected_compressed, self.compressed)
            || is_wrong(self.expected_uncompressed, self.uncompressed)
        {
            return StepState::Failed(Error::Data);
        }
        self.phase = Phase::Padding {
            left: padding_size(self.compressed),
        };
        StepState::Finished
    }

    /// Reads the padding and the check. Returns `true` if they are complete.
    fn read_end(&mut self, input: &mut &[u8]) -> Result<bool> {
        if let Phase::Padding { left } = &mut self.phase {
            let (padding, rest) = input.split_at(input.len().min(*left));
            if padding.iter().any(|byte| *byte != 0) {
                return Err(Error::Data);
            }
            *input = rest;
            *left -= padding.len();
            if *left != 0 {
                return Ok(false);
            }
            self.phase = Phase::Check;
        }

        let Some(stored) = self.check_field.fill(input, self.check_size) else {
            return Ok(false);
        };
        let check = mem::replace(&mut self.check, BlockCheck::None);
        if !check.matches(stored) {
            return Err(Error::Crc);
        }
        Ok(true)
    }
}

/// Returns the smaller one of a buffer length and a limit.
fn limit_len(len: usize, limit: u64) -> usize {
    usize::try_from(limit).map_or(len, |limit| len.min(limit))
}
