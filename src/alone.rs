//! Legacy `.lzma` (`LZMA_Alone`) container helpers.

use std::fmt;

use crate::decode::{check_memory_limit, FieldBuffer, Progress, Step, StepState, BASE_MEMORY};
use crate::error::{invalid_option, Error, Result};
use crate::lzma::{round_dict_size, SdkDecoder, StreamEnd};
use crate::xz::Check;
use crate::{
    fmt_coder, CheckNotice, DecoderOptions, LzmaAction, LzmaOptions, LzmaProps, RawEncoder,
};

/// Size of the legacy `.lzma` header in bytes.
pub const LZMA_ALONE_HEADER_SIZE: usize = 1 + 4 + 8;

const UNKNOWN_UNCOMPRESSED_SIZE: u64 = u64::MAX;

/// Largest sum of `lc` and `lp` that `xz` accepts.
const MAX_LC_LP: u32 = 4;

/// Known sizes from here on are a sign that a file is not a `.lzma` file.
const FIRST_UNLIKELY_SIZE: u64 = 1 << 38;

/// Streaming `.lzma` encoder built on top of the raw-LZMA encoder.
///
/// The header does not store the size of the data, so the stream always ends with an end marker.
///
/// The dictionary size in the header is rounded up to 2^n or 2^n + 2^(n-1), because `xz` refuses
/// files with other sizes.
pub struct Encoder {
    inner: RawEncoder,
}

impl Encoder {
    /// Creates a new `.lzma` encoder and allocates its memory.
    ///
    /// The end marker option is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`] if `lc` and `lp` together are more than 4, because `xz` refuses
    /// such files, [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::Param`] if the SDK does not accept the options, or [`Error::Mem`] if there is not
    /// enough memory.
    pub fn new(options: LzmaOptions) -> Result<Self> {
        if options.lc().get() + options.lp().get() > MAX_LC_LP {
            return Err(invalid_option(
                "lc".into(),
                format!("expected a sum of lc and lp of at most {MAX_LC_LP} for .lzma"),
            ));
        }
        let options = options.with_end_marker(crate::lzma::EndMarkerMode::Enabled);
        Ok(Self {
            inner: RawEncoder::with_header(options, encode_header)?,
        })
    }

