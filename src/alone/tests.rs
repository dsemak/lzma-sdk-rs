//! Tests of the `.lzma` header, failed allocations and the memory of the decoder.

use super::encoder::encode_header;
use super::{Decoder, Encoder, LZMA_ALONE_HEADER_SIZE};
use crate::coder::{FilterCoder, LzmaEnc};
use crate::lzma::{EndMarkerMode, LiteralContextBits, LiteralPosBits};
use crate::testing::alloc::{measure_memory, without_memory};
use crate::testing::run_stream;
use crate::{LzmaAction, LzmaOptions, Preset, RawEncoder};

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
