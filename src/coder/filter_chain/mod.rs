//! Filter chains between the caller's data and the `LZMA` coders.

#[cfg(test)]
mod tests;

use crate::error::{invalid_option, Error, Result};
use crate::filter::{BranchConverter, BranchMode, DeltaFilter, Filter};
use crate::sdk::OutputQueue;

use super::progress::{Step, StepState};
use super::reserve_exact;

/// Largest number of filters before `LZMA` or `LZMA2`, which is the fourth one.
const MAX_FILTERS: usize = 3;

/// Size of the buffer in which data is converted.
const BUFFER_SIZE: usize = 1 << 14;

/// Enough for the states of all filters and the list of them.
const FILTER_STATES_SIZE: u64 = 1 << 12;

// The coders that own these types implement `Send` by hand, which would hide a field that is not
// `Send`.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<FilterCoder>();
    assert_send::<FilterDecoder>();
};

/// Returns an empty buffer with room for [`BUFFER_SIZE`] bytes.
fn new_buffer() -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reserve_exact(&mut buffer, BUFFER_SIZE)?;
    Ok(buffer)
}

enum Converter {
    Delta {
        filter: Box<DeltaFilter>,
        mode: BranchMode,
    },
    Branch {
        converter: BranchConverter,
        start_offset: u32,
    },
}

/// A filter that gets its input in pieces.
struct ChainedFilter {
    converter: Converter,
    /// Bytes that the converter needs more input for.
    buffer: Vec<u8>,
}

impl ChainedFilter {
    fn new(filter: Filter, mode: BranchMode) -> Result<Self> {
        filter.check()?;
        let converter = match filter {
            Filter::Delta { distance } => Converter::Delta {
                filter: Box::new(DeltaFilter::new(distance)?),
                mode,
            },
            Filter::Branch {
                filter,
                start_offset,
            } => Converter::Branch {
                converter: BranchConverter::try_new(filter, mode, start_offset)?,
                start_offset,
            },
        };
        Ok(Self {
            converter,
            buffer: new_buffer()?,
        })
    }

    fn reset(&mut self) {
        self.buffer.clear();
        match &mut self.converter {
            Converter::Delta { filter, .. } => filter.reset(),
            Converter::Branch {
                converter,
                start_offset,
            } => converter.reset(*start_offset),
        }
    }

    /// Moves input to the buffer and returns the rest.
    fn fill<'a>(&mut self, input: &'a [u8]) -> &'a [u8] {
        let count = input.len().min(BUFFER_SIZE - self.buffer.len());
        let (input, rest) = input.split_at(count);
        self.buffer.extend_from_slice(input);
        rest
    }

    /// Converts as much of the buffer as possible and returns the number of bytes.
    fn convert(&mut self) -> usize {
        match &mut self.converter {
            Converter::Delta { filter, mode } => {
                match mode {
                    BranchMode::Encode => filter.encode_in_place(&mut self.buffer),
                    BranchMode::Decode => filter.decode_in_place(&mut self.buffer),
                }
                self.buffer.len()
            }
            Converter::Branch { converter, .. } => converter.transform_in_place(&mut self.buffer),
        }
    }
}

/// Filters that pass data on to each other. Without filters the data does not change.
pub(crate) struct FilterCoder {
    /// The filters in the order in which data goes through them.
    filters: Vec<ChainedFilter>,
}

impl FilterCoder {
    /// Creates a chain that encodes with `filters` in the given order.
    pub(crate) fn encoder(filters: &[Filter]) -> Result<Self> {
        check_count(filters)?;
        Self::new(filters.iter(), BranchMode::Encode)
    }

    /// Creates a chain that undoes the chain that [`Self::encoder`] makes from the same `filters`.
    fn decoder(filters: &[Filter]) -> Result<Self> {
        check_count(filters)?;
        Self::new(filters.iter().rev(), BranchMode::Decode)
    }

