//! Tests of parsing and printing filter strings, and of the memory estimates of chains.

use crate::lzma::{self, Algorithm, EndMarkerMode};
use crate::testing::alloc::measure_memory;
use crate::testing::filters::supported_filters;
use crate::testing::mixed;
use crate::xz::Check;
use crate::{
    AloneDecoder, BranchFilter, Decoder, DecoderOptions, Encoder, Error, Filter, Lzma2Decoder,
    Lzma2Encoder, LzmaAction, LzmaOptions, LzmaProps, Preset, RawDecoder, RawEncoder, Result,
};

use super::{
    list_filter, list_filters, BlockHeader, Chain, FilterKind, FilterSet, LastFilter,
    LzmaFilterOptions, MatchFinder, ShownOptions, Style,
};

const SHOWN_OPTIONS: [ShownOptions; 3] = [
    ShownOptions::None,
    ShownOptions::Encoder,
    ShownOptions::Decoder,
];

fn parse(input: &str) -> Chain {
    Chain::parse(input, FilterSet::All).unwrap_or_else(|error| panic!("{input}: {error}"))
}

/// Returns the options of a chain with only LZMA2.
fn parse_lzma2(input: &str) -> LzmaFilterOptions {
    let chain =
        Chain::parse(input, FilterSet::Xz).unwrap_or_else(|error| panic!("{input}: {error}"));
    assert!(chain.filters().is_empty(), "{input}");
    match chain.last() {
        LastFilter::Lzma2(options) => *options,
        LastFilter::Lzma1(_) => panic!("{input}"),
    }
}

fn preset(level: u32, is_extreme: bool) -> Preset {
    Preset::new(level).unwrap().with_extreme(is_extreme)
}

fn all_presets() -> impl Iterator<Item = Preset> {
    (0..=Preset::MAX_LEVEL).flat_map(|level| [preset(level, false), preset(level, true)])
}

#[test]
fn presets_have_the_values_of_xz() {
    for (input, expected) in [
        (
            "0",
            "dict=256KiB,lc=3,lp=0,pb=2,mode=fast,nice=128,mf=hc3,depth=4",
        ),
        (
            "-1",
            "dict=1MiB,lc=3,lp=0,pb=2,mode=fast,nice=128,mf=hc4,depth=8",
        ),
        (
            "  3  ",
            "dict=4MiB,lc=3,lp=0,pb=2,mode=fast,nice=273,mf=hc4,depth=48",
        ),
        (
            "6",
            "dict=8MiB,lc=3,lp=0,pb=2,mode=normal,nice=64,mf=bt4,depth=0",
        ),
        (
            "0e",
            "dict=256KiB,lc=3,lp=0,pb=2,mode=normal,nice=273,mf=bt4,depth=512",
        ),
        (
            " -5eee ",
            "dict=8MiB,lc=3,lp=0,pb=2,mode=normal,nice=192,mf=bt4,depth=0",
        ),
        (
            "9e",
            "dict=64MiB,lc=3,lp=0,pb=2,mode=normal,nice=273,mf=bt4,depth=512",
        ),
    ] {
        let chain = Chain::parse(input, FilterSet::Xz).unwrap();
        let style = Style::new(ShownOptions::Encoder);
        assert_eq!(chain.print(style), format!("lzma2:{expected}"), "{input}");
    }
    for preset in all_presets() {
        let flags = if preset.is_extreme() { "e" } else { "" };
        let text = format!("{}{flags}", preset.level());
        assert_eq!(parse(&text), Chain::from(preset));
        assert_eq!(parse(&format!("lzma2:preset={text}")), Chain::from(preset));
    }
}

