//! Incremental `XZ` decoder.
//!
//! It reads the container. The parts of a stream have their own modules.

use std::fmt;

use crate::decode::{Progress, Step, StepState};
use crate::error::{Error, Result};
use crate::{fmt_coder, LzmaAction};

use super::block::{BlockDecoder, DataDecoder};
use super::container::{MAX_BLOCK_HEADER_SIZE, STREAM_HEADER_SIZE};
use super::decoder_options::DecoderOptions;
use super::index::IndexCheck;
use super::parse::{
    block_header_size, parse_block_header, BlockHeader, FieldBuffer, StreamFlags, StreamFooter,
};
use super::Check;

/// Memory that the decoder uses without a block. It is enough for the decoder itself, if it is on the
/// heap, and for the list of filters in a block header.
const BASE_MEMORY: u64 = 1 << 12;

/// Why [`Decoder::process`] has stopped after a stream header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckNotice {
    /// The stream has no integrity check.
    NoCheck,
    /// The stream has a check with this reserved ID. The data is decoded, but not verified.
    UnsupportedCheck(u8),
    /// The stream has a check with this ID.
    Check(u8),
}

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

/// Stateful `XZ` decoder for incremental processing.
///
/// It behaves in the same way with every SDK version, which only decodes the `LZMA2` data and the
/// filters.
pub struct Decoder {
    options: DecoderOptions,
    progress: Progress,
    container: Container,
}

impl Decoder {
    /// Creates a new `XZ` decoder with the default options. It accepts several streams.
    ///
    /// # Returns
    ///
    /// A new [`Decoder`] instance.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::with_options`].
    pub fn new() -> Result<Self> {
        Self::with_options(DecoderOptions::default())
    }

    /// Creates a new `XZ` decoder.
    ///
    /// The memory for a block is allocated when its header is read.
    ///
    /// # Arguments
    ///
    /// * `options` - The memory limit and what to do with several streams and with integrity checks.
    ///
    /// # Errors
    ///
    /// At present this does not fail. If an allocation for a block fails, [`Self::process`] returns
    /// [`Error::Mem`].
    pub fn with_options(options: DecoderOptions) -> Result<Self> {
        Ok(Self {
            options,
            progress: Progress::default(),
            container: Container::new(),
        })
    }

    /// Resets the decoder so it can process a new `XZ` stream, also after an error.
    ///
    /// The options and the last memory limit stay. The memory of the last block is kept for the next
    /// one.
    pub fn reset(&mut self) {
        self.container.reset();
        self.progress.reset(None);
    }

