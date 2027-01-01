//! Tests of the values of the `LZMA` options and of what the SDK gets from them.

use std::num::NonZeroU32;

use super::{
    Algorithm, EndMarkerMode, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder, Options,
    PosBits, Preset,
};
use crate::Error;

fn preset(level: u32, is_extreme: bool) -> Preset {
    Preset::new(level).unwrap().with_extreme(is_extreme)
}

#[test]
fn presets_have_the_values_of_xz() {
    use Algorithm::{Fast, Normal};
    use MatchFinder::{BinaryTree4, HashChain4};

    const KIB: u32 = 1 << 10;
    const MIB: u32 = 1 << 20;
    // The last value is the match-cycle limit that the SDK gets, 0 in the column before it means
    // automatic.
    let table = [
        (0, false, 256 * KIB, Fast, HashChain4, 128, 4, 4),
        (1, false, MIB, Fast, HashChain4, 128, 8, 8),
        (2, false, 2 * MIB, Fast, HashChain4, 273, 24, 24),
        (3, false, 4 * MIB, Fast, HashChain4, 273, 48, 48),
        (4, false, 4 * MIB, Normal, BinaryTree4, 16, 0, 24),
        (5, false, 8 * MIB, Normal, BinaryTree4, 32, 0, 32),
        (6, false, 8 * MIB, Normal, BinaryTree4, 64, 0, 48),
        (7, false, 16 * MIB, Normal, BinaryTree4, 64, 0, 48),
        (8, false, 32 * MIB, Normal, BinaryTree4, 64, 0, 48),
        (9, false, 64 * MIB, Normal, BinaryTree4, 64, 0, 48),
        (0, true, 256 * KIB, Normal, BinaryTree4, 273, 512, 512),
        (1, true, MIB, Normal, BinaryTree4, 273, 512, 512),
        (2, true, 2 * MIB, Normal, BinaryTree4, 273, 512, 512),
        (3, true, 4 * MIB, Normal, BinaryTree4, 192, 0, 112),
        (4, true, 4 * MIB, Normal, BinaryTree4, 273, 512, 512),
        (5, true, 8 * MIB, Normal, BinaryTree4, 192, 0, 112),
        (6, true, 8 * MIB, Normal, BinaryTree4, 273, 512, 512),
        (7, true, 16 * MIB, Normal, BinaryTree4, 273, 512, 512),
        (8, true, 32 * MIB, Normal, BinaryTree4, 273, 512, 512),
        (9, true, 64 * MIB, Normal, BinaryTree4, 273, 512, 512),
    ];
    for (level, is_extreme, dict_size, algorithm, finder, fast_bytes, cycles, raw_cycles) in table {
        let options = Options::from_preset(preset(level, is_extreme));
        let context = format!("level {level}, extreme {is_extreme}");
        assert_eq!(options.dict_size(), dict_size, "{context}");
        assert_eq!(options.algorithm(), algorithm, "{context}");
        assert_eq!(options.match_finder(), finder, "{context}");
        assert_eq!(options.fast_bytes().get(), fast_bytes, "{context}");
        assert_eq!(options.match_cycles().unwrap_or(0), cycles, "{context}");
        assert_eq!(options.lc().get(), 3, "{context}");
        assert_eq!(options.lp().get(), 0, "{context}");
        assert_eq!(options.pb().get(), 2, "{context}");

        let props = options.to_raw_encoder_props().unwrap();
        assert_eq!(props.dictSize, dict_size, "{context}");
        assert_eq!(props.algo, algorithm as i32, "{context}");
        assert_eq!(props.btMode, i32::from(finder == BinaryTree4), "{context}");
        assert_eq!(props.numHashBytes, 4, "{context}");
        assert_eq!(props.fb, fast_bytes as i32, "{context}");
        assert_eq!(props.mc, raw_cycles, "{context}");
        assert_eq!((props.lc, props.lp, props.pb), (3, 0, 2), "{context}");
    }
}

#[test]
fn the_default_is_preset_6() {
    let options = Options::default();
    assert_eq!(options, Options::from_preset(preset(6, false)));
    assert_eq!(options, Options::builder().build());
    assert_eq!(options.fast_bytes(), FastBytes::DEFAULT);
    assert_eq!(options.lc(), LiteralContextBits::DEFAULT);
    assert_eq!(options.lp(), LiteralPosBits::DEFAULT);
    assert_eq!(options.pb(), PosBits::DEFAULT);
    assert_eq!(options.end_marker(), EndMarkerMode::Disabled);
    assert_eq!(options.num_threads(), Options::DEFAULT_NUM_THREADS);
}

