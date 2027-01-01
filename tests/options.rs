//! Presets and single `LZMA` options in all encoders.

use std::num::NonZeroU32;

use lzma_sdk::lzma::{
    Algorithm, EndMarkerMode, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder, PosBits,
};
use lzma_sdk::xz::{BlockHeader, Check};
use lzma_sdk::{
    AloneDecoder, AloneEncoder, Decoder, DecoderOptions, Encoder, Error, Lzma2Decoder,
    Lzma2Encoder, Lzma2Options, LzmaAction, LzmaOptions, LzmaOptionsBuilder, LzmaProps, Preset,
    RawDecoder, RawEncoder, Result, ThreadedEncoder, ThreadedOptions, XzOptions,
};

/// Passes all of `input` through an encoder or a decoder.
fn run(
    input: &[u8],
    mut process: impl FnMut(&[u8], &mut [u8]) -> (Result<(usize, usize)>, bool),
) -> Vec<u8> {
    let mut result = Vec::new();
    let mut buffer = vec![0_u8; 1 << 14];
    let mut rest = input;
    loop {
        let (counts, is_finished) = process(rest, &mut buffer);
        let (consumed, written) = counts.unwrap();
        rest = &rest[consumed..];
        result.extend_from_slice(&buffer[..written]);
        if is_finished {
            assert!(rest.is_empty());
            return result;
        }
        assert!(consumed != 0 || written != 0, "no progress and no error");
    }
}

macro_rules! run {
    ($coder:expr, $input:expr) => {{
        let mut coder = $coder.unwrap();
        run($input, |input, output| {
            let result = coder.process(input, output, LzmaAction::Finish);
            (result, coder.is_finished())
        })
    }};
}

fn encode_lzma2(data: &[u8], options: &LzmaOptions) -> Vec<u8> {
    let options = Lzma2Options::default().with_lzma_options(options.clone());
    run!(Lzma2Encoder::new(options), data)
}

fn assert_lzma2_round_trip(data: &[u8], options: &LzmaOptions) {
    let lzma2 = Lzma2Options::default().with_lzma_options(options.clone());
    let property = Lzma2Encoder::new(lzma2).unwrap().property();
    let encoded = encode_lzma2(data, options);
    assert!(
        run!(Lzma2Decoder::new(property), &encoded) == data,
        "LZMA2, {options:?}"
    );
}

fn assert_lzma_round_trip(data: &[u8], options: &LzmaOptions) {
    let options = options.clone().with_end_marker(EndMarkerMode::Enabled);
    let encoder = RawEncoder::new(options.clone()).unwrap();
    let props = LzmaProps::decode(&encoder.properties()).unwrap();
    let encoded = run!(Ok::<_, lzma_sdk::Error>(encoder), data);
    assert!(
        run!(RawDecoder::new(&props), &encoded) == data,
        "LZMA, {options:?}"
    );
}

/// Returns the next value of a simple random generator.
fn next_random(state: &mut u32) -> usize {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (*state >> 16) as usize
}

/// Returns random bytes of a small alphabet mixed with copies of earlier bytes, so that there are many
/// matches of different lengths.
fn sample(len: usize) -> Vec<u8> {
    let mut state = 1;
    let mut data = vec![0];
    while data.len() < len {
        let count = 1 + next_random(&mut state) % 30;
        if next_random(&mut state) % 4 == 0 {
            data.extend((0..count).map(|_| b'a' + (next_random(&mut state) % 16) as u8));
        } else {
            let start = next_random(&mut state) % data.len();
            let end = data.len().min(start + count);
            data.extend_from_within(start..end);
        }
    }
    data.truncate(len);
    data
}

#[test]
fn small_data_round_trips_with_every_preset() {
    let data = sample(20_000);
    for level in 0..=Preset::MAX_LEVEL {
        for is_extreme in [false, true] {
            let preset = Preset::new(level).unwrap().with_extreme(is_extreme);
            let options = LzmaOptions::from_preset(preset);
            // The hint keeps the memory use small. SDK 9.20 does not have it, and with the largest
            // dictionaries it needs hundreds of megabytes.
            #[cfg(feature = "sdk-9-20")]
            if level > 6 {
                continue;
            }
            #[cfg(not(feature = "sdk-9-20"))]
            let options = options.with_reduce_size(data.len() as u64);

            assert_lzma_round_trip(&data, &options);
            assert_lzma2_round_trip(&data, &options);
            let xz = XzOptions::default()
                .with_lzma2_options(Lzma2Options::default().with_lzma_options(options.clone()));
            let encoded = lzma_sdk::xz::compress(&data, &xz).unwrap().compressed;
            assert!(run!(Decoder::new(), &encoded) == data, "XZ, {preset:?}");
            let options = options.with_end_marker(EndMarkerMode::Enabled);
            let encoded = run!(AloneEncoder::new(options), &data);
            assert!(
                run!(AloneDecoder::new(), &encoded) == data,
                ".lzma, {preset:?}"
            );
        }
    }
}

