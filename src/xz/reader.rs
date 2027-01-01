//! Reads the container of `.xz` files.
//!
//! The parts of a stream have their own modules.

use std::mem;

use crate::coder::{check_memory_limit, FieldBuffer, StepState, BASE_MEMORY};
use crate::error::{Error, Result};
use crate::{CheckNotice, DecoderOptions};

use super::block::{BlockDecoder, DataDecoder};
use super::format::{MAX_BLOCK_HEADER_SIZE, STREAM_HEADER_SIZE};
use super::header::{
    block_header_size, parse_block_header, BlockHeader, StreamFlags, StreamFooter,
};
use super::index::{IndexCheck, Record};

/// The part of the input that comes next.
// A decoder has only one stage, so its size does not matter.
#[allow(clippy::large_enum_variant)]
enum Stage {
    StreamHeader {
        is_first: bool,
    },
    /// A block or the index, which differ in the first byte.
    BlockOrIndex,
    BlockHeader {
        size: usize,
    },
    /// A block whose header was read, but which needs memory.
    BlockStart(BlockHeader),
    Block(BlockDecoder),
    Index,
    StreamFooter,
    /// Holds the number of padding bytes so far, modulo four.
    StreamPadding(usize),
    End,
}

/// Why [`Container::next`] has returned.
pub(super) enum Event {
    /// A block header has been read. The next call returns this again until the block is started or
    /// taken.
    Block,
    /// The next call reads the index.
    Index,
    /// The input or the output has ended, or the caller must know something.
    Stopped(StepState),
}

/// The parser of the streams.
pub(super) struct Container {
    stage: Stage,
    /// The header or footer that is being read.
    field: FieldBuffer<MAX_BLOCK_HEADER_SIZE>,
    /// The flags of the last stream header.
    flags: Option<StreamFlags>,
    index: IndexCheck,
    data: DataDecoder,
    notice: Option<CheckNotice>,
}

