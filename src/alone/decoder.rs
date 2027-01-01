//! Incremental `.lzma` decoder.

use std::fmt;

use crate::check::Check;
use crate::coder::{
    check_memory_limit, fmt_coder, FieldBuffer, Progress, Step, StepState, BASE_MEMORY,
};
use crate::error::{Error, Result};
use crate::lzma::{round_dict_size, SdkDecoder, StreamEnd};
use crate::lzma2::MAX_LC_LP;
use crate::{CheckNotice, DecoderOptions, LzmaAction, LzmaOptions, LzmaProps};

use super::UNKNOWN_UNCOMPRESSED_SIZE;

/// Known sizes from here on are a sign that a file is not a `.lzma` file.
const FIRST_UNLIKELY_SIZE: u64 = 1 << 38;

/// The part of the input that comes next.
enum Stage {
    /// The first byte of the header.
    Properties,
    DictSize(LzmaProps),
    UncompressedSize(LzmaProps),
    /// A stream whose header was read, but which needs memory.
    Start(LzmaProps, StreamEnd),
    Data,
    /// The end of the input, where nothing may follow.
    InputEnd,
    End,
}

/// Incremental `.lzma` decoder.
///
/// It accepts any dictionary size, and `lc` and `lp` with a sum of more than 4, which `xz` refuses.
/// A decoder from [`Self::with_lc_lp_check`] refuses such a sum too.
///
/// # Data after the stream
///
/// The decoder is finished at the end of the stream and does not consume what follows. If the header
/// has the size of the data, an end marker after the data is a part of the stream.
pub struct Decoder {
    options: DecoderOptions,
    progress: Progress,
    container: Container,
}

impl Decoder {
    /// Creates a new `.lzma` decoder without a memory limit.
    pub fn new() -> Result<Self> {
        Self::with_memory_limit(u64::MAX)
    }

    /// Creates a new `.lzma` decoder that may request at most `limit` bytes of memory. `u64::MAX` means
    /// no limit.
    ///
    /// The memory is allocated when the header is read. See [`Self::set_memory_limit`].
    ///
    /// # Errors
    ///
    /// At present this does not fail. If the allocation fails, [`Self::process`] returns
    /// [`Error::Mem`].
    pub fn with_memory_limit(limit: u64) -> Result<Self> {
        let options = DecoderOptions::new()
            .with_memory_limit(limit)
            .with_concatenated(false);
        Ok(Self {
            options,
            progress: Progress::default(),
            container: Container::new(HeaderCheck::Valid),
        })
    }

    /// Creates a new `.lzma` decoder like [`Self::with_memory_limit`] that refuses files with a sum of
    /// `lc` and `lp` of more than 4, as `xz` does.
    ///
    /// [`Self::process`] then returns [`Error::NoArchive`] for the first byte and does not consume it.
    /// The option stays after [`Self::reset`].
    ///
    /// # Errors
    ///
    /// The same as for [`Self::with_memory_limit`].
    pub fn with_lc_lp_check(limit: u64) -> Result<Self> {
        let mut decoder = Self::with_memory_limit(limit)?;
        decoder.container.header_check = HeaderCheck::LcLp;
        Ok(decoder)
    }

    /// Creates a decoder for a file that has no other known format.
    ///
    /// It refuses headers that `.lzma` files rarely have, and stops after the first byte if `options` ask
    /// for a notice about the missing check. If they accept several streams, nothing may follow after the
    /// stream.
    pub(crate) fn for_unknown_file(options: DecoderOptions) -> Self {
        Self {
            options,
            progress: Progress::default(),
            container: Container::new(HeaderCheck::Likely),
        }
    }

    /// Resets the decoder so it can process a new `.lzma` file, also after an error.
    ///
    /// The last memory limit stays. The memory of the last stream is kept for the next one.
    pub fn reset(&mut self) {
        self.container.reset();
        self.progress.reset(None);
    }

    /// Decodes the next chunk of `.lzma` input into `output`.
    ///
    /// [`LzmaAction::Finish`] only says that no input follows after `input`. The output may be of
    /// any size: repeat the call with the input that is left until [`Self::is_finished`] returns
    /// `true`. After that every call returns `Ok((0, 0))` and uses no input.
    ///
    /// # Errors
    ///
    /// Errors in the input are:
    ///
    /// - [`Error::NoArchive`] if the first byte is not valid or [`Self::with_lc_lp_check`] refuses it, so
    ///   this is not a `.lzma` file
    /// - [`Error::Data`] if the data is damaged
    /// - [`Error::Mem`] if the allocation of the dictionary has failed
    ///
    /// After one of them every call returns the same error until [`Self::reset`] is called.
    ///
    /// The errors that follow do not change the decoder:
    ///
    /// - [`Error::MemoryLimit`] if the stream needs more memory than the limit. Go on after
    ///   [`Self::set_memory_limit`]
    /// - [`Error::InputEof`] with [`LzmaAction::Finish`] if the input is truncated
    /// - [`Error::OutputEof`] with [`LzmaAction::Finish`] if `output` is empty and there is more to
    ///   write
    /// - [`Error::Param`] for an action that only encoders have
    ///
    /// If a call uses input or writes output before it finds an error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged data depends on the buffer sizes.
    /// Before SDK 23.01 the input count may leave out the input used just before damaged data. With
    /// newer versions it can differ by up to 4 bytes if the first byte of the `LZMA` data is wrong.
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