    fn new<'a>(filters: impl Iterator<Item = &'a Filter>, mode: BranchMode) -> Result<Self> {
        let filters = filters
            .map(|filter| ChainedFilter::new(*filter, mode))
            .collect::<Result<_>>()?;
        Ok(Self { filters })
    }

    /// Whether every filter passes on all of its input at once, so that a flush can go through.
    pub(crate) fn supports_sync_flush(&self) -> bool {
        self.filters
            .iter()
            .all(|filter| matches!(filter.converter, Converter::Delta { .. }))
    }

    /// Prepares the filters for a new block or stream.
    pub(crate) fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.reset();
        }
    }

    /// Converts `input` and gives the result to `write`. Returns the number of bytes written.
    pub(crate) fn push(
        &mut self,
        input: &[u8],
        write: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<usize> {
        push_through(&mut self.filters, input, write)
    }

    /// Ends the data and returns the number of bytes written. May be called again.
    ///
    /// The last bytes of a filter, which are too few to convert, stay as they are. They still go
    /// through the filters after it.
    pub(crate) fn finish(&mut self, write: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<usize> {
        let mut written = 0;
        let mut filters = self.filters.as_mut_slice();
        while let Some((filter, rest)) = filters.split_first_mut() {
            written += push_through(rest, &filter.buffer, write)?;
            filter.buffer.clear();
            filters = rest;
        }
        Ok(written)
    }
}

/// Checks the number of filters before `LZMA` or `LZMA2`.
pub(crate) fn check_count(filters: &[Filter]) -> Result<()> {
    if filters.len() > MAX_FILTERS {
        return Err(invalid_option(
            "filters".to_string(),
            format!("expected at most {MAX_FILTERS} filters before LZMA or LZMA2"),
        ));
    }
    Ok(())
}

fn push_through(
    filters: &mut [ChainedFilter],
    mut input: &[u8],
    write: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<usize> {
    let Some((filter, rest)) = filters.split_first_mut() else {
        write(input)?;
        return Ok(input.len());
    };
    let mut written = 0;
    while !input.is_empty() {
        input = filter.fill(input);
        let count = filter.convert();
        written += push_through(rest, &filter.buffer[..count], write)?;
        filter.buffer.drain(..count);
    }
    Ok(written)
}

/// How the data before the filters has ended.
enum DataEnd {
    Finished,
    Failed(Error),
}

/// Undoes a filter chain after an `LZMA` or `LZMA2` decoder.
pub(crate) struct FilterDecoder {
    chain: FilterCoder,
    /// Output of the decoder before the filters.
    buffer: Vec<u8>,
    /// Bytes that have passed all filters.
    ready: OutputQueue,
    /// Set until all bytes before the end are written. An error stays until the next reset.
    end: Option<DataEnd>,
}

impl FilterDecoder {
    /// Creates the filters. Returns `None` if the chain is empty.
    pub(crate) fn new(filters: &[Filter]) -> Result<Option<Self>> {
        if filters.is_empty() {
            return Ok(None);
        }
        let chain = FilterCoder::decoder(filters)?;
        let mut buffer = new_buffer()?;
        buffer.resize(BUFFER_SIZE, 0);
        Ok(Some(Self {
            chain,
            buffer,
            ready: OutputQueue::new(),
            end: None,
        }))
    }

    /// Returns the most memory that `count` filters request.
    pub(crate) fn memory_usage(count: usize) -> u64 {
        if count == 0 {
            return 0;
        }
        // One buffer for each filter, one for the output of the decoder, up to four for the bytes
        // that wait, and one for data that is not aligned for a branch filter.
        (count + 6) as u64 * BUFFER_SIZE as u64 + FILTER_STATES_SIZE
    }

    pub(crate) fn reset(&mut self) {
        self.chain.reset();
        self.ready.clear();
        self.end = None;
    }

    /// Runs `decode`, which makes one SDK call, until `output` is full or there is no more input.
    ///
    /// The bytes that a filter holds back when `decode` fails are lost: without the bytes after them
    /// they cannot be converted.
    pub(crate) fn decode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        mut decode: impl FnMut(&[u8], &mut [u8]) -> Step,
    ) -> Step {
        let mut consumed = 0;
        let mut written = 0;
        let state = loop {
            written += self.ready.drain(&mut output[written..]);
            let has_more = !self.ready.is_empty();
            match &self.end {
                Some(DataEnd::Failed(error)) if has_more => {
                    break StepState::FailedWithOutput(error.clone());
                }
                Some(DataEnd::Failed(error)) => break StepState::Failed(error.clone()),
                Some(DataEnd::Finished) if !has_more => {
                    self.end = None;
                    break StepState::Finished;
                }
                _ if has_more => break StepState::InProgress,
                _ => {}
            }

            let step = decode(&input[consumed..], &mut self.buffer);
            consumed += step.consumed;
            let is_stuck = step.consumed == 0 && step.written == 0;
            self.end = match step.state {
                StepState::Finished => Some(DataEnd::Finished),
                StepState::Failed(error) | StepState::FailedWithOutput(error) => {
                    Some(DataEnd::Failed(error))
                }
                _ if is_stuck => break StepState::InProgress,
                _ => None,
            };
            if let Err(error) = self.convert(step.written) {
                self.end = Some(DataEnd::Failed(error));
            }
        };
        Step {
            consumed,
            written,
            state,
        }
    }

    /// Passes the first `len` bytes of the buffer through the filters.
    fn convert(&mut self, len: usize) -> Result<()> {
        let ready = &mut self.ready;
        let mut write = |bytes: &[u8]| ready.push(bytes);
        self.chain.push(&self.buffer[..len], &mut write)?;
        if matches!(self.end, Some(DataEnd::Finished)) {
            self.chain.finish(&mut write)?;
        }
        Ok(())
    }
}