    /// Encodes the next chunk of input. The first bytes written are the header.
    ///
    /// The input, the output and the errors work as in [`RawEncoder::process`].
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once all output has been drained.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`], with the header.
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "AloneEncoder", totals, self.is_finished())
    }
}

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

/// Returns the header of a stream of unknown size.
fn encode_header(props: [u8; crate::LZMA_PROPS_SIZE]) -> [u8; LZMA_ALONE_HEADER_SIZE] {
    let mut header = [0_u8; LZMA_ALONE_HEADER_SIZE];
    let (props_part, size_part) = header.split_at_mut(crate::LZMA_PROPS_SIZE);
    let [lc_lp_pb, dict_size @ ..] = props;
    props_part[0] = lc_lp_pb;
    props_part[1..].copy_from_slice(&round_dict_size(u32::from_le_bytes(dict_size)).to_le_bytes());
    size_part.copy_from_slice(&UNKNOWN_UNCOMPRESSED_SIZE.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::{encode_header, Decoder, Encoder, LZMA_ALONE_HEADER_SIZE};
    use crate::chain::FilterChain;
    use crate::encode::testing::{mixed, run_stream};
    use crate::encode::LzmaEnc;
    use crate::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits};
    use crate::test_alloc::{measure_memory, without_memory};
    use crate::{LzmaAction, LzmaOptions, Preset, RawEncoder};

    #[test]
    fn round_trip_lzma_alone_stream() {
        let options = LzmaOptions::default().with_end_marker(EndMarkerMode::Enabled);
        let mut encoder = Encoder::new(options).unwrap();
        let input = b"legacy container payload";
        let mut encoded = vec![0u8; 512];

        let (read, _) = encoder.process(input, &mut [], LzmaAction::Run).unwrap();
        assert_eq!(read, input.len());
        let (_, written) = encoder
            .process(&[], &mut encoded, LzmaAction::Finish)
            .unwrap();
        encoded.truncate(written);
        assert!(encoded.len() > LZMA_ALONE_HEADER_SIZE);

        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0u8; 128];
        let (consumed, restored) = decoder
            .process(&encoded, &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(&output[..restored], input);
    }

    #[test]
    fn rejects_truncated_header_on_finish() {
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0u8; 16];
        let result = decoder.process(&[0u8; 4], &mut output, LzmaAction::Finish);
        assert_eq!(result, Ok((4, 0)));
        for _ in 0..2 {
            let result = decoder.process(&[], &mut output, LzmaAction::Finish);
            assert_eq!(result, Err(crate::Error::InputEof));
        }
    }

    #[test]
    fn encoder_drains_output_incrementally() {
        let options = LzmaOptions::default();
        let mut encoder = Encoder::new(options).unwrap();
        let input = b"drain me slowly";
        let _ = encoder.process(input, &mut [], LzmaAction::Finish).unwrap();
        let mut first = [0u8; 8];
        let (_, written_first) = encoder
            .process(&[], &mut first, LzmaAction::Finish)
            .unwrap();
        assert!(written_first > 0);
    }

    #[test]
    fn decodes_known_size_without_end_marker() {
        let encoded = [
            93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13,
            118, 120, 208, 41, 29, 32, 0,
        ];
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0u8; 64];
        let (_, written) = decoder
            .process(&encoded, &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(&output[..written], b"Hello\nWorld!\n");
        assert!(decoder.is_finished());
    }

    #[test]
    fn rejects_mismatched_known_size_with_end_marker() {
        let encoded = [
            93, 0, 16, 0, 0, 14, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13,
            118, 120, 208, 42, 104, 23, 21, 255, 255, 117, 248, 0, 0,
        ];
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0u8; 64];
        let (consumed, written) = decoder
            .process(&encoded, &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(&output[..written], b"Hello\nWorld!\n");
        assert!(!decoder.is_finished());

        let result = decoder.process(&encoded[consumed..], &mut output, LzmaAction::Finish);
        assert_eq!(result, Err(crate::Error::Data));
    }

    #[test]
    fn encoder_writes_the_header_first() {
        let mut encoder = Encoder::new(LzmaOptions::default()).unwrap();
        let mut output = [0_u8; 64];
        let (consumed, written) = encoder
            .process(b"abc", &mut output, LzmaAction::Run)
            .unwrap();
        assert_eq!((consumed, written), (3, LZMA_ALONE_HEADER_SIZE));
        assert_eq!(output[0], 0x5d);
        assert_eq!(output[5..13], [0xff; 8]);

        let result = encoder.process(&[], &mut [], LzmaAction::Finish);
        assert_eq!(result, Err(crate::Error::OutputEof));
        let (_, written) = encoder
            .process(&[], &mut output, LzmaAction::Finish)
            .unwrap();
        assert!(encoder.is_finished());
        assert_eq!(
            encoder.total_out(),
            (LZMA_ALONE_HEADER_SIZE + written) as u64
        );
    }

    #[test]
    fn data_after_the_header_always_has_an_end_marker() {
        let options = LzmaOptions::default().with_dict_size(1 << 16).unwrap();
        let with_marker = options.clone().with_end_marker(EndMarkerMode::Enabled);
        for data in [Vec::new(), mixed(200_000)] {
            let mut raw_encoder = RawEncoder::new(with_marker.clone()).unwrap();
            let expected = run_stream(&data, 5000, 5000, |input, output, action| {
                let result = raw_encoder.process(input, output, action);
                (result, raw_encoder.is_finished())
            });

            for end_marker in [EndMarkerMode::Disabled, EndMarkerMode::Enabled] {
                let options = options.clone().with_end_marker(end_marker);
                let mut encoder = Encoder::new(options).unwrap();
                let encoded = run_stream(&data, 5000, 5000, |input, output, action| {
                    let result = encoder.process(input, output, action);
                    (result, encoder.is_finished())
                });
                assert!(
                    encoded[LZMA_ALONE_HEADER_SIZE..] == expected,
                    "{} bytes, {end_marker:?}",
                    data.len()
                );
            }
        }
    }

    #[test]
    fn the_header_has_the_dictionary_of_the_preset() {
        for level in 0..=Preset::MAX_LEVEL {
            let options = LzmaOptions::from_preset(Preset::new(level).unwrap());
            let size = options.dict_size();
            assert_eq!(header_dict_size(&options), size, "level {level}");
        }
        for size in [4097, (1 << 23) + 1, LzmaOptions::MAX_DICT_SIZE] {
            let options = LzmaOptions::default().with_dict_size(size).unwrap();
            assert!(header_dict_size(&options) >= size, "{size}");
        }
    }

    /// Returns the dictionary size in the header without allocating the dictionary.
    fn header_dict_size(options: &LzmaOptions) -> u32 {
        let props = options.to_raw_encoder_props().unwrap();
        let enc = LzmaEnc::new(&props, FilterChain::encoder(&[]).unwrap()).unwrap();
        let header = encode_header(enc.properties().unwrap());
        u32::from_le_bytes(header[1..5].try_into().unwrap())
    }

    #[test]
    fn dictionary_size_is_rounded_as_xz_expects() {
        let options = LzmaOptions::default().with_dict_size(5 << 20).unwrap();
        let mut encoder = Encoder::new(options).unwrap();
        let mut encoded = [0_u8; 64];
        let (_, written) = encoder
            .process(b"abc", &mut encoded, LzmaAction::Finish)
            .unwrap();
        assert!(encoder.is_finished());
        assert_eq!(encoded[..5], [0x5d, 0, 0, 0x60, 0]);

        let mut decoder = Decoder::new().unwrap();
        let mut output = [0_u8; 8];
        let (_, restored) = decoder
            .process(&encoded[..written], &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(&output[..restored], b"abc");
    }

    #[test]
    fn the_encoder_refuses_literal_bits_that_xz_refuses() {
        for (lc, lp, is_valid) in [
            (4, 0, true),
            (0, 4, true),
            (4, 1, false),
            (3, 2, false),
            (8, 4, false),
        ] {
            let options = LzmaOptions::builder()
                .dict_size(1 << 16)
                .unwrap()
                .literal_context_bits(LiteralContextBits::new(lc).unwrap())
                .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
                .build();
            let error = Encoder::new(options).err();
            let is_expected = match error {
                None => is_valid,
                Some(crate::Error::InvalidOption { .. }) => !is_valid,
                Some(_) => false,
            };
            assert!(is_expected, "lc {lc}, lp {lp}");
        }
    }

    #[test]
    fn the_decoder_reads_literal_bits_that_the_encoder_refuses() {
        let options = LzmaOptions::builder()
            .dict_size(1 << 16)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(4).unwrap())
            .literal_pos_bits(LiteralPosBits::new(1).unwrap())
            .end_marker(EndMarkerMode::Enabled)
            .build();
        let mut encoder = RawEncoder::with_header(options, encode_header).unwrap();
        let mut encoded = [0_u8; 64];
        let (_, written) = encoder
            .process(b"abc", &mut encoded, LzmaAction::Finish)
            .unwrap();

        let mut output = [0_u8; 8];
        let (_, restored) = Decoder::new()
            .unwrap()
            .process(&encoded[..written], &mut output, LzmaAction::Finish)
            .unwrap();
        assert_eq!(&output[..restored], b"abc");
    }

    #[test]
    fn calls_after_the_end_of_a_stream_do_nothing() {
        let with_size = [
            93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13,
            118, 120, 208, 41, 29, 32, 0,
        ];
        let mut with_marker = [0_u8; 64];
        let (_, len) = Encoder::new(LzmaOptions::default())
            .unwrap()
            .process(b"abc", &mut with_marker, LzmaAction::Finish)
            .unwrap();

        for encoded in [&with_size[..], &with_marker[..len]] {
            let mut decoder = Decoder::new().unwrap();
            let mut output = [0_u8; 64];
            decoder
                .process(encoded, &mut output, LzmaAction::Finish)
                .unwrap();
            assert!(decoder.is_finished());
            let totals = (decoder.total_in(), decoder.total_out());

            for input in [&[][..], &[0], b"more", encoded] {
                for action in [LzmaAction::Run, LzmaAction::Finish] {
                    for output in [&mut output[..], &mut []] {
                        assert_eq!(decoder.process(input, output, action), Ok((0, 0)));
                        assert!(decoder.is_finished());
                    }
                }
            }
            let result = decoder.process(&[], &mut output, LzmaAction::SyncFlush);
            assert_eq!(result, Err(crate::Error::Param));
            assert_eq!((decoder.total_in(), decoder.total_out()), totals);
        }
    }

    #[test]
    fn failed_allocation_is_reported_by_the_encoder_constructor() {
        let result = without_memory(|| Encoder::new(LzmaOptions::default()));
        assert_eq!(result.err(), Some(crate::Error::Mem));
    }

    #[test]
    fn failed_allocation_is_reported_by_every_later_call() {
        let encoded = [
            93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13,
            118, 120, 208, 41, 29, 32, 0,
        ];
        let mut decoder = Decoder::new().unwrap();
        let mut output = [0u8; 64];

        let (consumed, _) = decoder
            .process(&encoded[..4], &mut output, LzmaAction::Run)
            .unwrap();
        assert_eq!(consumed, 4);

        // The rest of the header is progress, so the error comes with the next call.
        let rest = &encoded[4..];
        let result = without_memory(|| decoder.process(rest, &mut output, LzmaAction::Finish));
        assert_eq!(result, Ok((LZMA_ALONE_HEADER_SIZE - 4, 0)));

        let rest = &encoded[LZMA_ALONE_HEADER_SIZE..];
        for _ in 0..2 {
            let result = decoder.process(rest, &mut output, LzmaAction::Finish);
            assert_eq!(result, Err(crate::Error::Mem));
        }
        assert_eq!(decoder.total_in(), LZMA_ALONE_HEADER_SIZE as u64);
        assert!(!decoder.is_finished());

        decoder.reset();
        let result = decoder.process(&encoded, &mut output, LzmaAction::Finish);
        assert_eq!(result, Ok((encoded.len(), 13)));
    }

    /// Decodes a whole file and drops the output, so that only the decoder needs memory.
    fn decode_without_output(decoder: &mut Decoder, input: &[u8]) -> Result<u64, crate::Error> {
        let mut buffer = [0; 1000];
        let mut offset = 0;
        while !decoder.is_finished() {
            let result = decoder.process(&input[offset..], &mut buffer, LzmaAction::Finish);
            offset += result?.0;
        }
        Ok(decoder.total_out())
    }

    /// Returns `data` as a file without its size in the header. The decoder does not check the
    /// dictionary size, so the header can have any.
    fn compress(data: &[u8], (lc, lp): (u32, u32), dict_size: u32) -> Vec<u8> {
        let options = LzmaOptions::builder()
            .dict_size(1 << 12)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(lc).unwrap())
            .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
            .end_marker(EndMarkerMode::Enabled)
            .build();
        let mut encoder = RawEncoder::with_header(options, encode_header).unwrap();
        let mut file = run_stream(data, 5000, 5000, |input, output, action| {
            let result = encoder.process(input, output, action);
            (result, encoder.is_finished())
        });
        file[1..5].copy_from_slice(&dict_size.to_le_bytes());
        file
    }

    #[test]
    fn the_memory_usage_is_the_most_that_the_decoder_requests() {
        let data = b"not much data ".repeat(500);
        for literal_bits in [(0, 0), (3, 0), (4, 0), (8, 4)] {
            for dict_size in [1 << 12, 5000, 1 << 16, (1 << 22) + 1, 1 << 24] {
                let unknown_size = compress(&data, literal_bits, dict_size);
                let mut known_size = unknown_size.clone();
                known_size[5..13].copy_from_slice(&(data.len() as u64).to_le_bytes());

                let [unknown_usage, known_usage] = [unknown_size, known_size].map(|file| {
                    let (usage, used) = measure_memory(|| {
                        let mut decoder = Box::new(Decoder::new().unwrap());
                        let result = decode_without_output(&mut decoder, &file);
                        assert_eq!(result, Ok(data.len() as u64));
                        decoder.memory_usage()
                    });
                    assert!(used <= usage, "{used} is more than {usage}");
                    // SDK 9.20 does not round the size of the dictionary up.
                    let rounding = if dict_size < 1 << 22 { 0 } else { 1 << 20 };
                    assert!(used + rounding + (1 << 13) >= usage, "{used} of {usage}");
                    usage
                });
                assert!(known_usage <= unknown_usage);
                if dict_size > 1 << 13 {
                    let saved = unknown_usage - known_usage;
                    assert!(saved >= u64::from(dict_size) - (1 << 13), "{dict_size}");
                }
            }
        }
    }

    #[test]
    fn files_never_need_memory_for_two_decoders() {
        let data = b"not much data ".repeat(500);
        // A large dictionary with few probabilities, and the other way round.
        let files = [((0, 0), 1 << 23), ((8, 4), 1 << 12)];
        let files = files.map(|(literal_bits, size)| compress(&data, literal_bits, size));
        let usages = files.each_ref().map(|file| {
            let mut decoder = Decoder::new().unwrap();
            decode_without_output(&mut decoder, file).unwrap();
            decoder.memory_usage()
        });
        let ((), used) = measure_memory(|| {
            let mut decoder = Decoder::new().unwrap();
            for file in files.iter().chain(&files) {
                decode_without_output(&mut decoder, file).unwrap();
                decoder.reset();
            }
        });
        let limit = usages[0].max(usages[1]);
        assert!(used <= limit, "{used} is more than {limit}");
    }
}
