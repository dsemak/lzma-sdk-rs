//! Tests of the defaults and of the props for `Xz_Encode`.

#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
use std::num::NonZeroU32;

use super::{Check, Options};
use crate::{BranchFilter, Error, Filter};

#[test]
fn default_options_match_documented_defaults() {
    let options = Options::default();

    assert_eq!(options.lzma2, crate::Lzma2Options::default());
    assert_eq!(options.check, Check::Crc32);
    assert!(options.filters.is_empty());
    assert_eq!(options.block_size, None);
    assert_eq!(options.num_thread_groups, None);
    assert_eq!(options.num_total_threads, None);
    assert_eq!(options.num_block_threads_reduced, None);
    assert_eq!(options.num_block_threads_max, None);
    assert!(!options.force_write_sizes_in_header);
    assert_eq!(options.reduce_size, None);
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn raw_props_hold_one_valid_filter() {
    let delta = Filter::Delta { distance: 1 };
    let result = Options::default().with_filters(&[delta; 2]).to_raw_props();
    assert!(matches!(result.err(), Some(Error::UnsupportedFeature(_))));

    let filter = Filter::Branch {
        filter: BranchFilter::Arm,
        start_offset: 2,
    };
    let result = Options::default().with_filter(filter).to_raw_props();
    assert!(matches!(result.err(), Some(Error::InvalidOption { .. })));
}

#[test]
fn a_single_filter_replaces_the_chain() {
    let delta = Filter::Delta { distance: 2 };
    let options = Options::builder()
        .filters(&[delta; 3])
        .filter(BranchFilter::X86)
        .build();
    assert_eq!(options.filters, [BranchFilter::X86.into()]);
}

#[cfg(feature = "sdk-9-20")]
#[test]
fn sdk_9_20_rejects_newer_xz_features() {
    let unsupported_check = Options::default().with_check(Check::Sha256).to_raw_props();
    assert_eq!(
        unsupported_check.unwrap_err(),
        Error::UnsupportedFeature("custom XZ checks require sdk-16-04 or newer".into())
    );

    let unsupported_filter = Options::default()
        .with_filter(Filter::Delta { distance: 4 })
        .to_raw_props();
    assert_eq!(
        unsupported_filter.unwrap_err(),
        Error::UnsupportedFeature("custom XZ filters require sdk-16-04 or newer".into())
    );

    let unsupported_advanced = Options::default().with_block_size(1 << 20).to_raw_props();
    assert_eq!(
        unsupported_advanced.unwrap_err(),
        Error::UnsupportedFeature("advanced XZ props require sdk-19-00 or newer".into())
    );
}

#[cfg(feature = "sdk-16-04")]
#[test]
fn sdk_16_04_rejects_newer_xz_features() {
    let unsupported_advanced = Options::default().with_block_size(1 << 20).to_raw_props();
    assert_eq!(
        unsupported_advanced.unwrap_err(),
        Error::UnsupportedFeature("advanced XZ props require sdk-19-00 or newer".into())
    );

    let unsupported_arm64 = Options::default()
        .with_filter(BranchFilter::Arm64)
        .to_raw_props();
    assert_eq!(
        unsupported_arm64.unwrap_err(),
        Error::UnsupportedFeature("ARM64 branch filters require sdk-23-01 or newer".into())
    );

    let unsupported_riscv = Options::default()
        .with_filter(BranchFilter::RiscV)
        .to_raw_props();
    assert_eq!(
        unsupported_riscv.unwrap_err(),
        Error::UnsupportedFeature("RISC-V branch filters require sdk-26-00 or newer".into())
    );
}

#[cfg(feature = "sdk-19-00")]
#[test]
fn sdk_19_00_rejects_newer_xz_features() {
    let unsupported_arm64 = Options::default()
        .with_filter(BranchFilter::Arm64)
        .to_raw_props();
    assert_eq!(
        unsupported_arm64.unwrap_err(),
        Error::UnsupportedFeature("ARM64 branch filters require sdk-23-01 or newer".into())
    );

    let unsupported_riscv = Options::default()
        .with_filter(BranchFilter::RiscV)
        .to_raw_props();
    assert_eq!(
        unsupported_riscv.unwrap_err(),
        Error::UnsupportedFeature("RISC-V branch filters require sdk-26-00 or newer".into())
    );

    let unsupported_thread_groups = Options::default().with_num_thread_groups(2).to_raw_props();
    assert_eq!(
        unsupported_thread_groups.unwrap_err(),
        Error::UnsupportedFeature("XZ thread groups require sdk-26-00 or newer".into())
    );
}

#[cfg(feature = "sdk-23-01")]
#[test]
fn sdk_23_01_maps_xz_properties_without_thread_groups() {
    let options = Options::builder()
        .check(Check::Sha256)
        .filter(Filter::Delta { distance: 8 })
        .block_size(1 << 20)
        .num_total_threads(NonZeroU32::new(3).unwrap())
        .num_block_threads_reduced(4)
        .num_block_threads_max(5)
        .force_write_sizes_in_header(true)
        .reduce_size(1234)
        .build();

    let props = options.to_raw_props().unwrap();

    assert_eq!(props.checkId, lzma_sdk_c_sys::XZ_CHECK_SHA256);
    assert_eq!(props.blockSize, 1 << 20);
    assert_eq!(props.numTotalThreads, 3);
    assert_eq!(props.numBlockThreads_Reduced, 4);
    assert_eq!(props.numBlockThreads_Max, 5);
    assert_eq!(props.forceWriteSizesInHeader, 1);
    assert_eq!(props.reduceSize, 1234);
    assert_eq!(props.filterProps.id, lzma_sdk_c_sys::XZ_ID_Delta);
    assert_eq!(props.filterProps.delta, 8);

    let unsupported_thread_groups = Options::default().with_num_thread_groups(2).to_raw_props();
    assert_eq!(
        unsupported_thread_groups.unwrap_err(),
        Error::UnsupportedFeature("XZ thread groups require sdk-26-00 or newer".into())
    );
}

#[cfg(feature = "sdk-26-00")]
#[test]
fn sdk_26_00_maps_xz_properties() {
    let options = Options::builder()
        .check(Check::Sha256)
        .filter(Filter::Delta { distance: 8 })
        .block_size(1 << 20)
        .num_thread_groups(2)
        .num_total_threads(NonZeroU32::new(3).unwrap())
        .num_block_threads_reduced(4)
        .num_block_threads_max(5)
        .force_write_sizes_in_header(true)
        .reduce_size(1234)
        .build();

    let props = options.to_raw_props().unwrap();

    assert_eq!(props.checkId, lzma_sdk_c_sys::XZ_CHECK_SHA256);
    assert_eq!(props.blockSize, 1 << 20);
    assert_eq!(props.numThreadGroups, 2);
    assert_eq!(props.numTotalThreads, 3);
    assert_eq!(props.numBlockThreads_Reduced, 4);
    assert_eq!(props.numBlockThreads_Max, 5);
    assert_eq!(props.forceWriteSizesInHeader, 1);
    assert_eq!(props.reduceSize, 1234);
    assert_eq!(props.filterProps.id, lzma_sdk_c_sys::XZ_ID_Delta);
    assert_eq!(props.filterProps.delta, 8);
}
