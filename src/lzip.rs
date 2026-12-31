//! Decoder of `.lz` files, the format of `lzip`.
//!
//! A file has one or more members, and each of them is a complete `LZMA` stream with a header, a CRC32
//! and its sizes. The crate has no encoder for this format.

use std::fmt;

use crate::checksum::Crc32;
use crate::decode::{check_memory_limit, FieldBuffer, Progress, Step, StepState, BASE_MEMORY};
use crate::error::{Error, Result};
use crate::lzma::{LiteralContextBits, LiteralPosBits, PosBits, SdkDecoder, StreamEnd};
use crate::xz::Check;
use crate::{fmt_coder, CheckNotice, DecoderOptions, LzmaAction, LzmaProps};

const MAGIC: [u8; 4] = *b"LZIP";

/// Size of the magic bytes, the version and the dictionary size.
const HEADER_SIZE: u64 = 6;

/// CRC32 and size of the data. Version 1 adds the size of the member.
const FOOTER_SIZE_V0: usize = 12;
const FOOTER_SIZE_V1: usize = 20;

/// The part of the input that comes next.
enum Stage {
    Magic {
        is_first: bool,
        /// Number of magic bytes that were read.
        len: usize,
    },
    Version,
    DictSize,
    /// A member whose header was read, but which needs memory.
    Start(LzmaProps),
    Data,
    Footer,
    End,
}

/// Stateful `.lz` decoder for incremental processing.
///
/// It reads versions 0 and 1 of the format.
///
/// # Data after the last member
///
/// By default the decoder reads all members. The format allows other data after them, so the decoder is
/// finished at the first byte that differs from the start of a member, `LZIP`, and does not consume this
/// byte. If the other data starts with `L`, `LZ` or `LZI`, these bytes are consumed. If it starts with
/// `LZIP`, it is a damaged member.
///
/// If the options accept only one member, the decoder is finished right after it and consumes nothing
/// that follows.
pub struct Decoder {
    options: DecoderOptions,
    progress: Progress,
    container: Container,
}

impl Decoder {
    /// Creates a new `.lz` decoder with the default options. It accepts several members.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::with_options`].
    pub fn new() -> Result<Self> {
        Self::with_options(DecoderOptions::default())
    }

    /// Creates a new `.lz` decoder.
    ///
    /// The memory for a member is allocated when its header is read.
    ///
    /// # Arguments
    ///
    /// * `options` - The memory limit and what to do with several members and with the CRC32.
    ///
    /// # Errors
    ///
    /// At present this does not fail. If an allocation for a member fails, [`Self::process`] returns
    /// [`Error::Mem`].
    pub fn with_options(options: DecoderOptions) -> Result<Self> {
        Ok(Self {
            options,
            progress: Progress::default(),
            container: Container::new(),
        })
    }

    /// Resets the decoder so it can process a new `.lz` file, also after an error.
    ///
    /// The options and the last memory limit stay. The memory of the last member is kept for the next
    /// one.
    pub fn reset(&mut self) {
        self.container.reset();
        self.progress.reset(None);
    }

