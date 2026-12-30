//! Legacy `.lzma` (`LZMA_Alone`) container helpers.

use std::fmt;

use crate::error::{invalid_option, Error, Result};
use crate::lzma::StreamEnd;
use crate::{fmt_coder, LzmaAction, LzmaOptions, LzmaProps, RawDecoder, RawEncoder};

/// Size of the legacy `.lzma` header in bytes.
pub const LZMA_ALONE_HEADER_SIZE: usize = 1 + 4 + 8;

const UNKNOWN_UNCOMPRESSED_SIZE: u64 = u64::MAX;

/// Largest sum of `lc` and `lp` that `xz` accepts.
const MAX_LC_LP: u32 = 4;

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

/// Incremental `.lzma` decoder.
pub struct Decoder {
    header: Vec<u8>,
    inner: Option<RawDecoder>,
    /// Error found before `inner` was set.
    error: Option<Error>,
}

impl Decoder {
    /// Creates a new `.lzma` decoder.
    pub fn new() -> Result<Self> {
        Ok(Self {
            header: Vec::with_capacity(LZMA_ALONE_HEADER_SIZE),
            inner: None,
            error: None,
        })
    }

    /// Decodes the next chunk of `.lzma` input into `output`.
    ///
    /// [`LzmaAction::Finish`] only says that no input follows after `input`. The output may be of
    /// any size: repeat the call with the input that is left until [`Self::is_finished`] returns
    /// `true`. After that every call returns `Ok((0, 0))` and uses no input.
    ///
    /// # Errors
    ///
    /// Returns an error if the header or the data is corrupted, or [`Error::Param`] if `action` is a
    /// flushing action.
    ///
    /// With [`LzmaAction::Finish`] a call that can neither consume input nor write output before
    /// the end of the stream fails with [`Error::InputEof`] if the stream is truncated, or with
    /// [`Error::OutputEof`] if `output` is empty and there is more to write. These two errors do not
    /// change the decoder.
    ///
    /// After any other error, including a failed allocation of the dictionary, every call returns
    /// the same error. Create a new decoder to try again. If a call uses input after the header or
    /// writes output before it finds the error, it returns `Ok` with the counts, and the next call
    /// returns the error.
    ///
    /// With SDK 9.20 the number of bytes decoded before damaged data depends on the buffer sizes.
    /// Before SDK 23.01 the input count may leave out the input used just before damaged data.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        if action.is_flush() {
            return Err(Error::Param);
        }

        if let Some(error) = &self.error {
            return Err(error.clone());
        }

        if let Some(inner) = &mut self.inner {
            return inner.process(input, output, action);
        }

        let needed = LZMA_ALONE_HEADER_SIZE.saturating_sub(self.header.len());
        if input.len() < needed {
            if action.is_finish() {
                return Err(Error::InputEof);
            }
            self.header.extend_from_slice(input);
            return Ok((input.len(), 0));
        }

        let (header_part, payload) = input.split_at(needed);
        let mut header = [0_u8; LZMA_ALONE_HEADER_SIZE];
        header[..self.header.len()].copy_from_slice(&self.header);
        header[self.header.len()..].copy_from_slice(header_part);

        match start_decoding(&header, payload, output, action) {
            Ok((inner, consumed, written)) => {
                self.header.extend_from_slice(header_part);
                self.inner = Some(inner);
                Ok((needed + consumed, written))
            }
            Err(error) => {
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Returns `true` once the decoder has finished the current stream.
    pub fn is_finished(&self) -> bool {
        self.inner.as_ref().is_some_and(RawDecoder::is_finished)
    }

    /// Returns the total number of encoded bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.header.len() as u64 + self.inner.as_ref().map_or(0, RawDecoder::total_in)
    }

    /// Returns the total number of decoded bytes produced so far.
    pub fn total_out(&self) -> u64 {
        self.inner.as_ref().map_or(0, RawDecoder::total_out)
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "AloneDecoder", totals, self.is_finished())
    }
}

