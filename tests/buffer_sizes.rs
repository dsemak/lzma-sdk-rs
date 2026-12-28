//! Decodes streams through input and output buffers of many sizes.

use std::fs;
use std::path::Path;

use lzma_sdk::alone::LZMA_ALONE_HEADER_SIZE;
use lzma_sdk::lzma::{EndMarkerMode, LzmaCompressedData};
use lzma_sdk::xz::Filter;
use lzma_sdk::{
    AloneDecoder, AloneEncoder, Decoder, Encoder, Error, Lzma2Decoder, Lzma2Encoder, Lzma2Options,
    Lzma2Property, LzmaAction, LzmaOptions, LzmaProps, RawDecoder, RawEncoder, XzOptions,
};

const DICT_SIZE: u32 = 1 << 12;

enum AnyDecoder {
    Raw(RawDecoder),
    Lzma2(Lzma2Decoder),
    Xz(Box<Decoder>),
    Alone(AloneDecoder),
}

impl AnyDecoder {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize), Error> {
        match self {
            Self::Raw(decoder) => decoder.process(input, output, action),
            Self::Lzma2(decoder) => decoder.process(input, output, action),
            Self::Xz(decoder) => decoder.process(input, output, action),
            Self::Alone(decoder) => decoder.process(input, output, action),
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Raw(decoder) => decoder.is_finished(),
            Self::Lzma2(decoder) => decoder.is_finished(),
            Self::Xz(decoder) => decoder.is_finished(),
            Self::Alone(decoder) => decoder.is_finished(),
        }
    }

    fn totals(&self) -> (u64, u64) {
        match self {
            Self::Raw(decoder) => (decoder.total_in(), decoder.total_out()),
            Self::Lzma2(decoder) => (decoder.total_in(), decoder.total_out()),
            Self::Xz(decoder) => (decoder.total_in(), decoder.total_out()),
            Self::Alone(decoder) => (decoder.total_in(), decoder.total_out()),
        }
    }
}

enum Format {
    Raw(LzmaProps),
    Lzma2(Lzma2Property),
    Xz,
    Alone,
}

struct Sample {
    name: String,
    format: Format,
    compressed: Vec<u8>,
    payload: Vec<u8>,
    /// Size of the first stream, if padding and a second one follow.
    first_stream_len: Option<usize>,
}

impl Sample {
    /// The result of decoding only the first `len` bytes.
    fn result_of_prefix(&self, len: usize) -> Result<(), Error> {
        let padding = self
            .first_stream_len
            .and_then(|stream_len| len.checked_sub(stream_len));
        match padding {
            Some(0 | 4) => Ok(()),
            Some(1..=3) => Err(Error::Data),
            _ => Err(Error::InputEof),
        }
    }