    /// Decodes a chunk of `.lz` input into `output`.
    ///
    /// Returns the number of input bytes consumed and output bytes written. [`LzmaAction::Finish`] only
    /// says that no input follows after `input`. The output may be of any size: repeat the call with the
    /// input that is left until [`Self::is_finished`] returns `true`.
    ///
    /// If the options ask for it, the call stops after the version in the header of each member, and
    /// [`Self::check_notice`] returns the check, which is always CRC32. The next call goes on.
    ///
    /// # Errors
    ///
    /// Errors in the input are:
    ///
    /// - [`Error::NoArchive`] if the input does not start like an `.lz` file
    /// - [`Error::Data`] if the input is damaged
    /// - [`Error::Crc`] if the CRC32 of a member is wrong
    /// - [`Error::Unsupported`] if a member has an unknown version
    /// - [`Error::Mem`] if an allocation for a member has failed
    ///
    /// After one of them every call returns the same error until [`Self::reset`] is called.
    ///
    /// The errors that follow do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`] if the next member needs more memory than the limit. Go on after
    ///   [`Self::set_memory_limit`]
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`] if the input is truncated
    /// - [`Error::OutputEof`] with [`LzmaAction::Finish`] if `output` is empty and there is more to
    ///   write
    /// - [`Error::Param`] for an action that only encoders have
    ///
    /// If a call uses input or writes output before it finds an error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged `LZMA` data depends on the buffer sizes.
    /// Before SDK 23.01 the input count may leave out the input used just before such data. With newer
    /// versions it can differ by up to 4 bytes if the first byte of the `LZMA` data is wrong.
    ///
    /// If the input is truncated, the output may lack the last literal or match, which is at most 273
    /// bytes. The SDK can ask for more input before it writes them.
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
                container.decode(options, input, output, action)
            })
    }

    /// Returns `true` once the decoder has finished.
    ///
    /// If it accepts several members, this needs other data after a member, or
    /// [`LzmaAction::Finish`] and the end of the input. Otherwise the decoder is finished after the
    /// first member. A finished decoder does not consume more input.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns why the last call of [`Self::process`] has stopped in a member header, or `None` if it
    /// has not. All output of the members before it is written then.
    pub fn check_notice(&self) -> Option<CheckNotice> {
        self.container.notice
    }

    /// Returns the check ID of the format, which is the one of [`Check::Crc32`], or `None` before the
    /// version of the first member is read.
    pub fn check_id(&self) -> Option<u8> {
        self.container.check.map(Check::id)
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
        check_memory_limit(self.memory_usage(), limit)?;
        self.options.memory_limit = limit;
        Ok(())
    }

    /// Returns how much memory in bytes the decoder uses for the current member or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`] this is the memory that the next member needs. The same is true after
    /// a failed allocation for a member, until [`Self::reset`] is called. The number is the most that the
    /// decoder requests. It does not include the overhead of the system allocator.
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
        fmt_coder(formatter, "LzipDecoder", totals, self.is_finished())
    }
}

/// The parser of the members.
struct Container {
    stage: Stage,
    field: FieldBuffer<FOOTER_SIZE_V1>,
    footer_size: usize,
    data: SdkDecoder,
    /// The CRC32 of the data so far, or `None` if it is ignored.
    crc: Option<Crc32>,
    data_size: u64,
    member_size: u64,
    /// The check of all members, known after the first version.
    check: Option<Check>,
    notice: Option<CheckNotice>,
}

impl Container {
    fn new() -> Self {
        Self {
            stage: Stage::Magic {
                is_first: true,
                len: 0,
            },
            field: FieldBuffer::new(),
            footer_size: FOOTER_SIZE_V1,
            data: SdkDecoder::new(),
            crc: None,
            data_size: 0,
            member_size: 0,
            check: None,
            notice: None,
        }
    }

    fn reset(&mut self) {
        self.stage = Stage::Magic {
            is_first: true,
            len: 0,
        };
        self.field.clear();
        self.check = None;
        self.notice = None;
    }

    fn memory_usage(&self) -> u64 {
        match &self.stage {
            Stage::Start(props) => BASE_MEMORY + SdkDecoder::required_memory(props),
            _ => BASE_MEMORY + self.data.memory_usage(),
        }
    }

