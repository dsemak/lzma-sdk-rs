//! The names and the values of the syntax, for parsing, printing and listing.

use crate::lzma::Algorithm;
use crate::{BranchFilter, Filter, LzmaOptions};

use super::{FilterKind, LastFilter, LzmaFilterOptions, MatchFinder};

/// Largest number of options of a filter.
const MAX_OPTIONS: usize = 9;

/// The values of the options of a filter, in the order of its [`FilterEntry::options`].
pub(super) type Values = [u32; MAX_OPTIONS];

pub(super) enum ValueKind {
    /// A preset, which replaces all values and has none itself.
    Preset,
    /// One of these names. The value is the index.
    Name(&'static [&'static str]),
    Number {
        min: u32,
        max: u32,
        /// Whether the number is a size, which can have a suffix like `MiB`.
        is_size: bool,
    },
}

pub(super) struct OptionEntry {
    pub(super) name: &'static str,
    pub(super) kind: ValueKind,
    /// Whether 0 is left out when the option is printed.
    pub(super) hides_zero: bool,
}

pub(super) struct FilterEntry {
    pub(super) name: &'static str,
    pub(super) kind: FilterKind,
    /// The options of the encoder. The first `decoder_options` of them matter to a decoder.
    pub(super) options: &'static [OptionEntry],
    pub(super) decoder_options: usize,
}

const fn number(name: &'static str, min: u32, max: u32) -> OptionEntry {
    OptionEntry {
        name,
        kind: ValueKind::Number {
            min,
            max,
            is_size: false,
        },
        hides_zero: false,
    }
}

const fn size(name: &'static str, min: u32, max: u32, hides_zero: bool) -> OptionEntry {
    OptionEntry {
        name,
        kind: ValueKind::Number {
            min,
            max,
            is_size: true,
        },
        hides_zero,
    }
}

const fn named(name: &'static str, kind: ValueKind) -> OptionEntry {
    OptionEntry {
        name,
        kind,
        hides_zero: false,
    }
}

/// The largest dictionary of the liblzma encoder, or of the SDK if that is smaller.
const MAX_DICT_SIZE: u32 = if LzmaOptions::MAX_DICT_SIZE < 3 << 29 {
    LzmaOptions::MAX_DICT_SIZE
} else {
    3 << 29
};

const MATCH_FINDERS: [MatchFinder; 5] = [
    MatchFinder::HashChain3,
    MatchFinder::HashChain4,
    MatchFinder::BinaryTree2,
    MatchFinder::BinaryTree3,
    MatchFinder::BinaryTree4,
];

const LZMA_OPTIONS: [OptionEntry; MAX_OPTIONS] = [
    named("preset", ValueKind::Preset),
    size("dict", LzmaOptions::MIN_DICT_SIZE, MAX_DICT_SIZE, false),
    number("lc", 0, 4),
    number("lp", 0, 4),
    number("pb", 0, 4),
    named("mode", ValueKind::Name(&["fast", "normal"])),
    number("nice", 2, 273),
    // In the order of `MATCH_FINDERS`.
    named("mf", ValueKind::Name(&["hc3", "hc4", "bt2", "bt3", "bt4"])),
    number("depth", 0, u32::MAX),
];
const BRANCH_OPTIONS: [OptionEntry; 1] = [size("start", 0, u32::MAX, true)];
const DELTA_OPTIONS: [OptionEntry; 1] = [number("dist", 1, 256)];

const fn branch(name: &'static str, filter: BranchFilter) -> FilterEntry {
    FilterEntry {
        name,
        kind: FilterKind::Branch(filter),
        options: &BRANCH_OPTIONS,
        decoder_options: 1,
    }
}

/// All filters in the order in which they are listed.
static FILTERS: [FilterEntry; 11] = [
    FilterEntry {
        name: "lzma1",
        kind: FilterKind::Lzma1,
        options: &LZMA_OPTIONS,
        decoder_options: 5,
    },
    FilterEntry {
        name: "lzma2",
        kind: FilterKind::Lzma2,
        options: &LZMA_OPTIONS,
        decoder_options: 2,
    },
    branch("x86", BranchFilter::X86),
    branch("arm", BranchFilter::Arm),
    branch("armthumb", BranchFilter::ArmThumb),
    branch("arm64", BranchFilter::Arm64),
    branch("riscv", BranchFilter::RiscV),
    branch("powerpc", BranchFilter::PowerPc),
    branch("ia64", BranchFilter::Ia64),
    branch("sparc", BranchFilter::Sparc),
    FilterEntry {
        name: "delta",
        kind: FilterKind::Delta,
        options: &DELTA_OPTIONS,
        decoder_options: 1,
    },
];

/// Returns the filters that the selected SDK version has.
pub(super) fn supported_filters() -> impl Iterator<Item = &'static FilterEntry> {
    FILTERS.iter().filter(|entry| match entry.kind {
        FilterKind::Branch(filter) => filter.is_supported(),
        _ => true,
    })
}

/// Any part of a chain.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Filter(Filter),
    Last(LastFilter),
}

pub(super) fn lzma_values(options: &LzmaFilterOptions) -> Values {
    [
        0,
        options.dict_size,
        options.lc,
        options.lp,
        options.pb,
        match options.algorithm {
            Algorithm::Fast => 0,
            Algorithm::Normal => 1,
        },
        options.nice_len,
        options.match_finder as u32,
        options.depth,
    ]
}

/// The values of the names must come from [`LZMA_OPTIONS`] or [`lzma_values`].
pub(super) fn lzma_options(values: &Values) -> LzmaFilterOptions {
    let &[_, dict_size, lc, lp, pb, algorithm, nice_len, match_finder, depth] = values;
    LzmaFilterOptions {
        dict_size,
        lc,
        lp,
        pb,
        algorithm: if algorithm == 0 {
            Algorithm::Fast
        } else {
            Algorithm::Normal
        },
        nice_len,
        match_finder: MATCH_FINDERS[match_finder as usize],
        depth,
    }
}