#[test]
fn a_preset_works_without_a_size_hint() {
    let data = sample(20_000);
    let preset = Preset::new(0).unwrap();
    let encoded = lzma_sdk::xz::compress(&data, &XzOptions::from_preset(preset)).unwrap();
    // The property byte of a dictionary of 256 KiB.
    assert_eq!(encoded.compressed[14..17], [0x21, 1, 12]);
    assert!(run!(Decoder::new(), &encoded.compressed) == data);

    let lzma2 = lzma_sdk::lzma2::compress(&data, &Lzma2Options::from_preset(preset)).unwrap();
    assert_eq!(lzma2.property.raw(), 12);
    assert!(run!(Lzma2Decoder::new(lzma2.property), &lzma2.compressed) == data);
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn the_size_hint_makes_the_dictionary_smaller() {
    let data = sample(20_000);
    let hint = data.len() as u64;
    let options = LzmaOptions::default().with_reduce_size(hint);

    let encoder = RawEncoder::new(options.clone()).unwrap();
    let props = LzmaProps::decode(&encoder.properties()).unwrap();
    assert_eq!(props.dict_size(), 24 << 10);

    // The property byte of a dictionary of 24 KiB.
    let lzma2 = Lzma2Options::default().with_lzma_options(options);
    let encoder = Lzma2Encoder::new(lzma2.clone()).unwrap();
    assert_eq!(encoder.property().raw(), 5);
    let xz = XzOptions::default().with_lzma2_options(lzma2);
    let encoded = lzma_sdk::xz::compress(&data, &xz).unwrap().compressed;
    assert_eq!(encoded[14..17], [0x21, 1, 5]);
    assert!(run!(Decoder::new(), &encoded) == data);

    // The smaller one of two hints counts.
    #[cfg(not(feature = "sdk-16-04"))]
    for (size, property) in [(4096, 0), (1 << 20, 5)] {
        let encoded = lzma_sdk::xz::compress(&data, &xz.clone().with_reduce_size(size));
        assert_eq!(encoded.unwrap().compressed[16], property);
    }
}

#[test]
fn every_option_changes_the_output() {
    let data = sample(60_000);
    // With many match cycles all binary trees find the same matches.
    let small = || {
        LzmaOptions::builder()
            .dict_size(1 << 14)
            .unwrap()
            .match_cycles(NonZeroU32::new(3))
    };
    let base = encode_lzma2(&data, &small().build());
    let changes: [(&str, LzmaOptionsBuilder); 11] = [
        ("dict_size", small().dict_size(1 << 12).unwrap()),
        ("lc", small().literal_context_bits(LiteralContextBits::MIN)),
        (
            "lp",
            small().literal_pos_bits(LiteralPosBits::new(1).unwrap()),
        ),
        ("pb", small().pos_bits(PosBits::MIN)),
        ("algorithm", small().algorithm(Algorithm::Fast)),
        ("fast_bytes", small().fast_bytes(FastBytes::MIN)),
        ("hc4", small().match_finder(MatchFinder::HashChain4)),
        ("bt2", small().match_finder(MatchFinder::BinaryTree2)),
        ("bt3", small().match_finder(MatchFinder::BinaryTree3)),
        ("match_cycles 1", small().match_cycles(NonZeroU32::new(1))),
        ("automatic match_cycles", small().match_cycles(None)),
    ];
    let mut outputs = vec![("nothing", base)];
    for (name, options) in changes {
        let encoded = encode_lzma2(&data, &options.build());
        for (other, output) in &outputs {
            assert!(encoded != *output, "{name} has the same output as {other}");
        }
        outputs.push((name, encoded));
    }
}

#[test]
fn extreme_values_of_all_options_round_trip() {
    let mut data = sample(6000);
    data.resize(data.len() + 1000, 0);
    data.extend(sample(3000));
    let finders = [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ];
    // LZMA2 allows only a sum of 4 for `lc` and `lp`.
    let bits = [(0, 0, 0), (4, 0, 4), (0, 4, 4), (8, 4, 4)];
    for finder in finders {
        for algorithm in [Algorithm::Fast, Algorithm::Normal] {
            for fast_bytes in [FastBytes::MIN, FastBytes::MAX] {
                for match_cycles in [None, NonZeroU32::new(1), NonZeroU32::new(u32::MAX)] {
                    for (lc, lp, pb) in bits {
                        let options = LzmaOptions::builder()
                            .dict_size(LzmaOptions::MIN_DICT_SIZE)
                            .unwrap()
                            .match_finder(finder)
                            .algorithm(algorithm)
                            .fast_bytes(fast_bytes)
                            .match_cycles(match_cycles)
                            .literal_context_bits(LiteralContextBits::new(lc).unwrap())
                            .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
                            .pos_bits(PosBits::new(pb).unwrap())
                            .build();
                        if lc + lp <= 4 {
                            assert_lzma2_round_trip(&data, &options);
                        } else {
                            assert_lzma_round_trip(&data, &options);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
#[test]
fn all_hash_bits_round_trip() {
    let data = sample(20_000);
    for finder in [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ] {
        for bits in [16, 17, 24, 32] {
            let options = LzmaOptions::builder()
                .dict_size((1 << 18) + 1)
                .unwrap()
                .match_finder(finder)
                .hash_out_bits(bits)
                .unwrap()
                .build();
            assert_lzma2_round_trip(&data, &options);
        }
    }
}

#[test]
fn matches_up_to_the_end_of_the_input_are_found_in_full() {
    // Checksum of the output of the SDK without the faster comparison in `LzFindFast.c`. A match that
    // is too short still round trips.
    const EXPECTED: u32 = if cfg!(any(feature = "sdk-9-20", feature = "sdk-16-04")) {
        0x713b_44a1
    } else {
        0xfc55_e04c
    };

    let text = sample(300);
    let mut checksums = Vec::new();
    for fast_bytes in [5, 7, 8, 9, 15, 16, 17, 64, 273] {
        for finder in [
            MatchFinder::BinaryTree2,
            MatchFinder::BinaryTree3,
            MatchFinder::BinaryTree4,
        ] {
            let options = LzmaOptions::builder()
                .dict_size(1 << 12)
                .unwrap()
                .match_finder(finder)
                .fast_bytes(FastBytes::new(fast_bytes).unwrap())
                .build();
            let options = Lzma2Options::default().with_lzma_options(options);
            for len in (1..40).chain([63, 64, 65, 272, 273, 274]) {
                // One copy ends at a different byte, the other one at the end of the input. Since
                // SDK 19.00 the encoder reads the slice itself. It has no spare capacity, so a
                // sanitizer sees reads after it.
                let data = [&text[..], b"1", &text[..len], b"2", &text[..len]].concat();
                let data = data.into_boxed_slice();
                let encoded = lzma_sdk::lzma2::compress(&data, &options).unwrap();
                let decoder = Lzma2Decoder::new(encoded.property);
                assert!(
                    run!(decoder, &encoded.compressed) == *data,
                    "{finder:?}, {fast_bytes} fast bytes, match of {len} bytes"
                );
                checksums.extend(lzma_sdk::crc32(&encoded.compressed).to_le_bytes());
            }
        }
    }
    assert_eq!(lzma_sdk::crc32(&checksums), EXPECTED);
}

#[test]
fn hash_chains_follow_exactly_as_many_positions_as_asked() {
    // The long match at the end is only at the third position with the same four bytes.
    let long = [b"ABCD", &sample(200)[..]].concat();
    let data = [&long[..], b"1ABCD2ABCD3", &long].concat();
    let encode = |match_cycles| {
        let options = LzmaOptions::builder()
            .preset(Preset::new(0).unwrap())
            .match_cycles(NonZeroU32::new(match_cycles))
            .build();
        encode_lzma2(&data, &options)
    };
    assert!(encode(3) != encode(2));
    assert!(encode(3) == encode(4));
}

#[test]
fn every_encoder_refuses_options_that_the_sdk_does_not_have() {
    let is_since_23 = cfg!(any(feature = "sdk-23-01", feature = "sdk-26-00"));
    let small = || LzmaOptions::from_preset(Preset::new(0).unwrap());
    for (options, is_supported) in [
        (small().with_reduce_size(1), !cfg!(feature = "sdk-9-20")),
        (small().with_affinity(1), is_since_23),
        (
            small().with_affinity_in_group(1),
            cfg!(feature = "sdk-26-00"),
        ),
    ] {
        let lzma2 = Lzma2Options::default().with_lzma_options(options.clone());
        let xz = XzOptions::default().with_lzma2_options(lzma2.clone());
        for (name, error) in [
            ("raw", RawEncoder::new(options.clone()).err()),
            ("alone", AloneEncoder::new(options.clone()).err()),
            ("lzma2", Lzma2Encoder::new(lzma2.clone()).err()),
            (
                "lzma2::compress",
                lzma_sdk::lzma2::compress(b"a", &lzma2).err(),
            ),
            ("xz", Encoder::new(xz.clone()).err()),
            ("lzma memory", options.memory_usage().err()),
            ("lzma2 memory", lzma2.memory_usage().err()),
            ("xz memory", xz.memory_usage().err()),
            ("lzma decoder memory", options.decoder_memory_usage().err()),
            ("lzma2 decoder memory", lzma2.decoder_memory_usage().err()),
            ("xz decoder memory", xz.decoder_memory_usage().err()),
        ] {
            let is_expected = match error {
                None => is_supported,
                Some(Error::UnsupportedFeature(_)) => !is_supported,
                Some(_) => false,
            };
            assert!(is_expected, "{name}, {options:?}");
        }
    }
}

/// Checks the estimate against the block header that both `XZ` encoders write.
fn assert_header_matches(options: &XzOptions) {
    let data = sample(1000);
    let threaded = ThreadedOptions::new(options.clone(), NonZeroU32::new(2).unwrap());
    let limit = options.decoder_memory_usage().unwrap();
    for encoded in [
        run!(Encoder::new(options.clone()), &data),
        run!(ThreadedEncoder::new(threaded), &data),
    ] {
        let header = BlockHeader::parse(&encoded[12..], Check::Crc32.id()).unwrap();
        assert_eq!(header.memory_usage(), limit, "{options:?}");
        let with_limit = |limit| {
            let options = DecoderOptions::new().with_memory_limit(limit);
            Decoder::with_options(options)
        };
        assert!(run!(with_limit(limit), &encoded) == data, "{options:?}");
    }
}

#[test]
fn decoder_estimates_follow_the_block_size() {
    let lzma = LzmaOptions::from_preset(Preset::new(1).unwrap());
    for lzma2_block_size in [None, Some(1 << 14), Some(1 << 22)] {
        for block_size in [None, Some(700), Some(100_000), Some(1 << 30)] {
            let mut lzma2 = Lzma2Options::default().with_lzma_options(lzma.clone());
            if let Some(size) = lzma2_block_size {
                lzma2 = lzma2.with_block_size(size);
            }
            let mut xz = XzOptions::default().with_lzma2_options(lzma2);
            if let Some(size) = block_size {
                xz = xz.with_block_size(size);
            }
            assert_header_matches(&xz);
        }
    }
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn decoder_estimates_follow_the_size_hint() {
    let data = sample(1000);
    let lzma = LzmaOptions::from_preset(Preset::new(4).unwrap());
    let full = lzma.decoder_memory_usage().unwrap();
    for reduce_size in [0, 1000, 4097, 70_000, (1 << 20) + 1, u64::MAX] {
        let lzma = lzma.clone().with_reduce_size(reduce_size);
        let limit = lzma.decoder_memory_usage().unwrap();
        assert_eq!(limit < full, reduce_size < 1 << 21, "{reduce_size}");
        let encoded = run!(AloneEncoder::new(lzma.clone()), &data);
        assert!(run!(AloneDecoder::with_memory_limit(limit), &encoded) == data);

        let lzma2 = Lzma2Options::default().with_lzma_options(lzma);
        for block_size in [0, 100_000] {
            let xz = XzOptions::default()
                .with_lzma2_options(lzma2.clone())
                .with_block_size(block_size);
            assert_header_matches(&xz);
            #[cfg(not(feature = "sdk-16-04"))]
            assert_header_matches(&xz.with_reduce_size(reduce_size));
        }
    }
}

#[test]
fn only_raw_lzma_uses_the_end_marker_option() {
    let data = sample(1000);
    let encode = |end_marker| {
        let lzma = LzmaOptions::default().with_end_marker(end_marker);
        let lzma2 = Lzma2Options::default().with_lzma_options(lzma.clone());
        let xz = XzOptions::default().with_lzma2_options(lzma2.clone());
        [
            run!(RawEncoder::new(lzma.clone()), &data),
            run!(AloneEncoder::new(lzma), &data),
            run!(Lzma2Encoder::new(lzma2), &data),
            run!(Encoder::new(xz), &data),
        ]
    };
    let [raw, others @ ..] = encode(EndMarkerMode::Disabled);
    let [raw_with_marker, others_with_marker @ ..] = encode(EndMarkerMode::Enabled);
    assert!(raw != raw_with_marker);
    assert!(others == others_with_marker);
}

#[test]
fn old_sdk_versions_ignore_the_lzma2_block_size() {
    let is_ignored = cfg!(any(feature = "sdk-9-20", feature = "sdk-16-04"));
    let data = sample(10_000);
    let options = Lzma2Options::default();
    let one_block = run!(Lzma2Encoder::new(options.clone()), &data);
    let small_blocks = run!(Lzma2Encoder::new(options.with_block_size(1000)), &data);
    assert_eq!(one_block == small_blocks, is_ignored);
}