/// Creates the decoder described by `header` and decodes the first chunk of `payload` with it.
///
/// Returns the decoder with the number of payload bytes consumed and output bytes written.
fn start_decoding(
    header: &[u8; LZMA_ALONE_HEADER_SIZE],
    payload: &[u8],
    output: &mut [u8],
    action: LzmaAction,
) -> Result<(RawDecoder, usize, usize)> {
    let header = decode_header(header)?;
    let end = match header.uncompressed_size {
        Some(size) => StreamEnd::Size(size),
        None => StreamEnd::Marker,
    };
    let mut decoder = RawDecoder::with_end(&header.props, end)?;

    // The header is progress even if there is nothing to decode yet.
    if payload.is_empty() {
        return Ok((decoder, 0, 0));
    }

    let (consumed, written) = decoder.process(payload, output, action)?;
    Ok((decoder, consumed, written))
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

/// Rounds `size` up to 2^n or 2^n + 2^(n-1), or to `u32::MAX` if there is no such number.
fn round_dict_size(size: u32) -> u32 {
    if size.is_power_of_two() {
        return size;
    }
    let Some(power) = size.checked_next_power_of_two() else {
        // The largest sum is 2^31 + 2^30.
        return if size <= 3 << 30 { 3 << 30 } else { u32::MAX };
    };
    let sum = power / 4 * 3;
    if size <= sum {
        sum
    } else {
        power
    }
}

struct AloneHeader {
    props: LzmaProps,
    uncompressed_size: Option<u64>,
}

fn decode_header(header: &[u8; LZMA_ALONE_HEADER_SIZE]) -> Result<AloneHeader> {
    let mut props = [0u8; crate::LZMA_PROPS_SIZE];
    props.copy_from_slice(&header[..crate::LZMA_PROPS_SIZE]);
    let props = LzmaProps::decode(&props)?;

    let dict_size = props.dict_size();
    if dict_size == 0 {
        return Err(invalid_option(
            "dict_size".into(),
            "expected a non-zero dictionary size".into(),
        ));
    }

    let uncompressed_size = u64::from_le_bytes(
        header[crate::LZMA_PROPS_SIZE..]
            .try_into()
            .expect("fixed-size length"),
    );

    Ok(AloneHeader {
        props,
        uncompressed_size: (uncompressed_size != UNKNOWN_UNCOMPRESSED_SIZE)
            .then_some(uncompressed_size),
    })
}

#[cfg(test)]
mod tests {
    use super::{encode_header, round_dict_size, Decoder, Encoder, LZMA_ALONE_HEADER_SIZE};
    use crate::chain::FilterChain;
    use crate::encode::testing::{mixed, run_stream};
    use crate::encode::LzmaEnc;
    use crate::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits};
    use crate::test_alloc::without_memory;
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
        let err = decoder
            .process(&[0u8; 4], &mut output, LzmaAction::Finish)
            .unwrap_err();
        assert_eq!(err, crate::Error::InputEof);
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
        const MIB: u32 = 1 << 20;
        for (size, expected) in [
            (1 << 12, 1 << 12),
            ((1 << 12) + 1, 3 << 11),
            (3 << 11, 3 << 11),
            ((3 << 11) + 1, 1 << 13),
            (5 * MIB, 6 * MIB),
            (7 * MIB, 8 * MIB),
            ((1 << 31) + 1, 3 << 30),
            (3 << 30, 3 << 30),
            ((3 << 30) + 1, u32::MAX),
        ] {
            assert_eq!(round_dict_size(size), expected, "{size}");
        }

        let options = LzmaOptions::default().with_dict_size(5 * MIB).unwrap();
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

        let rest = &encoded[4..];
        let result = without_memory(|| decoder.process(rest, &mut output, LzmaAction::Finish));
        assert_eq!(result, Err(crate::Error::Mem));
        assert_eq!(decoder.total_in(), 4);

        let result = decoder.process(rest, &mut output, LzmaAction::Finish);
        assert_eq!(result, Err(crate::Error::Mem));
        assert_eq!(decoder.total_in(), 4);
        assert!(!decoder.is_finished());
    }
}