#[test]
fn setters_after_a_preset_replace_single_values() {
    let options = Options::builder()
        .end_marker(EndMarkerMode::Enabled)
        .reduce_size(5000)
        .fast_bytes(FastBytes::MIN)
        .preset(preset(1, false))
        .match_cycles(None)
        .literal_context_bits(LiteralContextBits::MIN)
        .build();
    let expected = Options {
        end_marker: EndMarkerMode::Enabled,
        reduce_size: Some(5000),
        match_cycles: None,
        lc: LiteralContextBits::MIN,
        ..Options::from_preset(preset(1, false))
    };
    assert_eq!(options, expected);
}

#[test]
fn single_options_reach_the_sdk() {
    let options = Options::builder()
        .dict_size(123_456)
        .unwrap()
        .literal_context_bits(LiteralContextBits::new(1).unwrap())
        .literal_pos_bits(LiteralPosBits::new(4).unwrap())
        .pos_bits(PosBits::new(3).unwrap())
        .algorithm(Algorithm::Fast)
        .fast_bytes(FastBytes::new(77).unwrap())
        .match_cycles(NonZeroU32::new(u32::MAX))
        .end_marker(EndMarkerMode::Enabled)
        .num_threads(2)
        .unwrap()
        .build();
    let props = options.to_raw_encoder_props().unwrap();
    assert_eq!(props.dictSize, 123_456);
    assert_eq!((props.lc, props.lp, props.pb), (1, 4, 3));
    assert_eq!((props.algo, props.fb, props.mc), (0, 77, u32::MAX));
    assert_eq!((props.writeEndMark, props.numThreads), (1, 2));

    for (finder, bt_mode, hash_bytes, match_cycles) in [
        (MatchFinder::HashChain4, 0, 4, 4 + 77 / 4),
        (MatchFinder::BinaryTree2, 1, 2, 16 + 77 / 2),
        (MatchFinder::BinaryTree3, 1, 3, 16 + 77 / 2),
        (MatchFinder::BinaryTree4, 1, 4, 16 + 77 / 2),
    ] {
        let options = Options::builder()
            .match_finder(finder)
            .fast_bytes(FastBytes::new(77).unwrap())
            .build();
        let props = options.to_raw_encoder_props().unwrap();
        assert_eq!(props.btMode, bt_mode, "{finder:?}");
        assert_eq!(props.numHashBytes, hash_bytes, "{finder:?}");
        assert_eq!(props.mc, match_cycles, "{finder:?}");
    }
}

#[test]
fn the_dictionary_size_has_limits() {
    for size in [Options::MIN_DICT_SIZE, Options::MAX_DICT_SIZE] {
        let options = Options::default().with_dict_size(size).unwrap();
        assert_eq!(options.dict_size(), size);
    }
    for size in [0, 4095, Options::MAX_DICT_SIZE + 1, u32::MAX] {
        let result = Options::default().with_dict_size(size);
        assert!(matches!(result, Err(Error::InvalidOption { .. })), "{size}");
        assert!(Options::builder().dict_size(size).is_err(), "{size}");
    }
}

#[test]
fn hash_bits_that_the_sdk_would_replace_are_refused() {
    for bits in [0, 15, 33, 256] {
        assert!(Options::default().with_hash_out_bits(bits).is_err());
        assert!(Options::builder().hash_out_bits(bits).is_err());
    }
}

/// Checks that `options` works exactly if `is_supported` is true.
fn assert_supported(options: Options, is_supported: bool) {
    let error = options.to_raw_encoder_props().err();
    if is_supported {
        assert_eq!(error, None, "{options:?}");
    } else {
        assert!(
            matches!(error, Some(Error::UnsupportedFeature(_))),
            "{options:?}"
        );
    }
}

#[test]
fn options_that_the_sdk_does_not_have_are_refused() {
    let is_since_23 = cfg!(any(feature = "sdk-23-01", feature = "sdk-26-00"));
    let is_26 = cfg!(feature = "sdk-26-00");
    let options = Options::default;
    assert_supported(options().with_reduce_size(1), !cfg!(feature = "sdk-9-20"));
    assert_supported(options().with_hash_out_bits(16).unwrap(), is_since_23);
    assert_supported(options().with_affinity(1), is_since_23);
    assert_supported(options().with_affinity_group(1), is_26);
    assert_supported(options().with_affinity_in_group(1), is_26);
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn the_size_hint_reaches_the_sdk() {
    let props = Options::default()
        .with_reduce_size(5000)
        .to_raw_encoder_props()
        .unwrap();
    assert_eq!(props.reduceSize, 5000);
}

#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
#[test]
fn newer_options_reach_the_sdk() {
    let options = Options::default()
        .with_hash_out_bits(20)
        .unwrap()
        .with_affinity(5);
    let props = options.to_raw_encoder_props().unwrap();
    assert_eq!((props.numHashOutBits, props.affinity), (20, 5));

    #[cfg(feature = "sdk-26-00")]
    {
        let options = options.with_affinity_group(6).with_affinity_in_group(7);
        let props = options.to_raw_encoder_props().unwrap();
        assert_eq!((props.affinityGroup, props.affinityInGroup), (6, 7));
    }
}