    fn decoder(&self) -> AnyDecoder {
        match &self.format {
            Format::Raw(props) => AnyDecoder::Raw(RawDecoder::new(props).unwrap()),
            Format::Lzma2(property) => AnyDecoder::Lzma2(Lzma2Decoder::new(*property).unwrap()),
            Format::Xz => AnyDecoder::Xz(Box::new(Decoder::new().unwrap())),
            Format::Alone => AnyDecoder::Alone(AloneDecoder::new().unwrap()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum FinishTime {
    /// With the last piece of input.
    Early,
    /// In calls without input, after all of it was consumed.
    Late,
}

struct Decoded {
    output: Vec<u8>,
    totals: (u64, u64),
    result: Result<(), Error>,
}

/// Decodes until the stream ends or fails.
fn decode(
    decoder: &mut AnyDecoder,
    input: &[u8],
    input_len: usize,
    output_len: usize,
    finish_time: FinishTime,
) -> Decoded {
    let mut buffer = vec![0_u8; output_len];
    let mut output = Vec::new();
    let mut offset = 0;

    let result = loop {
        let end = input.len().min(offset + input_len);
        let is_last = match finish_time {
            FinishTime::Early => end == input.len(),
            FinishTime::Late => offset == input.len(),
        };
        let action = if is_last {
            LzmaAction::Finish
        } else {
            LzmaAction::Run
        };

        match decoder.process(&input[offset..end], &mut buffer, action) {
            Ok((consumed, written)) => {
                offset += consumed;
                output.extend_from_slice(&buffer[..written]);
                if decoder.is_finished() && offset == input.len() {
                    break Ok(());
                }
                assert!(consumed != 0 || written != 0, "no progress and no error");
            }
            Err(error) => break Err(error),
        }
    };

    Decoded {
        output,
        totals: decoder.totals(),
        result,
    }
}

fn text(len: usize) -> Vec<u8> {
    b"every buffer size gives the same bytes; "
        .iter()
        .copied()
        .cycle()
        .take(len)
        .collect()
}

fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

fn lzma_options() -> LzmaOptions {
    LzmaOptions::default()
        .with_dict_size(DICT_SIZE)
        .unwrap()
        .with_end_marker(EndMarkerMode::Enabled)
}

fn compress_raw(payload: &[u8], end_marker: EndMarkerMode) -> LzmaCompressedData {
    let mut encoder = RawEncoder::new(lzma_options().with_end_marker(end_marker));
    encoder
        .process(payload, &mut [], LzmaAction::Finish)
        .unwrap();
    encoder.encoded().unwrap().clone()
}

fn compress_xz(payload: &[u8], options: XzOptions) -> Vec<u8> {
    let mut encoder = Encoder::new(options);
    encoder
        .process(payload, &mut [], LzmaAction::Finish)
        .unwrap();
    encoder.encoded().unwrap().compressed.clone()
}

fn compress_alone(payload: &[u8]) -> Vec<u8> {
    let mut encoder = AloneEncoder::new(lzma_options());
    let mut output = vec![0_u8; payload.len() * 2 + 1024];
    let (_, written) = encoder
        .process(payload, &mut output, LzmaAction::Finish)
        .unwrap();
    assert!(encoder.is_finished());
    output.truncate(written);
    output
}

fn samples_of(name: &str, payload: &[u8]) -> Vec<Sample> {
    let raw = compress_raw(payload, EndMarkerMode::Enabled);

    let mut lzma2 = Lzma2Encoder::new(
        Lzma2Options::default()
            .with_lzma_options(LzmaOptions::default().with_dict_size(DICT_SIZE).unwrap()),
    );
    lzma2.process(payload, &mut [], LzmaAction::Finish).unwrap();
    let lzma2 = lzma2.encoded().unwrap().clone();

    let xz = compress_xz(payload, XzOptions::default());
    let two_streams = Sample {
        name: format!(".xz with two streams, {name}"),
        format: Format::Xz,
        compressed: [xz.as_slice(), &[0; 4], &xz].concat(),
        payload: [payload, payload].concat(),
        first_stream_len: Some(xz.len()),
    };

    let sample = |format_name: &str, format, compressed, payload: &[u8]| Sample {
        name: format!("{format_name}, {name}"),
        format,
        compressed,
        payload: payload.to_vec(),
        first_stream_len: None,
    };

    let mut samples = vec![
        sample(
            "raw LZMA",
            Format::Raw(raw.properties().unwrap()),
            raw.compressed,
            payload,
        ),
        sample(
            "LZMA2",
            Format::Lzma2(lzma2.property),
            lzma2.compressed,
            payload,
        ),
        sample(".lzma", Format::Alone, compress_alone(payload), payload),
        sample(".xz", Format::Xz, xz, payload),
        two_streams,
    ];

    // The encoder supports filters since SDK 16.04 and sizes in the block header since 19.00.
    if cfg!(not(feature = "sdk-9-20")) {
        for (filter_name, filter) in [
            (".xz with delta", Filter::Delta { distance: 4 }),
            (".xz with x86", Filter::X86),
        ] {
            let compressed = compress_xz(payload, XzOptions::default().with_filter(filter));
            samples.push(sample(filter_name, Format::Xz, compressed, payload));
        }
    }
    if cfg!(not(any(feature = "sdk-9-20", feature = "sdk-16-04"))) {
        let options = XzOptions::default().with_force_write_sizes_in_header(true);
        let compressed = compress_xz(payload, options);
        samples.push(sample(".xz with sizes", Format::Xz, compressed, payload));
    }

    samples
}

/// A `.lzma` stream of 100 zero bytes without an end marker, checked with XZ Utils 5.8.5. All bits
/// of the data are zero, so to the SDK it looks finished after every byte.
fn zero_bits() -> Sample {
    let mut compressed = vec![0x5d];
    compressed.extend_from_slice(&(1_u32 << 16).to_le_bytes());
    compressed.extend_from_slice(&100_u64.to_le_bytes());
    compressed.extend_from_slice(&[0; 39]);

    Sample {
        name: ".lzma with zero bits".into(),
        format: Format::Alone,
        compressed,
        payload: vec![0; 100],
        first_stream_len: None,
    }
}

fn small_samples() -> Vec<Sample> {
    let mut samples = samples_of("empty", &[]);
    samples.extend(samples_of("one byte", b"x"));
    samples.extend(samples_of("text", &text(300)));
    samples.extend(samples_of("noise", &noise(100)));
    samples.extend(samples_of("zeros", &[0; 600]));
    samples.push(zero_bits());
    samples
}

fn assert_decodes(sample: &Sample, input_len: usize, output_len: usize) {
    for finish_time in [FinishTime::Early, FinishTime::Late] {
        let context = format!(
            "{}: input by {input_len}, output by {output_len}, {finish_time:?}",
            sample.name
        );
        let decoded = decode(
            &mut sample.decoder(),
            &sample.compressed,
            input_len,
            output_len,
            finish_time,
        );

        assert_eq!(decoded.result, Ok(()), "{context}");
        assert!(decoded.output == sample.payload, "{context}: wrong output");
        assert_eq!(
            decoded.totals,
            (sample.compressed.len() as u64, sample.payload.len() as u64),
            "{context}"
        );
    }
}

#[test]
fn small_streams_decode_with_any_buffer_sizes() {
    for sample in small_samples() {
        let payload_len = sample.payload.len();
        for input_len in [1, 2, 3, 5, 13, 14, sample.compressed.len()] {
            for output_len in (1..=9).chain([64, payload_len.max(1), payload_len + 1, 4096]) {
                assert_decodes(&sample, input_len, output_len);
            }
        }
    }
}

#[test]
fn streams_larger_than_the_dictionary_decode_with_any_buffer_sizes() {
    let mut payload = text(9_000);
    payload.extend(noise(70_000));
    payload.extend(text(9_000));

    for sample in samples_of("large", &payload) {
        for (input_len, output_len) in [
            (sample.compressed.len(), 1),
            (sample.compressed.len(), 4095),
            (sample.compressed.len(), 4096),
            (sample.compressed.len(), sample.payload.len()),
            (1, sample.payload.len()),
            (1, 100),
            (4097, 4097),
        ] {
            assert_decodes(&sample, input_len, output_len);
        }
    }
}

#[test]
fn streams_decode_with_buffer_sizes_that_change_between_calls() {
    let sizes = [0, 1, 2, 3, 5, 8, 21, 100];

    for sample in small_samples() {
        for seed in 1..=40_u32 {
            let context = format!("{}, seed {seed}", sample.name);
            let mut random = seed.wrapping_mul(0x9e37_79b9);
            let mut next_size = || {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                sizes[(random >> 16) as usize % sizes.len()]
            };
            let input = &sample.compressed;
            let mut decoder = sample.decoder();
            let mut output = Vec::new();
            let mut offset = 0;
            let mut action = LzmaAction::Run;
            let mut calls = 0;

            while !(decoder.is_finished() && offset == input.len()) {
                calls += 1;
                assert!(calls < 20_000, "{context}: the stream does not end");

                let mut end = input.len().min(offset + next_size());
                if end == input.len() {
                    action = LzmaAction::Finish;
                }
                // After `Finish` the caller passes all the input that is left.
                if matches!(action, LzmaAction::Finish) {
                    end = input.len();
                }
                let mut buffer = vec![0_u8; next_size()];

                match decoder.process(&input[offset..end], &mut buffer, action) {
                    Ok((consumed, written)) => {
                        offset += consumed;
                        output.extend_from_slice(&buffer[..written]);
                    }
                    Err(Error::OutputEof) if buffer.is_empty() => {}
                    Err(error) => panic!("{context}: {error}"),
                }
            }

            assert!(output == sample.payload, "{context}: wrong output");
        }
    }
}

#[test]
fn bytes_after_the_end_of_the_stream_are_not_consumed() {
    let mut samples = small_samples();
    // After an `.xz` stream only padding or another stream may follow.
    samples.retain(|sample| !matches!(sample.format, Format::Xz));

    for sample in samples {
        let input = [sample.compressed.as_slice(), b"other data"].concat();

        for output_len in [1, 7, sample.payload.len().max(1), 4096] {
            for action in [LzmaAction::Run, LzmaAction::Finish] {
                let context = format!("{}: output by {output_len}, {action:?}", sample.name);
                let mut decoder = sample.decoder();
                let mut buffer = vec![0_u8; output_len];
                let mut output = Vec::new();
                let mut offset = 0;

                while !decoder.is_finished() {
                    let (consumed, written) = decoder
                        .process(&input[offset..], &mut buffer, action)
                        .unwrap_or_else(|error| panic!("{context}: {error}"));
                    let progress = consumed != 0 || written != 0 || decoder.is_finished();
                    assert!(progress, "{context}: no progress and no error");
                    offset += consumed;
                    output.extend_from_slice(&buffer[..written]);
                }

                assert_eq!(offset, sample.compressed.len(), "{context}");
                assert!(output == sample.payload, "{context}: wrong output");
            }
        }
    }
}

#[test]
fn finish_with_an_exact_output_buffer_ends_the_stream_in_one_call() {
    for sample in small_samples() {
        let mut decoder = sample.decoder();
        let mut output = vec![0_u8; sample.payload.len()];

        let result = decoder.process(&sample.compressed, &mut output, LzmaAction::Finish);

        let expected = (sample.compressed.len(), sample.payload.len());
        assert_eq!(result, Ok(expected), "{}", sample.name);
        assert!(output == sample.payload, "{}", sample.name);
        assert!(decoder.is_finished(), "{}", sample.name);
    }
}

#[test]
fn truncated_streams_fail() {
    for sample in small_samples() {
        for len in 0..sample.compressed.len() {
            let expected = sample.result_of_prefix(len);

            for (input_len, output_len) in [(len.max(1), 1), (len.max(1), 4096), (1, 7)] {
                for finish_time in [FinishTime::Early, FinishTime::Late] {
                    let decoded = decode(
                        &mut sample.decoder(),
                        &sample.compressed[..len],
                        input_len,
                        output_len,
                        finish_time,
                    );

                    let context = format!("{}: first {len} bytes", sample.name);
                    assert_eq!(decoded.result, expected, "{context}");
                    assert!(sample.payload.starts_with(&decoded.output), "{context}");
                }
            }
        }
    }
}

#[test]
fn corrupted_streams_end_the_same_way_with_any_buffer_sizes() {
    for sample in small_samples() {
        for position in 0..sample.compressed.len() {
            // A wrong dictionary size in the `.lzma` header can ask for 4 GiB.
            if matches!(sample.format, Format::Alone) && (1..5).contains(&position) {
                continue;
            }
            let mut input = sample.compressed.clone();
            input[position] ^= 0x10;

            let [whole, by_bytes, small] =
                [(input.len(), 1 << 16), (1, 1), (7, 5)].map(|(input_len, output_len)| {
                    decode(
                        &mut sample.decoder(),
                        &input,
                        input_len,
                        output_len,
                        FinishTime::Early,
                    )
                });

            let context = format!("{}: byte {position}", sample.name);
            assert_eq!(whole.result, by_bytes.result, "{context}");
            assert_eq!(whole.result, small.result, "{context}");
            if whole.result.is_ok() {
                assert!(whole.output == by_bytes.output, "{context}: wrong output");
                assert!(whole.output == small.output, "{context}: wrong output");
            }
        }
    }
}

#[test]
fn input_eof_is_repeated_and_does_not_lose_data() {
    for sample in small_samples() {
        // Half of the input would end in the padding between two streams.
        let (first, second) = sample.compressed.split_at(sample.compressed.len() / 3);
        let mut decoder = sample.decoder();
        let mut decoded = decode(&mut decoder, first, first.len(), 5, FinishTime::Early);
        assert_eq!(decoded.result, Err(Error::InputEof), "{}", sample.name);

        let again = decoder.process(&[], &mut [0; 5], LzmaAction::Finish);
        assert_eq!(again, Err(Error::InputEof), "{}", sample.name);

        // `.lzma` refuses a header that is too short without taking its bytes.
        let taken = usize::try_from(decoder.totals().0).unwrap();
        let rest = [&first[taken..], second].concat();
        let rest = decode(&mut decoder, &rest, rest.len(), 5, FinishTime::Early);
        assert_eq!(rest.result, Ok(()), "{}", sample.name);
        decoded.output.extend_from_slice(&rest.output);
        assert!(decoded.output == sample.payload, "{}", sample.name);
    }
}

#[test]
fn finish_with_an_empty_output_buffer_asks_for_output() {
    for sample in samples_of("text", &text(300)) {
        let mut decoder = sample.decoder();
        let mut offset = 0;

        let error = loop {
            match decoder.process(&sample.compressed[offset..], &mut [], LzmaAction::Finish) {
                Ok((consumed, written)) => {
                    assert_eq!(written, 0, "{}", sample.name);
                    assert_ne!(consumed, 0, "{}", sample.name);
                    offset += consumed;
                }
                Err(error) => break error,
            }
        };
        assert_eq!(error, Error::OutputEof, "{}", sample.name);
        assert_eq!(decoder.totals(), (offset as u64, 0), "{}", sample.name);

        let rest = &sample.compressed[offset..];
        let decoded = decode(&mut decoder, rest, rest.len().max(1), 7, FinishTime::Early);
        assert_eq!(decoded.result, Ok(()), "{}", sample.name);
        assert!(decoded.output == sample.payload, "{}", sample.name);
    }
}

#[test]
fn run_with_an_empty_output_buffer_waits_for_output() {
    let mut samples = samples_of("text", &text(300));
    samples.push(zero_bits());

    for sample in &samples {
        // `Finish` with a full buffer makes the decoder hold back the next byte.
        for hold_byte in [false, true] {
            let context = format!("{}, held byte: {hold_byte}", sample.name);
            let mut decoder = sample.decoder();
            let mut output = Vec::new();
            let mut offset = 0;

            if hold_byte {
                while output.is_empty() {
                    let mut buffer = [0_u8; 1];
                    let (consumed, written) = decoder
                        .process(
                            &sample.compressed[offset..],
                            &mut buffer,
                            LzmaAction::Finish,
                        )
                        .unwrap();
                    offset += consumed;
                    output.extend_from_slice(&buffer[..written]);
                }
            }

            loop {
                let (consumed, written) = decoder
                    .process(&sample.compressed[offset..], &mut [], LzmaAction::Run)
                    .unwrap();
                assert_eq!(written, 0, "{context}");
                if consumed == 0 {
                    break;
                }
                offset += consumed;
            }

            let rest = &sample.compressed[offset..];
            assert!(!rest.is_empty(), "{context}");
            for _ in 0..3 {
                let result = decoder.process(rest, &mut [], LzmaAction::Run);
                assert_eq!(result, Ok((0, 0)), "{context}");
            }

            let decoded = decode(&mut decoder, rest, rest.len(), 7, FinishTime::Early);
            assert_eq!(decoded.result, Ok(()), "{context}");
            output.extend_from_slice(&decoded.output);
            assert!(output == sample.payload, "{context}: wrong output");
        }
    }
}

#[test]
fn alone_header_without_data_is_consumed() {
    let payload = text(300);
    let compressed = compress_alone(&payload);
    let (header, data) = compressed.split_at(LZMA_ALONE_HEADER_SIZE);
    let mut decoder = AnyDecoder::Alone(AloneDecoder::new().unwrap());

    let result = decoder.process(header, &mut [0; 5], LzmaAction::Finish);
    assert_eq!(result, Ok((LZMA_ALONE_HEADER_SIZE, 0)));
    let result = decoder.process(&[], &mut [0; 5], LzmaAction::Finish);
    assert_eq!(result, Err(Error::InputEof));

    let decoded = decode(&mut decoder, data, data.len(), 5, FinishTime::Early);
    assert_eq!(decoded.result, Ok(()));
    assert_eq!(decoded.output, payload);
}

#[test]
fn reset_drops_a_byte_that_was_held_back() {
    let first = samples_of("text", &text(300));
    let second = samples_of("noise", &noise(100));

    for (first, second) in first.iter().zip(&second) {
        // `.lzma` decoders have no `reset`.
        if matches!(first.format, Format::Alone) {
            continue;
        }
        let mut decoder = first.decoder();
        decoder
            .process(&first.compressed, &mut [0; 5], LzmaAction::Finish)
            .unwrap();

        match &mut decoder {
            AnyDecoder::Raw(decoder) => decoder.reset(),
            AnyDecoder::Lzma2(decoder) => decoder.reset(),
            AnyDecoder::Xz(decoder) => decoder.reset(),
            AnyDecoder::Alone(_) => {}
        }

        let input = &second.compressed;
        let decoded = decode(&mut decoder, input, input.len(), 5, FinishTime::Early);
        assert_eq!(decoded.result, Ok(()), "{}", second.name);
        assert!(decoded.output == second.payload, "{}", second.name);
    }
}

#[test]
fn an_error_after_the_last_byte_does_not_lose_the_output() {
    let payload = text(300);
    let mut compressed = compress_xz(&payload, XzOptions::default());
    *compressed.last_mut().unwrap() ^= 1;
    let mut decoder = Decoder::new().unwrap();
    let mut output = vec![0_u8; payload.len()];

    let (_, written) = decoder
        .process(&compressed, &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(output[..written], payload);
    assert!(!decoder.is_finished());

    for action in [LzmaAction::Finish, LzmaAction::Run] {
        let result = decoder.process(&[], &mut output, action);
        assert_eq!(result, Err(Error::Crc));
    }
}

#[test]
fn raw_stream_without_an_end_marker_finishes_when_the_input_and_the_output_end() {
    let payload = text(300);
    let raw = compress_raw(&payload, EndMarkerMode::Disabled);
    let props = raw.properties().unwrap();
    let mut output = vec![0_u8; payload.len()];

    let mut decoder = RawDecoder::new(&props).unwrap();
    let result = decoder.process(&raw.compressed, &mut output, LzmaAction::Finish);
    assert_eq!(result, Ok((raw.compressed.len(), payload.len())));
    assert_eq!(output, payload);
    assert!(decoder.is_finished());

    let mut decoder = RawDecoder::new(&props).unwrap();
    decoder
        .process(&raw.compressed, &mut output, LzmaAction::Run)
        .unwrap();
    assert!(!decoder.is_finished());
    let result = decoder.process(&[], &mut [], LzmaAction::Finish);
    assert_eq!(result, Ok((0, 0)));
    assert!(decoder.is_finished());
}

#[test]
fn raw_stream_leaves_data_after_a_full_output_buffer() {
    let payload = text(300);
    let raw = compress_raw(&payload, EndMarkerMode::Disabled);
    let input = [raw.compressed.as_slice(), b"other data"].concat();
    let mut decoder = RawDecoder::new(&raw.properties().unwrap()).unwrap();
    let mut output = vec![0_u8; payload.len()];

    let result = decoder.process(&input, &mut output, LzmaAction::Finish);

    assert_eq!(result, Ok((raw.compressed.len(), payload.len())));
    assert_eq!(output, payload);
    assert!(!decoder.is_finished());
}

#[test]
fn raw_stream_without_an_end_marker_fails_if_the_output_has_room_left() {
    let payload = text(300);
    let raw = compress_raw(&payload, EndMarkerMode::Disabled);
    let props = raw.properties().unwrap();

    for output_len in [payload.len() + 1, payload.len() + 50] {
        let mut decoder = AnyDecoder::Raw(RawDecoder::new(&props).unwrap());
        let input = &raw.compressed;
        let decoded = decode(
            &mut decoder,
            input,
            input.len(),
            output_len,
            FinishTime::Early,
        );
        assert_eq!(decoded.result, Err(Error::InputEof));
        assert_eq!(decoded.output, payload);
    }

    let mut decoder = RawDecoder::new(&props).unwrap();
    let mut output = vec![0_u8; payload.len()];
    decoder
        .process(&raw.compressed, &mut output, LzmaAction::Finish)
        .unwrap();
    assert!(decoder.is_finished());
    let result = decoder.process(&[], &mut [0; 1], LzmaAction::Finish);
    assert_eq!(result, Err(Error::InputEof));
}

#[test]
fn raw_stream_is_not_finished_in_the_middle_of_a_symbol() {
    let payload = noise(8);
    let raw = compress_raw(&payload, EndMarkerMode::Disabled);
    // After this payload the next symbol needs two bytes, so the decoder keeps the extra one.
    let input = [raw.compressed.as_slice(), &[0]].concat();
    let mut decoder = RawDecoder::new(&raw.properties().unwrap()).unwrap();
    let mut output = [0_u8; 64];

    let result = decoder.process(&input, &mut output, LzmaAction::Run);
    assert_eq!(result, Ok((input.len(), payload.len())));

    let result = decoder.process(&[], &mut [], LzmaAction::Finish);
    assert_eq!(result, Err(Error::OutputEof));
    let result = decoder.process(&[], &mut output, LzmaAction::Finish);
    assert_eq!(result, Err(Error::InputEof));
    assert!(!decoder.is_finished());
}

#[test]
fn lzma_files_from_xz_utils_decode_or_fail_with_any_buffer_sizes() {
    const TEXT: &[u8] = b"Hello\nWorld!\n";

    for (name, expected) in [
        ("good-known_size-with_eopm.lzma", Ok(())),
        ("good-known_size-without_eopm.lzma", Ok(())),
        ("good-unknown_size-with_eopm.lzma", Ok(())),
        ("bad-too_big_size-with_eopm.lzma", Err(Error::Data)),
        ("bad-too_small_size-without_eopm-1.lzma", Err(Error::Data)),
        ("bad-too_small_size-without_eopm-2.lzma", Err(Error::Data)),
        ("bad-too_small_size-without_eopm-3.lzma", Err(Error::Data)),
        ("bad-unknown_size-without_eopm.lzma", Err(Error::InputEof)),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/lzma")
            .join(name);
        let input = fs::read(path).unwrap_or_else(|error| panic!("{name}: {error}"));

        for input_len in [1, 2, 7, 13, 14, input.len()] {
            for output_len in 1..=20 {
                for finish_time in [FinishTime::Early, FinishTime::Late] {
                    let mut decoder = AnyDecoder::Alone(AloneDecoder::new().unwrap());
                    let decoded = decode(&mut decoder, &input, input_len, output_len, finish_time);

                    let context = format!(
                        "{name}: input by {input_len}, output by {output_len}, {finish_time:?}"
                    );
                    assert_eq!(decoded.result, expected, "{context}");
                    if expected.is_ok() {
                        assert_eq!(decoded.output, TEXT, "{context}");
                    }
                }
            }
        }
    }
}