impl Container {
    pub(super) fn new() -> Self {
        Self {
            stage: Stage::StreamHeader { is_first: true },
            field: FieldBuffer::new(),
            flags: None,
            index: IndexCheck::new(),
            data: DataDecoder::new(),
            notice: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.stage = Stage::StreamHeader { is_first: true };
        self.field.clear();
        self.flags = None;
        self.notice = None;
    }

    pub(super) fn memory_usage(&self) -> u64 {
        match &self.stage {
            Stage::BlockStart(header) => required_memory(header),
            _ => BASE_MEMORY + self.data.memory_usage(),
        }
    }

    /// Returns the memory of the last block that [`Self::start_block`] has prepared.
    pub(super) fn data_memory_usage(&self) -> u64 {
        self.data.memory_usage()
    }

    /// Returns why the last call of [`Self::next`] has stopped after a stream header.
    pub(super) fn notice(&self) -> Option<CheckNotice> {
        self.notice
    }

    pub(super) fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// Returns the check ID of the last stream header.
    pub(super) fn check_id(&self) -> Option<u8> {
        self.flags.map(|flags| flags.check_id())
    }

    /// Goes on until there is something that the caller must know or do.
    ///
    /// Moves `input` to the bytes that are left. `written` is the number of bytes in `output`, and the
    /// call adds to it.
    pub(super) fn next(
        &mut self,
        options: &DecoderOptions,
        input: &mut &[u8],
        output: &mut [u8],
        written: &mut usize,
        is_last_input: bool,
    ) -> Event {
        loop {
            if let Stage::Block(block) = &mut self.stage {
                let step = block.decode(&mut self.data, input, &mut output[*written..]);
                *input = &input[step.consumed..];
                *written += step.written;
                if step.state != StepState::Finished {
                    return Event::Stopped(step.state);
                }
                if let Err(error) = self.index.add_block(block.record()) {
                    return Event::Stopped(StepState::Failed(error));
                }
                self.stage = Stage::BlockOrIndex;
            }
            match self.read_field(options, input, is_last_input) {
                Ok(None) => {}
                Ok(Some(event)) => return event,
                Err(error) => return Event::Stopped(StepState::Failed(error)),
            }
        }
    }

    /// Returns the header after [`Event::Block`], until the block is started or taken.
    pub(super) fn block_header(&self) -> Option<&BlockHeader> {
        match &self.stage {
            Stage::BlockStart(header) => Some(header),
            _ => None,
        }
    }

    /// Prepares to decode the block with [`Self::next`]. After an error the header is still there.
    pub(super) fn start_block(
        &mut self,
        options: &DecoderOptions,
    ) -> std::result::Result<(), StepState> {
        let Stage::BlockStart(header) = &self.stage else {
            return Ok(());
        };
        check_memory_limit(required_memory(header), options.memory_limit)
            .map_err(StepState::Blocked)?;
        let block = BlockDecoder::new(header, options.ignore_check, &mut self.data)
            .map_err(StepState::Failed)?;
        self.stage = Stage::Block(block);
        Ok(())
    }

    /// Frees the memory of the last block that [`Self::start_block`] has prepared. The block must have
    /// ended.
    pub(super) fn free_data(&mut self) {
        self.data = DataDecoder::new();
    }

    /// Hands the block to the caller, who decodes the data after the header and then calls
    /// [`Self::add_block`].
    pub(super) fn take_block(&mut self) -> Option<BlockHeader> {
        self.block_header()?;
        match mem::replace(&mut self.stage, Stage::BlockOrIndex) {
            Stage::BlockStart(header) => Some(header),
            _ => None,
        }
    }

    /// Adds a block that the caller has decoded. The order must be that of the file.
    pub(super) fn add_block(&mut self, block: Record) -> Result<()> {
        self.index.add_block(block)
    }

    /// Returns whether the index comes next or has been started. All blocks must have been added then.
    pub(super) fn is_at_index(&self) -> bool {
        matches!(self.stage, Stage::Index)
    }

    /// Reads the field of the current stage, which has no output. Returns `None` if the next stage can
    /// start.
    fn read_field(
        &mut self,
        options: &DecoderOptions,
        input: &mut &[u8],
        is_last_input: bool,
    ) -> Result<Option<Event>> {
        const NEEDS_INPUT: Result<Option<Event>> = Ok(Some(Event::Stopped(StepState::InProgress)));

        // All stages after the stream header have the flags.
        let check_id = self.flags.map_or(0, |flags| flags.check_id());
        self.stage = match &mut self.stage {
            Stage::StreamHeader { is_first } => {
                let header = self.field.fill(input, STREAM_HEADER_SIZE);
                let Some(header) = header.and_then(|header| header.first_chunk()) else {
                    return NEEDS_INPUT;
                };
                let flags = StreamFlags::parse_header(header).map_err(|error| match error {
                    // The file is an `.xz` file, but something else follows after a stream.
                    Error::NoArchive if !*is_first => Error::Data,
                    error => error,
                })?;
                self.flags = Some(flags);
                self.index = IndexCheck::new();
                self.stage = Stage::BlockOrIndex;
                self.notice = options.check_notice(flags.check_id());
                return Ok(self.notice.map(|_| Event::Stopped(StepState::Paused)));
            }
            Stage::BlockOrIndex => {
                let Some(first) = input.first() else {
                    return NEEDS_INPUT;
                };
                match block_header_size(*first) {
                    Some(size) => Stage::BlockHeader { size },
                    None => {
                        self.stage = Stage::Index;
                        return Ok(Some(Event::Index));
                    }
                }
            }
            Stage::BlockHeader { size } => {
                let Some(header) = self.field.fill(input, *size) else {
                    return NEEDS_INPUT;
                };
                self.stage = Stage::BlockStart(parse_block_header(header, check_id)?);
                return Ok(Some(Event::Block));
            }
            Stage::BlockStart(_) => return Ok(Some(Event::Block)),
            Stage::Block(_) => return Ok(None),
            Stage::Index => {
                if !self.index.read(input)? {
                    return NEEDS_INPUT;
                }
                Stage::StreamFooter
            }
            Stage::StreamFooter => {
                let footer = self.field.fill(input, STREAM_HEADER_SIZE);
                let Some(footer) = footer.and_then(|footer| footer.first_chunk()) else {
                    return NEEDS_INPUT;
                };
                let footer = StreamFooter::parse(footer)?;
                if footer.index_size() != self.index.index_size()
                    || Some(footer.flags()) != self.flags
                {
                    return Err(Error::Data);
                }
                if options.concatenated {
                    Stage::StreamPadding(0)
                } else {
                    Stage::End
                }
            }
            Stage::StreamPadding(len) => {
                let zeros = input.iter().take_while(|byte| **byte == 0).count();
                *input = input.split_at(zeros).1;
                *len = (*len + zeros % 4) % 4;
                let is_complete = *len == 0;
                match (input.is_empty(), is_last_input) {
                    (true, false) => return NEEDS_INPUT,
                    _ if !is_complete => return Err(Error::Data),
                    (true, true) => Stage::End,
                    (false, _) => Stage::StreamHeader { is_first: false },
                }
            }
            Stage::End => return Ok(Some(Event::Stopped(StepState::Finished))),
        };
        Ok(None)
    }
}

/// Returns the memory that a [`Decoder`](super::Decoder) needs for a block with this header.
pub(super) fn required_memory(header: &BlockHeader) -> u64 {
    BASE_MEMORY + DataDecoder::required_memory(header)
}