#[test]
fn filters_can_be_separated_in_several_ways() {
    let expected = Chain::new(
        &[
            BranchFilter::X86.into(),
            Filter::Delta { distance: 4 },
            Filter::Branch {
                filter: BranchFilter::Arm,
                start_offset: 4096,
            },
        ],
        LastFilter::Lzma2(LzmaFilterOptions {
            dict_size: 32 << 20,
            ..LzmaFilterOptions::from_preset(preset(9, true))
        }),
    )
    .unwrap();
    for input in [
        "x86 delta:dist=4 arm:start=4KiB lzma2:preset=9e,dict=32MiB",
        "--x86 --delta=dist=4 --arm=start=4096 --lzma2=preset=9e,dict=32MiB",
        "x86--delta:dist=4--arm=start=4k--lzma2:preset=9e,dict=32M",
        "  x86:   delta=dist=1,dist=4 --arm:,,start=4Ki,  lzma2:,preset=9e,,dict=32MB,  ",
    ] {
        assert_eq!(
            Chain::parse(input, FilterSet::Xz),
            Ok(expected.clone()),
            "{input}"
        );
    }
}

#[test]
fn every_option_is_read() {
    let options = parse_lzma2("lzma2:dict=5000,lc=1,lp=2,pb=0,mode=fast,nice=2,mf=bt3,depth=7");
    let expected = LzmaFilterOptions {
        dict_size: 5000,
        lc: 1,
        lp: 2,
        pb: 0,
        algorithm: Algorithm::Fast,
        nice_len: 2,
        match_finder: MatchFinder::BinaryTree3,
        depth: 7,
    };
    assert_eq!(options, expected);

    // A preset replaces the options before it.
    let options = parse_lzma2("lzma2:dict=5000,preset=2,nice=9");
    let expected = LzmaFilterOptions {
        nice_len: 9,
        ..LzmaFilterOptions::from_preset(preset(2, false))
    };
    assert_eq!(options, expected);
    assert_eq!(
        parse("delta lzma2").filters(),
        [Filter::Delta { distance: 1 }]
    );
}

#[test]
fn sizes_can_have_a_suffix() {
    for (value, expected) in [
        ("4096", 4096),
        ("0004096", 4096),
        ("4k", 4096),
        ("4K", 4096),
        ("5Ki", 5120),
        ("5kB", 5120),
        ("5KiB", 5120),
        ("3m", 3 << 20),
        ("3MiB", 3 << 20),
        ("1g", 1 << 30),
        ("1GiB", 1 << 30),
    ] {
        let options = parse_lzma2(&format!("lzma2:dict={value}"));
        assert_eq!(options.dict_size, expected, "{value}");
    }
    let chain = parse("x86:start=4294967295 lzma2");
    let filter = Filter::Branch {
        filter: BranchFilter::X86,
        start_offset: u32::MAX,
    };
    assert_eq!(chain.filters(), [filter]);
}