    /// Decodes until the input or the output ends or the caller must know something.
    fn decode(
        &mut self,
        options: &DecoderOptions,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Step {
        let mut rest = input;
        let mut written = 0;
        let state = loop {
            if matches!(self.stage, Stage::Data) {
                let room = &mut output[written..];
                let step = self.data.decode(rest, room, action);
                if let Some(crc) = &mut self.crc {
                    crc.update(&room[..step.written]);
                }
                self.member_size += step.consumed as u64;
                self.data_size += step.written as u64;
                rest = &rest[step.consumed..];
                written += step.written;
                match step.state {
                    StepState::Finished => self.stage = Stage::Footer,
                    // The end marker may come next.
                    StepState::InProgress if written == output.len() => {
                        break StepState::OutputFull
                    }
                    state => break state,
                }
            }
            match self.read_field(options, &mut rest, action.is_finish()) {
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
        self.stage = match &mut self.stage {
            Stage::Magic { is_first, len } => match (MAGIC.get(*len), input.split_first()) {
                (None, _) => Stage::Version,
                (Some(expected), Some((byte, rest))) if byte == expected => {
                    *input = rest;
                    *len += 1;
                    return Ok(None);
                }
                (Some(_), Some(_)) if *is_first => return Err(Error::NoArchive),
                (Some(_), None) if *is_first || !is_last_input => {
                    return Ok(Some(StepState::InProgress))
                }
                // Other data or nothing follows after the last member.
                (Some(_), _) => Stage::End,
            },
            Stage::Version => {
                let Some(version) = take_byte(input) else {
                    return Ok(Some(StepState::InProgress));
                };
                self.footer_size = match version {
                    0 => FOOTER_SIZE_V0,
                    1 => FOOTER_SIZE_V1,
                    _ => return Err(Error::Unsupported),
                };
                self.stage = Stage::DictSize;
                self.check = Some(Check::Crc32);
                self.notice = options.check_notice(Check::Crc32.id());
                return Ok(self.notice.map(|_| StepState::Paused));
            }
            Stage::DictSize => {
                let Some(byte) = take_byte(input) else {
                    return Ok(Some(StepState::InProgress));
                };
                let dict_size = parse_dict_size(byte).ok_or(Error::Data)?;
                Stage::Start(LzmaProps::new(
                    LiteralContextBits::DEFAULT,
                    LiteralPosBits::DEFAULT,
                    PosBits::DEFAULT,
                    dict_size,
                )?)
            }
            Stage::Start(props) => {
                let required = BASE_MEMORY + SdkDecoder::required_memory(props);
                if let Err(error) = check_memory_limit(required, options.memory_limit) {
                    return Ok(Some(StepState::Blocked(error)));
                }
                self.data.start(props, StreamEnd::Marker)?;
                self.crc = (!options.ignore_check).then(Crc32::new);
                self.data_size = 0;
                self.member_size = HEADER_SIZE;
                Stage::Data
            }
            Stage::Data => return Ok(None),
            Stage::Footer => {
                let Some(footer) = self.field.fill(input, self.footer_size) else {
                    return Ok(Some(StepState::InProgress));
                };
                self.member_size += footer.len() as u64;
                let (crc, sizes) = footer.split_first_chunk().ok_or(Error::Data)?;
                if let Some(real_crc) = self.crc.take() {
                    if real_crc.finish() != u32::from_le_bytes(*crc) {
                        return Err(Error::Crc);
                    }
                }
                // Version 0 has only the first of the two sizes.
                let real_sizes = [self.data_size, self.member_size].map(u64::to_le_bytes);
                if !real_sizes.as_flattened().starts_with(sizes) {
                    return Err(Error::Data);
                }
                if options.concatenated {
                    Stage::Magic {
                        is_first: false,
                        len: 0,
                    }
                } else {
                    Stage::End
                }
            }
            Stage::End => return Ok(Some(StepState::Finished)),
        };
        Ok(None)
    }
}

fn take_byte(input: &mut &[u8]) -> Option<u8> {
    let (byte, rest) = input.split_first()?;
    *input = rest;
    Some(*byte)
}

/// Returns the dictionary size for its code in the header, or `None` if it is not between 4 KiB and
/// 512 MiB.
fn parse_dict_size(byte: u8) -> Option<u32> {
    // The low bits are the logarithm of a power of two, and the high bits are how many sixteenths of it
    // to subtract.
    let power = 1_u32 << (byte & 0x1f);
    let size = power - power / 16 * u32::from(byte >> 5);
    (1 << 12..=1 << 29).contains(&size).then_some(size)
}
