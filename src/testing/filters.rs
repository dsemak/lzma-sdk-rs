//! Filter chains, and raw streams that are made with them.
//!
//! The tests in `tests/` include this file too, so the types come from the parent module.

use super::stream::run_stream;
use super::{
    BranchConverter, BranchFilter, BranchMode, DeltaFilter, EndMarkerMode, Filter, Lzma2Options,
    LzmaOptions, LzmaProps, RawEncoder,
};

pub(crate) const ALL_BRANCH_FILTERS: [BranchFilter; 8] = [
    BranchFilter::X86,
    BranchFilter::Arm,
    BranchFilter::ArmThumb,
    BranchFilter::Arm64,
    BranchFilter::PowerPc,
    BranchFilter::Sparc,
    BranchFilter::Ia64,
    BranchFilter::RiscV,
];

/// Returns all filters that this SDK version has.
pub(crate) fn supported_filters() -> Vec<Filter> {
    let delta = [1, 256].map(|distance| Filter::Delta { distance });
    let branch = ALL_BRANCH_FILTERS
        .into_iter()
        .filter(|filter| filter.is_supported())
        .map(Filter::from);
    delta.into_iter().chain(branch).collect()
}

pub(crate) const X86: Filter = Filter::Branch {
    filter: BranchFilter::X86,
    start_offset: 0,
};

pub(crate) const X86_WITH_OFFSET: Filter = Filter::Branch {
    filter: BranchFilter::X86,
    start_offset: 0x1235,
};

pub(crate) const ARM: Filter = Filter::Branch {
    filter: BranchFilter::Arm,
    start_offset: 0x1000,
};

pub(crate) const IA64: Filter = Filter::Branch {
    filter: BranchFilter::Ia64,
    start_offset: 0xffff_fff0,
};

pub(crate) const DELTA: Filter = Filter::Delta { distance: 4 };

pub(crate) const CHAINS: [&[Filter]; 8] = [
    &[],
    &[X86],
    &[X86, X86],
    &[DELTA, X86],
    &[X86, DELTA],
    &[IA64, ARM, X86],
    &[DELTA, X86_WITH_OFFSET, DELTA],
    &[X86, IA64, IA64],
];

/// Applies one filter after the other to all of the data.
pub(crate) fn filter_one_by_one(data: &[u8], filters: &[Filter]) -> Vec<u8> {
    let mut data = data.to_vec();
    for filter in filters {
        match *filter {
            Filter::Delta { distance } => {
                DeltaFilter::new(distance)
                    .unwrap()
                    .encode_in_place(&mut data);
            }
            Filter::Branch {
                filter,
                start_offset,
            } => {
                BranchConverter::new(filter, BranchMode::Encode, start_offset)
                    .transform_in_place(&mut data);
            }
        }
    }
    data
}

pub(crate) fn lzma_options(end_marker: EndMarkerMode) -> LzmaOptions {
    LzmaOptions::default()
        .with_dict_size(1 << 12)
        .unwrap()
        .with_end_marker(end_marker)
}

pub(crate) fn lzma2_options() -> Lzma2Options {
    Lzma2Options::default().with_lzma_options(lzma_options(EndMarkerMode::Disabled))
}

pub(crate) fn encode_lzma(
    data: &[u8],
    filters: &[Filter],
    end_marker: EndMarkerMode,
    input_len: usize,
) -> (LzmaProps, Vec<u8>) {
    let mut encoder = RawEncoder::with_filters(lzma_options(end_marker), filters).unwrap();
    let encoded = run_stream(data, input_len, 1 << 12, |input, output, action| {
        let result = encoder.process(input, output, action);
        (result, encoder.is_finished())
    });
    (LzmaProps::decode(&encoder.properties()).unwrap(), encoded)
}