#[test]
fn errors_have_the_message_and_position_of_xz() {
    const PRESET: &str = "Unsupported preset";
    const FLAG: &str = "Unsupported flag in the preset";
    const EMPTY: &str = "Empty string is not allowed, try '6' if a default value is needed";
    const MISSING_NAME: &str = "Filter name is missing";
    const FILTER_NAME: &str = "Unknown filter name";
    const PAIRS: &str = "Options must be 'name=value' pairs separated with commas";
    const OPTION_NAME: &str = "Unknown option name";
    const RANGE: &str = "Value out of range";
    const SUFFIX: &str = "Invalid multiplier suffix (KiB, MiB, or GiB)";
    const NO_SUFFIX: &str = "This option does not support any multiplier suffixes";
    const CHAIN: &str = "Invalid filter chain ('lzma2' missing at the end?)";

    for (input, position, message) in [
        ("", 0, EMPTY),
        ("  ", 2, EMPTY),
        ("6 7", 0, PRESET),
        (" -6 x", 2, PRESET),
        ("12", 1, FLAG),
        ("6ex", 2, FLAG),
        ("6\u{e9}", 1, FLAG),
        ("6\0", 1, FLAG),
        ("-", 0, FILTER_NAME),
        ("\0", 0, FILTER_NAME),
        ("\u{416}", 0, FILTER_NAME),
        ("--", 2, MISSING_NAME),
        ("x86 -- lzma2", 6, MISSING_NAME),
        ("x86----lzma2", 5, MISSING_NAME),
        ("lzma2--", 7, MISSING_NAME),
        ("LZMA2", 0, FILTER_NAME),
        ("x86\tlzma2", 0, FILTER_NAME),
        ("\tlzma2", 0, FILTER_NAME),
        ("x86 --lzma3:dict=1", 6, FILTER_NAME),
        (":dict=1", 0, FILTER_NAME),
        (
            "x86 lzma1",
            4,
            "This filter cannot be used in the .xz format",
        ),
        ("lzma2:dict", 6, PAIRS),
        ("lzma2:lc=1,=5", 11, PAIRS),
        ("lzma2:lc=1,dict,lp=1", 11, PAIRS),
        ("lzma2:dic=1", 6, OPTION_NAME),
        ("x86:dist=1 lzma2", 4, OPTION_NAME),
        ("lzma2:dict=", 11, "Option value cannot be empty"),
        ("lzma2:lc=,lp=1", 9, "Option value cannot be empty"),
        ("lzma2:preset=x", 13, PRESET),
        ("lzma2:preset=6x", 14, FLAG),
        ("lzma2:mode=slow", 11, "Invalid option value"),
        ("lzma2:mf=hc", 9, "Invalid option value"),
        (
            "lzma2:lc=-1",
            9,
            "Value is not a non-negative decimal integer",
        ),
        ("lzma2:lc=5", 9, RANGE),
        ("lzma2:nice=1", 11, RANGE),
        ("lzma2:nice=274", 11, RANGE),
        ("lzma2:dict=4095", 11, RANGE),
        ("lzma2:dict=1537MiB", 11, RANGE),
        ("lzma2:dict=4GiB", 11, RANGE),
        // With 32 bits this would be 1 GiB.
        ("lzma2:dict=5GiB", 11, RANGE),
        ("lzma2:depth=4294967296", 12, RANGE),
        ("lzma2:depth=99999999999999999999x", 12, RANGE),
        ("delta:dist=0 lzma2", 11, RANGE),
        ("delta:dist=257 lzma2", 11, RANGE),
        ("lzma2:dict=64T", 13, SUFFIX),
        ("lzma2:dict=64MiBx", 13, SUFFIX),
        ("lzma2:dict=64KIB", 13, SUFFIX),
        ("lzma2:pb=0MiB", 10, NO_SUFFIX),
        ("lzma2:nice=1KiB", 12, NO_SUFFIX),
        ("lzma2:depth=1k", 13, NO_SUFFIX),
        ("delta:dist=1k lzma2", 12, NO_SUFFIX),
        (
            "lzma2:lc=3,lp=2 x",
            15,
            "The sum of lc and lp must not exceed 4",
        ),
        ("x86", 3, CHAIN),
        ("x86 delta  ", 11, CHAIN),
        ("lzma2 x86", 9, CHAIN),
        ("lzma2 lzma2", 11, CHAIN),
        ("x86 x86 x86 x86", 15, CHAIN),
        (
            "x86 x86 x86 x86 lzma2",
            16,
            "The maximum number of filters is four",
        ),
    ] {
        let error = Chain::parse(input, FilterSet::Xz).unwrap_err();
        assert_eq!(
            (error.position(), error.message()),
            (position, message),
            "{input:?}"
        );
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn lzma1_is_only_for_all_filters() {
    let chain = parse("delta lzma1:dict=1MiB");
    assert!(matches!(chain.last(), LastFilter::Lzma1(_)));
    assert_eq!(chain.last().options().dict_size, 1 << 20);
    assert!(matches!(
        chain.to_lzma2_options(),
        Err(Error::InvalidOption { .. })
    ));
    assert!(matches!(
        chain.to_xz_options(),
        Err(Error::InvalidOption { .. })
    ));
}

#[test]
fn damaged_strings_do_not_panic() {
    let valid = "x86:start=16 --delta=dist=4  lzma2:preset=9e,dict=32MiB,mf=bt4,nice=64";
    let mut parsed = 0;
    for index in 0..valid.len() {
        for part in [
            "",
            "-",
            "--",
            " ",
            ",",
            "=",
            ":",
            "9",
            "e",
            "\0",
            "\u{e9}",
            "\u{1f600}",
        ] {
            for skipped in [0, 1] {
                let input = format!("{}{part}{}", &valid[..index], &valid[index + skipped..]);
                for input in [&input[..], &input[..index + part.len()]] {
                    match Chain::parse(input, FilterSet::Xz) {
                        Ok(_) => parsed += 1,
                        Err(error) => {
                            assert!(input.is_char_boundary(error.position()), "{input:?}")
                        }
                    }
                }
            }
        }
    }
    assert!(parsed > 0);
}

#[test]
fn chains_are_printed_like_in_xz() {
    let chain = parse(
        "arm:start=4096 x86 delta:dist=4 \
         lzma1:dict=5000,lc=1,lp=2,pb=0,mode=fast,nice=2,mf=bt3,depth=7",
    );
    let style = |options, is_long, has_spaces| {
        Style::new(options)
            .with_long_options(is_long)
            .with_spaces(has_spaces)
    };
    for (style, expected) in [
        (
            style(ShownOptions::None, false, true),
            "arm x86 delta lzma1",
        ),
        (
            style(ShownOptions::None, false, false),
            "arm--x86--delta--lzma1",
        ),
        (
            style(ShownOptions::None, true, true),
            "--arm --x86 --delta --lzma1",
        ),
        (
            style(ShownOptions::None, true, false),
            "--arm--x86--delta--lzma1",
        ),
        (
            style(ShownOptions::Decoder, false, true),
            "arm:start=4KiB x86 delta:dist=4 lzma1:dict=5000,lc=1,lp=2,pb=0",
        ),
        (
            style(ShownOptions::Decoder, true, false),
            "--arm=start=4KiB--x86--delta=dist=4--lzma1=dict=5000,lc=1,lp=2,pb=0",
        ),
        (
            style(ShownOptions::Encoder, true, true),
            "--arm=start=4KiB --x86 --delta=dist=4 \
             --lzma1=dict=5000,lc=1,lp=2,pb=0,mode=fast,nice=2,mf=bt3,depth=7",
        ),
        (
            style(ShownOptions::Encoder, false, false),
            "arm:start=4KiB--x86--delta:dist=4--\
             lzma1:dict=5000,lc=1,lp=2,pb=0,mode=fast,nice=2,mf=bt3,depth=7",
        ),
    ] {
        assert_eq!(chain.print(style), expected);
    }
}

#[test]
fn printed_chains_can_be_parsed() {
    let mut chains: Vec<_> = all_presets().map(Chain::from).collect();
    for filter in supported_filters() {
        let options = LzmaFilterOptions {
            dict_size: 3 << 20,
            depth: u32::MAX,
            ..LzmaFilterOptions::from_preset(preset(0, false))
        };
        let filters = [filter, Filter::Delta { distance: 256 }, filter];
        chains.push(Chain::new(&filters, LastFilter::Lzma2(options)).unwrap());
        chains.push(Chain::new(&filters[..1], LastFilter::Lzma1(options)).unwrap());
    }
    for chain in chains {
        for is_long in [false, true] {
            for has_spaces in [false, true] {
                let style = Style::new(ShownOptions::Encoder)
                    .with_long_options(is_long)
                    .with_spaces(has_spaces);
                assert_eq!(parse(&chain.print(style)), chain);
            }
        }
    }
}

#[test]
fn filters_are_listed_like_in_xz() {
    // The newest filters are not in every version.
    let names: Vec<_> = "lzma2 x86 arm armthumb arm64 riscv powerpc ia64 sparc delta"
        .split(' ')
        .filter(|name| match *name {
            "arm64" => BranchFilter::Arm64.is_supported(),
            "riscv" => BranchFilter::RiscV.is_supported(),
            _ => true,
        })
        .collect();
    let max_dict = if cfg!(feature = "sdk-9-20") {
        "1GiB"
    } else {
        "1536MiB"
    };
    let lzma_decoder = format!("preset=<0-9[e]>,dict=<4KiB-{max_dict}>");
    let lzma_encoder = format!(
        "{lzma_decoder},lc=<0-4>,lp=<0-4>,pb=<0-4>,mode=<fast|normal>,nice=<2-273>,\
         mf=<hc3|hc4|bt2|bt3|bt4>,depth=<0-4294967295>"
    );
    let with_options = |lzma: &str, dashes: &str, separator: &str| {
        let lines: Vec<_> = names
            .iter()
            .map(|name| {
                let options = match *name {
                    "lzma2" => lzma,
                    "delta" => "dist=<1-256>",
                    _ => "start=<0-4294967295>",
                };
                format!("{dashes}{name}{separator}{options}")
            })
            .collect();
        lines.join("\n")
    };

    let list = |options, is_long| {
        list_filters(
            FilterSet::Xz,
            Style::new(options).with_long_options(is_long),
        )
    };
    assert_eq!(list(ShownOptions::None, false), names.join(" "));
    assert_eq!(
        list(ShownOptions::None, true),
        format!("--{}", names.join(" --"))
    );
    assert_eq!(
        list(ShownOptions::Encoder, false),
        with_options(&lzma_encoder, "", ":")
    );
    assert_eq!(
        list(ShownOptions::Decoder, true),
        with_options(&lzma_decoder, "--", "=")
    );

    for options in SHOWN_OPTIONS {
        let style = Style::new(options);
        let separator = if options == ShownOptions::None {
            " "
        } else {
            "\n"
        };
        let lzma1 = list_filter(FilterKind::Lzma1, style).unwrap();
        assert_eq!(
            list_filters(FilterSet::All, style),
            [lzma1, list_filters(FilterSet::Xz, style)].join(separator)
        );
    }
    assert_eq!(
        list_filter(FilterKind::Lzma1, Style::new(ShownOptions::Decoder)),
        Some(format!("lzma1:{lzma_decoder},lc=<0-4>,lp=<0-4>,pb=<0-4>"))
    );
    assert_eq!(
        list_filter(FilterKind::Delta, Style::new(ShownOptions::Encoder)).as_deref(),
        Some("delta:dist=<1-256>")
    );
}

#[test]
fn filters_that_the_sdk_does_not_have_are_unknown() {
    let last = *Chain::from(Preset::DEFAULT).last();
    for (filter, name) in [
        (BranchFilter::Arm64, "arm64"),
        (BranchFilter::RiscV, "riscv"),
    ] {
        let input = format!("{name} lzma2");
        let parsed = Chain::parse(&input, FilterSet::All);
        let listed = list_filter(FilterKind::Branch(filter), Style::new(ShownOptions::None));
        let chain = Chain::new(&[filter.into()], last);
        if filter.is_supported() {
            assert_eq!(parsed, Ok(chain.unwrap()));
            assert_eq!(listed.as_deref(), Some(name));
        } else {
            assert_eq!(parsed.unwrap_err().message(), "Unknown filter name");
            assert_eq!(listed, None);
            assert!(matches!(chain, Err(Error::UnsupportedFeature(_))));
        }
    }
}

#[cfg(feature = "sdk-9-20")]
#[test]
fn the_dictionary_is_limited_by_the_sdk() {
    assert_eq!(parse_lzma2("lzma2:dict=1GiB").dict_size, 1 << 30);
    let error = Chain::parse("lzma2:dict=1025MiB", FilterSet::Xz).unwrap_err();
    assert_eq!(
        (error.position(), error.message()),
        (11, "Value out of range")
    );
}

#[test]
fn wrong_chains_are_refused() {
    let last = *Chain::from(Preset::DEFAULT).last();
    let delta = |distance| Filter::Delta { distance };
    assert!(Chain::new(&[delta(1); 3], last).is_ok());
    assert!(matches!(
        Chain::new(&[delta(1); 4], last),
        Err(Error::InvalidOption { .. })
    ));
    for distance in [0, 257] {
        let result = Chain::new(&[delta(distance)], last);
        assert!(
            matches!(result, Err(Error::InvalidOption { .. })),
            "{distance}"
        );
    }

    // Only the encoder checks the alignment.
    let chain = parse("arm:start=3 lzma2:preset=0");
    assert_eq!(
        Chain::new(chain.filters(), *chain.last()),
        Ok(chain.clone())
    );
    let result = Encoder::new(chain.to_xz_options().unwrap());
    assert!(matches!(result.err(), Some(Error::InvalidOption { .. })));
}

#[test]
fn options_are_converted_for_the_sdk() {
    for preset in all_presets() {
        let options = LzmaFilterOptions::from_preset(preset);
        assert_eq!(
            options.to_lzma_options(),
            Ok(LzmaOptions::from_preset(preset))
        );
    }

    let options = parse_lzma2("lzma2:mf=hc3,nice=2,depth=0,mode=fast,lc=0,lp=1,pb=3,dict=5000");
    let converted = options.to_lzma_options().unwrap();
    assert_eq!(converted.match_finder(), lzma::MatchFinder::HashChain4);
    assert_eq!(converted.fast_bytes().get(), 5);
    assert_eq!(converted.match_cycles(), None);
    assert_eq!(converted.algorithm(), Algorithm::Fast);
    let bits = [
        converted.lc().get(),
        converted.lp().get(),
        converted.pb().get(),
    ];
    assert_eq!((bits, converted.dict_size()), ([0, 1, 3], 5000));
    let expected = LzmaFilterOptions {
        match_finder: MatchFinder::HashChain4,
        nice_len: 5,
        ..options
    };
    assert_eq!(LzmaFilterOptions::from(&converted), expected);

    for wrong in [
        LzmaFilterOptions {
            dict_size: 4095,
            ..options
        },
        LzmaFilterOptions {
            dict_size: u32::MAX,
            ..options
        },
        LzmaFilterOptions { lc: 9, ..options },
        LzmaFilterOptions { lp: 5, ..options },
        LzmaFilterOptions { pb: 5, ..options },
        LzmaFilterOptions {
            nice_len: 274,
            ..options
        },
    ] {
        let result = wrong.to_lzma_options();
        assert!(
            matches!(result, Err(Error::InvalidOption { .. })),
            "{wrong:?}"
        );
    }
}

/// Returns a block header with a branch filter and this LZMA2 property.
fn block_header(property: u8) -> BlockHeader {
    let mut header = vec![3, 1, 4, 4, 0, 0, 1, 0, 0x21, 1, property, 0];
    header.extend_from_slice(&crate::crc32(&header).to_le_bytes());
    BlockHeader::parse(&header, Check::Crc32.id()).unwrap()
}

#[test]
fn the_chain_of_a_block_header_can_be_printed() {
    for (property, dict) in [
        (0, "4KiB"),
        (22, "8MiB"),
        (37, "1536MiB"),
        (39, "3GiB"),
        (40, "4294967295"),
    ] {
        let header = block_header(property);
        let chain = Chain::from(&header);
        let style = Style::new(ShownOptions::Decoder).with_long_options(true);
        assert_eq!(
            chain.print(style),
            format!("--x86=start=64KiB --lzma2=dict={dict}")
        );
        assert_eq!(chain.decoder_memory_usage(), Ok(header.memory_usage()));
    }
}

/// Returns chains with 0 to 3 filters before `last`. The branch filters need the most memory for
/// unaligned data.
fn chains_with_filters(last: LastFilter) -> [Chain; 4] {
    let filters = [
        Filter::Delta { distance: 4 },
        BranchFilter::Ia64.into(),
        BranchFilter::X86.into(),
    ];
    [0, 1, 2, 3].map(|count| Chain::new(&filters[..count], last).unwrap())
}

/// Runs an encoder or a decoder to its end.
fn run(
    mut input: &[u8],
    output: &mut Vec<u8>,
    mut process: impl FnMut(&[u8], &mut [u8]) -> Result<(usize, usize, bool)>,
) {
    let mut buffer = [0; 5000];
    loop {
        let (consumed, written, is_finished) = process(input, &mut buffer).unwrap();
        input = &input[consumed..];
        output.extend_from_slice(&buffer[..written]);
        if is_finished {
            return;
        }
        assert!(consumed != 0 || written != 0, "no progress");
    }
}

/// Calls `process` of a coder like [`run`] needs it.
macro_rules! run {
    ($coder:expr, $input:expr, $output:expr) => {{
        let mut coder = $coder;
        run($input, $output, |input, output| {
            let (consumed, written) = coder.process(input, output, LzmaAction::Finish)?;
            Ok((consumed, written, coder.is_finished()))
        });
    }};
}

/// Checks that `used` is not over the estimate, but not much less either.
fn assert_estimate(used: u64, estimate: u64, spare: u64, context: &str) {
    assert!(
        used <= estimate,
        "{context}: {used} is more than {estimate}"
    );
    assert!(estimate <= used + spare, "{context}: {used} of {estimate}");
}

#[test]
fn the_memory_estimates_cover_raw_streams() {
    let data = mixed(60_000);
    for preset in all_presets() {
        let options = LzmaFilterOptions::from_preset(preset);
        for last in [LastFilter::Lzma1(options), LastFilter::Lzma2(options)] {
            for chain in chains_with_filters(last) {
                let context = format!("{preset:?}, {chain:?}");
                // Nothing in the test itself allocates while the memory is measured.
                let mut encoded = Vec::with_capacity(1 << 17);
                let mut decoded = Vec::with_capacity(1 << 17);
                let (encoder_used, decoder_used) = match last {
                    LastFilter::Lzma1(options) => {
                        let options = options.to_lzma_options().unwrap();
                        let options = options.with_end_marker(EndMarkerMode::Enabled);
                        let (props, encoder_used) = measure_memory(|| {
                            let encoder = RawEncoder::with_filters(options, chain.filters());
                            let encoder = encoder.unwrap();
                            let props = LzmaProps::decode(&encoder.properties()).unwrap();
                            run!(encoder, &data, &mut encoded);
                            props
                        });
                        let ((), decoder_used) = measure_memory(|| {
                            let decoder = RawDecoder::with_filters(&props, chain.filters(), None);
                            run!(decoder.unwrap(), &encoded, &mut decoded);
                        });
                        (encoder_used, decoder_used)
                    }
                    LastFilter::Lzma2(_) => {
                        let options = chain.to_lzma2_options().unwrap();
                        let (property, encoder_used) = measure_memory(|| {
                            let encoder = Lzma2Encoder::with_filters(options, chain.filters());
                            let encoder = encoder.unwrap();
                            let property = encoder.property();
                            run!(encoder, &data, &mut encoded);
                            property
                        });
                        let ((), decoder_used) = measure_memory(|| {
                            let decoder = Lzma2Decoder::with_filters(property, chain.filters());
                            run!(decoder.unwrap(), &encoded, &mut decoded);
                        });
                        (encoder_used, decoder_used)
                    }
                };
                assert!(decoded == data, "{context}");
                let estimate = chain.encoder_memory_usage().unwrap();
                // Small input does not fill the queues.
                let spare = encoder_used / 4 + (4 << 20);
                assert_estimate(encoder_used, estimate, spare, &context);
                let estimate = chain.decoder_memory_usage().unwrap();
                assert_estimate(decoder_used, estimate, 3 << 16, &context);
            }
        }
    }
}

#[test]
fn the_encoder_estimate_is_close_for_each_match_finder() {
    for match_finder in [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ] {
        let options = LzmaFilterOptions {
            // The SDK limits the hash table of `bt3` for dictionaries of more than 32 MiB.
            dict_size: (1 << 26) + 1,
            match_finder,
            ..LzmaFilterOptions::from_preset(Preset::DEFAULT)
        };
        let chain = Chain::new(&[], LastFilter::Lzma2(options)).unwrap();
        let options = chain.to_lzma2_options().unwrap();
        let mut encoded = Vec::with_capacity(100);
        let ((), used) = measure_memory(|| {
            run!(Lzma2Encoder::new(options).unwrap(), b"abc", &mut encoded);
        });
        let estimate = chain.encoder_memory_usage().unwrap();
        assert_estimate(used, estimate, 8 << 20, &format!("{match_finder:?}"));
    }
}

#[test]
fn a_decoder_with_the_estimated_limit_reads_the_file() {
    let data = mixed(60_000);
    let mut cases = vec![
        (1 << 12, 3, 0),
        (5000, 3, 0),
        (5 << 20, 3, 0),
        ((1 << 23) + 1, 3, 0),
        (1 << 16, 0, 4),
        (1 << 16, 1, 2),
    ];
    cases.extend(all_presets().map(|preset| (LzmaOptions::from_preset(preset).dict_size(), 3, 0)));
    for (dict_size, lc, lp) in cases {
        let options = LzmaFilterOptions {
            dict_size,
            lc,
            lp,
            ..LzmaFilterOptions::from_preset(preset(0, false))
        };
        for chain in chains_with_filters(LastFilter::Lzma2(options)) {
            let mut encoded = Vec::new();
            let xz = chain.to_xz_options().unwrap();
            run!(Encoder::new(xz.clone()).unwrap(), &data, &mut encoded);
            let limit = chain.decoder_memory_usage().unwrap();
            assert_eq!(xz.decoder_memory_usage(), Ok(limit));
            let header = BlockHeader::parse(&encoded[12..], Check::Crc32.id()).unwrap();
            assert_eq!(header.memory_usage(), limit);

            let mut decoded = Vec::new();
            let options = DecoderOptions::new().with_memory_limit(limit);
            run!(
                Decoder::with_options(options).unwrap(),
                &encoded,
                &mut decoded
            );
            assert!(decoded == data, "{chain:?}");
        }

        let lzma = options.to_lzma_options().unwrap();
        let limit = lzma.decoder_memory_usage().unwrap();
        let chain = Chain::new(&[], LastFilter::Lzma1(options)).unwrap();
        assert_eq!(chain.decoder_memory_usage(), Ok(limit));
        let mut encoded = Vec::new();
        run!(crate::AloneEncoder::new(lzma).unwrap(), &data, &mut encoded);
        let mut decoded = Vec::new();
        run!(
            AloneDecoder::with_memory_limit(limit).unwrap(),
            &encoded,
            &mut decoded
        );
        assert!(decoded == data, "{options:?}");
        let mut decoder = AloneDecoder::with_memory_limit(limit - 1).unwrap();
        let mut result = Ok((0, 0));
        // The first call can stop after the header.
        for _ in 0..2 {
            let consumed = result.unwrap().0;
            result = decoder.process(&encoded[consumed..], &mut [0; 9], LzmaAction::Run);
            if result.is_err() {
                break;
            }
        }
        let error = Error::MemoryLimit {
            required: limit,
            limit: limit - 1,
        };
        assert_eq!(result, Err(error), "{options:?}");
    }
}

#[test]
fn estimates_of_the_largest_options_do_not_overflow() {
    let options = LzmaFilterOptions {
        dict_size: u32::MAX,
        lc: 8,
        lp: 4,
        ..LzmaFilterOptions::from_preset(Preset::DEFAULT)
    };
    let largest = LzmaFilterOptions {
        dict_size: LzmaOptions::MAX_DICT_SIZE,
        ..options
    };
    for last in [LastFilter::Lzma1, LastFilter::Lzma2] {
        for chain in chains_with_filters(last(options)) {
            let memory = chain.decoder_memory_usage().unwrap();
            assert!(
                (1 << 32..(1 << 32) + (1 << 24)).contains(&memory),
                "{memory}"
            );
        }
        for chain in chains_with_filters(last(largest)) {
            let memory = chain.encoder_memory_usage().unwrap();
            assert!(memory > 9 * u64::from(largest.dict_size), "{memory}");
        }
    }

    let wrong = LzmaFilterOptions {
        lc: u32::MAX,
        ..options
    };
    let chain = Chain::new(&[], LastFilter::Lzma1(wrong)).unwrap();
    assert!(matches!(
        chain.decoder_memory_usage(),
        Err(Error::InvalidOption { .. })
    ));
}