    /// Decodes a chunk of raw `XZ`-encoded input into the provided output buffer.
    ///
    /// Advances the decoder state by processing up to `input.len()` bytes, writing
    /// up to `output.len()` bytes, according to the specified [`LzmaAction`].
    ///
    /// # Arguments
    ///
    /// * `input` - Encoded XZ input bytes to be consumed.
    /// * `output` - Mutable output buffer for decoded bytes.
    /// * `action` - Whether to continue decoding ([`LzmaAction::Run`](crate::LzmaAction::Run)) or
    ///   finish ([`LzmaAction::Finish`](crate::LzmaAction::Finish)).
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`.
    ///
    /// If the options ask for it, the call stops after a stream header, and [`Self::check_notice`]
    /// tells why. The next call goes on.
    ///
    /// # Errors
    ///
    /// Errors in the input are:
    ///
    /// - [`Error::NoArchive`] if the first stream does not start like an `.xz` file
    /// - [`Error::Data`] if the input is damaged. This includes other data after the first stream, and
    ///   stream padding that is not a multiple of four bytes
    /// - [`Error::Crc`] if the integrity check of a block is wrong
    /// - [`Error::Unsupported`] if the file uses an option or a filter that is not known, or a filter
    ///   that the selected SDK version does not have
    /// - [`Error::Mem`] if an allocation for a block has failed
    ///
    /// After one of them every call returns the same error until [`Self::reset`] is called.
    ///
    /// The errors that follow do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`] if the next block needs more memory than the limit. Go on after
    ///   [`Self::set_memory_limit`]
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`](crate::LzmaAction::Finish) if the input is
    ///   truncated
    /// - [`Error::OutputEof`] with [`LzmaAction::Finish`](crate::LzmaAction::Finish) if `output` is empty
    ///   and there is more to write
    /// - [`Error::Param`] for an action that only encoders have
    ///
    /// If a call uses input or writes output before it finds an error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged `LZMA2` data depends on the buffer
    /// sizes. Before SDK 23.01 the input count may leave out the input used just before such data.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let container = &mut self.container;
        let options = &self.options;
        container.notice = None;
        self.progress
            .process(input, output, action, |input, output| {
                container.decode(options, input, output, action.is_finish())
            })
    }

    /// Returns `true` once the decoder has finished.
    ///
    /// If it accepts several streams, this needs [`LzmaAction::Finish`](crate::LzmaAction::Finish) and
    /// the end of the input after a stream or its padding. Otherwise the decoder is finished after the
    /// first stream. A finished decoder does not consume more input.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns why the last call of [`Self::process`] has stopped after a stream header, or `None` if it
    /// has not.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        self.container.notice
    }

    /// Returns the check ID of the current stream, or `None` before the end of the first stream header.
    ///
    /// After the end of a stream this is its check ID until the next header is read. See
    /// [`Check::from_id`].
    pub fn check_id(&self) -> Option<u8> {
        self.container.flags.map(|flags| flags.check_id)
    }

    /// Returns the memory limit in bytes. `u64::MAX` means no limit.
    pub fn memory_limit(&self) -> u64 {
        self.options.memory_limit
    }

    /// Changes the memory limit, at any time. `u64::MAX` means no limit.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryLimit`] if `limit` is less than [`Self::memory_usage`]. The old limit
    /// stays then.
    pub fn set_memory_limit(&mut self, limit: u64) -> Result<()> {
        let required = self.memory_usage();
        if limit < required {
            return Err(Error::MemoryLimit { required, limit });
        }
        self.options.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses for the current block or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`] this is the memory that the next block needs. The number is the most
    /// that the decoder requests. It does not include the overhead of the system allocator.
    pub fn memory_usage(&self) -> u64 {
        self.container.memory_usage()
    }

    /// Returns the total number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the total number of decoded bytes produced so far.
    pub fn total_out(&self) -> u64 {
        self.progress.total_out()
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Decoder", totals, self.is_finished())
    }
}

/// The parser of the streams.
struct Container {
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
    fn new() -> Self {
        Self {
            stage: Stage::StreamHeader { is_first: true },
            field: FieldBuffer::new(),
            flags: None,
            index: IndexCheck::new(),
            data: DataDecoder::new(),
            notice: None,
        }
    }

    fn reset(&mut self) {
        self.stage = Stage::StreamHeader { is_first: true };
        self.field.clear();
        self.flags = None;
        self.notice = None;
    }

    fn memory_usage(&self) -> u64 {
        match &self.stage {
            Stage::BlockStart(header) => required_memory(header),
            _ => BASE_MEMORY + self.data.memory_usage(),
        }
    }

    /// Decodes until the input or the output ends or the caller must know something.
    fn decode(
        &mut self,
        options: &DecoderOptions,
        input: &[u8],
        output: &mut [u8],
        is_last_input: bool,
    ) -> Step {
        let mut rest = input;
        let mut written = 0;
        let state = loop {
            if let Stage::Block(block) = &mut self.stage {
                let step = block.decode(&mut self.data, rest, &mut output[written..]);
                rest = &rest[step.consumed..];
                written += step.written;
                if step.state != StepState::Finished {
                    break step.state;
                }
                if let Err(error) = self.index.add_block(block.record()) {
                    break StepState::Failed(error);
                }
                self.stage = Stage::BlockOrIndex;
            }
            match self.read_field(options, &mut rest, is_last_input) {
                Ok(None) => {}
                Ok(Some(state)) => break state,
                Err(error) => break StepState::Failed(error),
            }
        };
        Step {
            consumed: input.len() - rest.len(),
            written,
            state,
        }
    }

    /// Reads the field of the current stage, which has no output. Returns `None` if the next stage can
    /// start.
    fn read_field(
        &mut self,
        options: &DecoderOptions,
        input: &mut &[u8],
        is_last_input: bool,
    ) -> Result<Option<StepState>> {
        // All stages after the stream header have the flags.
        let check_id = self.flags.map_or(0, |flags| flags.check_id);
        self.stage = match &mut self.stage {
            Stage::StreamHeader { is_first } => {
                let header = self.field.fill(input, STREAM_HEADER_SIZE);
                let Some(header) = header.and_then(|header| header.first_chunk()) else {
                    return Ok(Some(StepState::InProgress));
                };
                let flags = StreamFlags::parse_header(header).map_err(|error| match error {
                    // The file is an `.xz` file, but something else follows after a stream.
                    Error::NoArchive if !*is_first => Error::Data,
                    error => error,
                })?;
                self.flags = Some(flags);
                self.index = IndexCheck::new();
                self.stage = Stage::BlockOrIndex;
                self.notice = check_notice(options, flags.check_id);
                return Ok(self.notice.map(|_| StepState::Paused));
            }
            Stage::BlockOrIndex => {
                let Some(first) = input.first() else {
                    return Ok(Some(StepState::InProgress));
                };
                match block_header_size(*first) {
                    Some(size) => Stage::BlockHeader { size },
                    None => Stage::Index,
                }
            }
            Stage::BlockHeader { size } => {
                let Some(header) = self.field.fill(input, *size) else {
                    return Ok(Some(StepState::InProgress));
                };
                Stage::BlockStart(parse_block_header(header, check_id)?)
            }
            Stage::BlockStart(header) => {
                let required = required_memory(header);
                let limit = options.memory_limit;
                if required > limit {
                    let error = Error::MemoryLimit { required, limit };
                    return Ok(Some(StepState::Blocked(error)));
                }
                let block =
                    BlockDecoder::new(header, check_id, options.ignore_check, &mut self.data)?;
                Stage::Block(block)
            }
            Stage::Block(_) => return Ok(None),
            Stage::Index => {
                if !self.index.read(input)? {
                    return Ok(Some(StepState::InProgress));
                }
                Stage::StreamFooter
            }
            Stage::StreamFooter => {
                let footer = self.field.fill(input, STREAM_HEADER_SIZE);
                let Some(footer) = footer.and_then(|footer| footer.first_chunk()) else {
                    return Ok(Some(StepState::InProgress));
                };
                let footer = StreamFooter::parse(footer)?;
                if footer.index_size != self.index.index_size() || Some(footer.flags) != self.flags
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
                    (true, false) => return Ok(Some(StepState::InProgress)),
                    _ if !is_complete => return Err(Error::Data),
                    (true, true) => Stage::End,
                    (false, _) => Stage::StreamHeader { is_first: false },
                }
            }
            Stage::End => return Ok(Some(StepState::Finished)),
        };
        Ok(None)
    }
}

/// Returns the memory that a decoder needs for a block with this header.
pub(super) fn required_memory(header: &BlockHeader) -> u64 {
    BASE_MEMORY + DataDecoder::required_memory(header)
}

/// Returns the notice for a stream with this check, if the caller wants to know about it.
fn check_notice(options: &DecoderOptions, check_id: u8) -> Option<CheckNotice> {
    match Check::from_id(check_id) {
        Some(Check::None) if options.tell_no_check => Some(CheckNotice::NoCheck),
        None if options.tell_unsupported_check => Some(CheckNotice::UnsupportedCheck(check_id)),
        _ => options
            .tell_any_check
            .then_some(CheckNotice::Check(check_id)),
    }
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use crate::stream::OutputQueue;
    use crate::test_alloc::{allocated_size, measure_memory, with_allocations};
    use crate::xz::container::{block_header, stream_header, BlockSizes, FilterFlags, Index};
    use crate::xz::Check;
    use crate::{
        BranchFilter, DecoderOptions, Error, Filter, Lzma2Options, LzmaAction, LzmaOptions,
        XzOptions,
    };

    use super::super::encoder::compress;
    use super::{block_header_size, Decoder, BASE_MEMORY};

    const HELLO: &[u8] = b"hello hello hello hello\n";

    /// `HELLO` compressed with `xz --check=crc32` from XZ Utils 5.8.5.
    const HELLO_XZ: &[u8] = &[
        0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x01, 0x69, 0x22, 0xde, 0x36, 0x04, 0xc0, 0x14,
        0x18, 0x21, 0x01, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0xf3,
        0x46, 0x45, 0xe0, 0x00, 0x17, 0x00, 0x0c, 0x5d, 0x00, 0x34, 0x19, 0x49, 0xee, 0x8d, 0xe9,
        0x56, 0x0a, 0xc1, 0x21, 0xb0, 0x00, 0x00, 0x00, 0x88, 0x59, 0x0b, 0x00, 0x01, 0x2c, 0x18,
        0xd3, 0x46, 0xdb, 0x0a, 0x90, 0x42, 0x99, 0x0d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x59,
        0x5a,
    ];

    fn sample_payload() -> Vec<u8> {
        b"xz incremental decode".repeat(96)
    }

    fn compressible_payload() -> Vec<u8> {
        vec![0_u8; 10_000]
    }

    fn decode_all(decoder: &mut Decoder, compressed: &[u8], output_chunk_len: usize) -> Vec<u8> {
        let mut restored = Vec::new();
        let mut offset = 0;
        let mut output = vec![0_u8; output_chunk_len];

        while !decoder.is_finished() {
            let action = if offset == compressed.len() {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            let (consumed, written) = decoder
                .process(&compressed[offset..], &mut output, action)
                .unwrap();
            assert!(
                decoder.is_finished() || consumed != 0 || written != 0,
                "decoder made no progress"
            );
            offset += consumed;
            restored.extend_from_slice(&output[..written]);
        }

        restored
    }

    #[test]
    fn process_round_trips_incrementally_and_tracks_totals() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 53);

        assert_eq!(restored, input);
        assert!(decoder.is_finished());
        assert_eq!(decoder.total_in(), compressed.compressed.len() as u64);
        assert_eq!(decoder.total_out(), input.len() as u64);
    }

    #[test]
    fn finish_decodes_a_whole_stream_in_one_call() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0_u8; input.len()];

        let (consumed, written) = decoder
            .process(&compressed.compressed, &mut output, LzmaAction::Finish)
            .unwrap();

        assert_eq!(consumed, compressed.compressed.len());
        assert_eq!(written, input.len());
        assert_eq!(output, input);
        assert!(decoder.is_finished());
    }

    #[test]
    fn decodes_a_stream_written_by_xz_utils() {
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, HELLO_XZ, 7);

        assert_eq!(restored, HELLO);
        assert_eq!(decoder.total_in(), HELLO_XZ.len() as u64);
    }

    #[test]
    fn finish_does_not_report_a_truncated_stream_as_finished() {
        for len in 0..HELLO_XZ.len() {
            let mut decoder = Decoder::new().unwrap();
            let mut output = [0_u8; HELLO.len()];

            // The first call may use the input that there is.
            let result = decoder
                .process(&HELLO_XZ[..len], &mut output, LzmaAction::Finish)
                .and_then(|_| decoder.process(&[], &mut output, LzmaAction::Finish));

            assert_eq!(result, Err(Error::InputEof), "first {len} bytes");
            assert!(!decoder.is_finished(), "first {len} bytes");
        }
    }

    #[test]
    fn reset_clears_state_for_a_new_stream() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 47);
        assert_eq!(restored, input);

        decoder.reset();
        assert!(!decoder.is_finished());
        assert_eq!(decoder.total_in(), 0);
        assert_eq!(decoder.total_out(), 0);

        let restored = decode_all(&mut decoder, &compressed.compressed, 31);
        assert_eq!(restored, input);
    }

    #[test]
    fn reset_drops_a_partly_decoded_stream() {
        let mut decoder = Decoder::new().unwrap();
        let mut output = [0_u8; HELLO.len()];
        decoder
            .process(&HELLO_XZ[..40], &mut output, LzmaAction::Run)
            .unwrap();

        decoder.reset();

        assert_eq!(decode_all(&mut decoder, HELLO_XZ, 7), HELLO);
    }

    #[test]
    fn decodes_highly_compressible_payload() {
        let input = compressible_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 257);

        assert_eq!(restored, input);
        assert!(decoder.is_finished());
    }

    const CHAINS: [&[Filter]; 3] = [
        &[],
        &[Filter::Delta { distance: 4 }],
        &[
            Filter::Branch {
                filter: BranchFilter::X86,
                start_offset: 0,
            },
            Filter::Branch {
                filter: BranchFilter::Ia64,
                start_offset: 16,
            },
            Filter::Delta { distance: 256 },
        ],
    ];

    fn compress_with(data: &[u8], dict_size: u32, filters: &[Filter]) -> Vec<u8> {
        let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
        let options = XzOptions::default()
            .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma))
            .with_filters(filters);
        compress(data, &options).unwrap().compressed
    }

    /// Decodes into `buffer` and drops the output, so that only the decoder needs memory.
    fn decode_without_output(
        decoder: &mut Decoder,
        input: &[u8],
        buffer: &mut [u8],
    ) -> Result<u64, Error> {
        let mut offset = 0;
        while !decoder.is_finished() {
            offset += decoder
                .process(&input[offset..], buffer, LzmaAction::Finish)?
                .0;
        }
        Ok(decoder.total_out())
    }

    #[test]
    fn the_memory_usage_is_the_most_that_the_decoder_requests() {
        assert!(size_of::<Decoder>() as u64 + 256 <= BASE_MEMORY);

        let data = sample_payload().repeat(100);
        for filters in CHAINS {
            for dict_size in [1 << 12, 3 << 11, 1 << 20, 3 << 21, 1 << 24] {
                let input = compress_with(&data, dict_size, filters);
                for buffer_len in [100, data.len()] {
                    let context = format!("{filters:?}, {dict_size} bytes of dictionary");
                    let mut buffer = vec![0; buffer_len];
                    let (usage, used) = measure_memory(|| {
                        let mut decoder = Box::new(Decoder::new().unwrap());
                        let result = decode_without_output(&mut decoder, &input, &mut buffer);
                        assert_eq!(result, Ok(data.len() as u64));
                        decoder.memory_usage()
                    });
                    assert!(used <= usage, "{context}: {used} is more than {usage}");
                    // The rest is for buffers that not every chain fills.
                    let spare = if filters.is_empty() { 1 << 13 } else { 1 << 17 };
                    assert!(used + spare >= usage, "{context}: {used} of {usage}");

                    let options = DecoderOptions::new().with_memory_limit(usage - 1);
                    let mut decoder = Decoder::with_options(options).unwrap();
                    let (result, used) =
                        measure_memory(|| decode_without_output(&mut decoder, &input, &mut buffer));
                    let error = Error::MemoryLimit {
                        required: usage,
                        limit: usage - 1,
                    };
                    assert_eq!(result, Err(error), "{context}");
                    assert!(used < 256, "{context}: {used} bytes over the limit");
                }
            }
        }
    }

    #[test]
    fn blocks_never_need_memory_for_two_decoders() {
        let data = sample_payload();
        let mut input = Vec::new();
        let sizes = [1 << 20, 1 << 22, 1 << 12, 1 << 22, 1 << 21];
        for dict_size in sizes {
            for filters in CHAINS {
                input.extend(compress_with(&data, dict_size, filters));
            }
        }
        let largest = compress_with(&data, 1 << 22, CHAINS[2]);
        let mut buffer = [0; 1000];
        let mut decoder = Decoder::new().unwrap();
        decode_without_output(&mut decoder, &largest, &mut buffer).unwrap();
        let limit = decoder.memory_usage();

        let options = DecoderOptions::new().with_memory_limit(limit);
        let (result, used) = measure_memory(|| {
            let mut decoder = Decoder::with_options(options).unwrap();
            decode_without_output(&mut decoder, &input, &mut buffer)
        });
        assert_eq!(result, Ok((sizes.len() * CHAINS.len() * data.len()) as u64));
        assert!(used <= limit, "{used} is more than {limit}");
    }

    #[test]
    fn a_dictionary_of_the_same_size_is_kept() {
        let data = sample_payload();
        let mut buffer = [0; 1000];
        let mut decoder = Decoder::new().unwrap();
        let input = compress_with(&data, 1 << 16, &[]);
        decode_without_output(&mut decoder, &input, &mut buffer).unwrap();

        for filters in CHAINS {
            decoder.reset();
            let input = compress_with(&data, 1 << 16, filters).repeat(3);
            let old_size = allocated_size();
            let result = decode_without_output(&mut decoder, &input, &mut buffer);
            assert_eq!(result, Ok(3 * data.len() as u64));
            assert_eq!(allocated_size(), old_size);
        }
    }

    /// Returns a stream without a check. Every block has 5 bytes of compressed data and the output `x`,
    /// and `sizes` in its header.
    fn stream_of_small_blocks(block_count: usize, sizes: Option<BlockSizes>) -> Vec<u8> {
        let mut filters = FilterFlags::new();
        filters.push(0x21, &[0]);
        let header = block_header(&filters, sizes);
        // One stored byte, the end of the LZMA2 data and three bytes of padding.
        let block = [&header[..], &[1, 0, 0, b'x', 0, 0, 0, 0]].concat();
        let mut index = Index::new();
        for _ in 0..block_count {
            index.push(header.len() as u64 + 5, 1).unwrap();
        }
        let mut end = OutputQueue::new();
        index.write(Check::None, &mut end).unwrap();
        let mut end_bytes = vec![0; end.len()];
        end.drain(&mut end_bytes);
        [
            stream_header(Check::None),
            block.repeat(block_count),
            end_bytes,
        ]
        .concat()
    }

    #[test]
    fn sizes_in_the_block_header_must_be_the_real_ones() {
        let decode = |sizes: (u64, u64), piece_len: usize| {
            let sizes = BlockSizes {
                compressed: sizes.0,
                uncompressed: sizes.1,
            };
            let input = stream_of_small_blocks(1, Some(sizes));
            let mut decoder = Decoder::new().unwrap();
            let mut buffer = vec![0; piece_len];
            for piece in input.chunks(piece_len) {
                let mut rest = piece;
                while !rest.is_empty() {
                    let (consumed, _) = decoder.process(rest, &mut buffer, LzmaAction::Run)?;
                    rest = &rest[consumed..];
                }
            }
            decode_without_output(&mut decoder, &[], &mut buffer)
        };

        for piece_len in [1, 100] {
            assert_eq!(decode((5, 1), piece_len), Ok(1));
            // In the first two only one size is wrong, and it is too large.
            for sizes in [(6, 1), (5, 2), (9, 9), (4, 1), (5, 0)] {
                let result = decode(sizes, piece_len);
                assert_eq!(result, Err(Error::Data), "{sizes:?} by {piece_len}");
            }
        }
    }

    #[test]
    fn data_that_goes_on_after_the_compressed_size_is_an_error_at_once() {
        let sizes = BlockSizes {
            compressed: 4,
            uncompressed: 1,
        };
        let mut input = stream_of_small_blocks(1, Some(sizes));
        let block_start = stream_header(Check::None).len();
        let header_size = block_header_size(input[block_start]).unwrap();
        input.truncate(block_start + header_size + 4);

        let mut decoder = Decoder::new().unwrap();
        let result = decode_without_output(&mut decoder, &input, &mut [0; 100]);
        assert_eq!(result, Err(Error::Data));
    }

    #[test]
    fn a_stream_with_many_blocks_needs_no_more_memory() {
        const BLOCK_COUNT: usize = 100_000;

        let input = stream_of_small_blocks(BLOCK_COUNT, None);

        let mut buffer = [0; 1000];
        let (usage, used) = measure_memory(|| {
            let mut decoder = Decoder::new().unwrap();
            let result = decode_without_output(&mut decoder, &input, &mut buffer);
            assert_eq!(result, Ok(BLOCK_COUNT as u64));
            decoder.memory_usage()
        });
        assert!(used <= usage, "{used} is more than {usage}");
    }

    #[test]
    fn a_failed_allocation_is_reported_until_reset() {
        let data = sample_payload();
        for filters in CHAINS {
            let small = compress_with(&data, 1 << 12, &[]);
            let large = compress_with(&data, 1 << 16, filters);
            let mut buffer = [0; 1000];
            let mut decoder = Decoder::new().unwrap();
            let mut count = 0;
            loop {
                // The decoder has the memory of another block when the allocation fails.
                decoder.reset();
                decode_without_output(&mut decoder, &small, &mut buffer).unwrap();
                decoder.reset();
                let result = with_allocations(count, || {
                    decode_without_output(&mut decoder, &large, &mut buffer)
                });
                let Err(error) = result else {
                    break;
                };
                assert_eq!(error, Error::Mem);
                let again = decoder.process(&large, &mut buffer, LzmaAction::Run);
                assert_eq!(again, Err(Error::Mem));

                decoder.reset();
                assert_eq!(decoder.memory_usage(), BASE_MEMORY);
                let result = decode_without_output(&mut decoder, &large, &mut buffer);
                assert_eq!(result, Ok(data.len() as u64));
                count += 1;
            }
            // The dictionary, and with filters one buffer more than there are filters.
            let buffers = if filters.is_empty() {
                0
            } else {
                filters.len() + 1
            };
            assert_eq!(count, 1 + buffers);
        }
    }
}