    /// Returns `true` once the decoder has finished the current stream.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    pub(crate) fn check_notice(&self) -> Option<CheckNotice> {
        self.container.notice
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

    /// Returns how much memory in bytes the decoder uses for the current stream or keeps from the last
    /// one.
    ///
    /// After [`Error::MemoryLimit`] this is the memory that the stream needs. The same is true after a
    /// failed allocation of the dictionary, until [`Self::reset`] is called. The number is the most that
    /// the decoder requests. It does not include the overhead of the system allocator. If the header has
    /// a size of the data that is smaller than the dictionary, the decoder uses a dictionary of this
    /// size.
    pub fn memory_usage(&self) -> u64 {
        self.container.memory_usage()
    }

    /// Returns the total number of encoded bytes consumed so far.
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
        fmt_coder(formatter, "AloneDecoder", totals, self.is_finished())
    }
}

/// Which headers to accept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderCheck {
    /// All valid ones.
    Valid,
    /// Those with a sum of `lc` and `lp` of at most [`MAX_LC_LP`].
    LcLp,
    /// Those that `.lzma` files usually have, which includes the limit of `lc` and `lp`.
    Likely,
}

/// The parser of the header and the end of the file.
struct Container {
    header_check: HeaderCheck,
    stage: Stage,
    field: FieldBuffer<8>,
    data: SdkDecoder,
    notice: Option<CheckNotice>,
}

impl Container {
    fn new(header_check: HeaderCheck) -> Self {
        Self {
            header_check,
            stage: Stage::Properties,
            field: FieldBuffer::new(),
            data: SdkDecoder::new(),
            notice: None,
        }
    }

    fn reset(&mut self) {
        self.stage = Stage::Properties;
        self.field.clear();
        self.notice = None;
    }

    fn memory_usage(&self) -> u64 {
        match &self.stage {
            Stage::Start(props, _) => BASE_MEMORY + SdkDecoder::required_memory(props),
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
                let step = self.data.decode(rest, &mut output[written..], action);
                rest = &rest[step.consumed..];
                written += step.written;
                if step.state != StepState::Finished {
                    break step.state;
                }
                self.stage = if options.concatenated {
                    Stage::InputEnd
                } else {
                    Stage::End
                };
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
        let is_likely_only = self.header_check == HeaderCheck::Likely;
        self.stage = match &mut self.stage {
            Stage::Properties => {
                let Some((first, rest)) = input.split_first() else {
                    return Ok(Some(StepState::InProgress));
                };
                let props =
                    LzmaProps::decode(&[*first, 0, 0, 0, 0]).map_err(|_| Error::NoArchive)?;
                let is_lc_lp_checked = self.header_check != HeaderCheck::Valid;
                if is_lc_lp_checked && props.lc().get() + props.lp().get() > MAX_LC_LP {
                    return Err(Error::NoArchive);
                }
                *input = rest;
                self.stage = Stage::DictSize(props);
                self.notice = options.check_notice(Check::None.id());
                return Ok(self.notice.map(|_| StepState::Paused));
            }
            Stage::DictSize(props) => {
                let size = self.field.fill(input, 4);
                let Some(size) = size.and_then(|size| size.first_chunk()) else {
                    return Ok(Some(StepState::InProgress));
                };
                let size = u32::from_le_bytes(*size);
                if is_likely_only && round_dict_size(size) != size {
                    return Err(Error::NoArchive);
                }
                Stage::UncompressedSize(with_dict_size(props, size)?)
            }
            Stage::UncompressedSize(props) => {
                let size = self.field.fill(input, 8);
                let Some(size) = size.and_then(|size| size.first_chunk()) else {
                    return Ok(Some(StepState::InProgress));
                };
                match u64::from_le_bytes(*size) {
                    UNKNOWN_UNCOMPRESSED_SIZE => Stage::Start(*props, StreamEnd::Marker),
                    size if is_likely_only && size >= FIRST_UNLIKELY_SIZE => {
                        return Err(Error::NoArchive);
                    }
                    size => {
                        // No match can go back further than the start of the data.
                        let dict_size = u32::try_from(size)
                            .map_or(props.dict_size(), |size| size.min(props.dict_size()));
                        Stage::Start(with_dict_size(props, dict_size)?, StreamEnd::Size(size))
                    }
                }
            }
            Stage::Start(props, end) => {
                let required = BASE_MEMORY + SdkDecoder::required_memory(props);
                if let Err(error) = check_memory_limit(required, options.memory_limit) {
                    return Ok(Some(StepState::Blocked(error)));
                }
                self.data.start(props, *end)?;
                Stage::Data
            }
            Stage::Data => return Ok(None),
            Stage::InputEnd => match (input.is_empty(), is_last_input) {
                (false, _) => return Err(Error::Data),
                (true, false) => return Ok(Some(StepState::InProgress)),
                (true, true) => Stage::End,
            },
            Stage::End => return Ok(Some(StepState::Finished)),
        };
        Ok(None)
    }
}

/// Returns the properties with this dictionary size, or with the smallest one of the SDK if `size` is
/// less. `liblzma` reads files with such a size too.
fn with_dict_size(props: &LzmaProps, size: u32) -> Result<LzmaProps> {
    let size = size.max(LzmaOptions::MIN_DICT_SIZE);
    LzmaProps::new(props.lc(), props.lp(), props.pb(), size)
}
