//! Tests of the `.lzma` header, failed allocations and the memory of the decoder.

use super::encoder::encode_header;
use super::{Decoder, Encoder, LZMA_ALONE_HEADER_SIZE};
use crate::coder::{FilterCoder, LzmaEnc};
use crate::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits};
use crate::testing::alloc::{measure_memory, without_memory};
use crate::testing::{mixed, run_stream};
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
        93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 41, 29, 32, 0,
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
        93, 0, 16, 0, 0, 14, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 42, 104, 23, 21, 255, 255, 117, 248, 0, 0,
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
    let enc = LzmaEnc::new(&props, FilterCoder::encoder(&[]).unwrap()).unwrap();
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
        93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 41, 29, 32, 0,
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
        93, 0, 16, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 36, 25, 73, 152, 111, 5, 21, 39, 39, 13, 118,
        120, 208, 41, 29, 32, 0,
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
