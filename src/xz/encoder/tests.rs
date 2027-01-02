//! Tests of the encoder, which also compare its output with that of the SDK.

use std::cell::Cell;
use std::num::NonZeroU32;
use std::ops::Range;

use super::Encoder;
use crate::coder::ChunkCoder;
use crate::lzma::{Algorithm, LiteralContextBits, LiteralPosBits, MatchFinder};
use crate::lzma2::Lzma2ChunkCoder;
use crate::sdk::{SliceInStream, VecOutStream};
use crate::testing::alloc::{allocated_size, with_allocations, without_memory};
use crate::testing::filters::{supported_filters, ALL_BRANCH_FILTERS};
use crate::testing::{self, branch_heavy_data, mixed, noise, run_stream, text};
use crate::xz::header::{filter_id, filter_properties};
use crate::xz::{compress, Check};
use crate::{
    crc32, crc64, sha256, BranchFilter, Decoder, Error, Filter, Lzma2Options, LzmaAction,
    LzmaOptions, LzmaOptionsBuilder, XzOptions,
};

const CHECKS: [Check; 4] = [Check::None, Check::Crc32, Check::Crc64, Check::Sha256];

/// Encodes `input` from a stream of unknown size with one call of the SDK.
fn encode_with_sdk(input: &[u8], options: &XzOptions) -> Vec<u8> {
    crate::sdk::initialize_xz_crc_tables();
    // A hasher sets up the SHA-256 tables of the SDK.
    sha256(&[]);
    let props = options.to_raw_props().unwrap();
    let mut output = Vec::new();
    let mut in_stream = SliceInStream::new(input);
    let mut out_stream = VecOutStream::new(&mut output);

    #[cfg(feature = "sdk-9-20")]
    // SAFETY: The CRC and SHA-256 tables are set up. The streams and `props` are live during the call.
    let code = unsafe {
        lzma_sdk_c_sys::Xz_Encode(
            out_stream.as_ptr(),
            in_stream.as_ptr(),
            &props,
            0,
            std::ptr::null_mut(),
        )
    };
    #[cfg(feature = "sdk-16-04")]
    // SAFETY: The CRC and SHA-256 tables are set up. The streams and the props are live during the call.
    let code = props.with_raw(|props| unsafe {
        lzma_sdk_c_sys::Xz_Encode(
            out_stream.as_ptr(),
            in_stream.as_ptr(),
            props,
            std::ptr::null_mut(),
        )
    });
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    // SAFETY: The CRC and SHA-256 tables are set up. The streams and `props` are live during the call.
    let code = unsafe {
        lzma_sdk_c_sys::Xz_Encode(
            out_stream.as_ptr(),
            in_stream.as_ptr(),
            &props,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(code, 0);
    output
}

fn encode_in_pieces(
    input: &[u8],
    options: &XzOptions,
    input_len: usize,
    output_len: usize,
) -> Vec<u8> {
    let mut encoder = Encoder::new(options.clone()).unwrap();
    testing::encode_in_pieces(input, input_len, output_len, |input, output, action| {
        let result = encoder.process(input, output, action);
        let totals = (encoder.total_in(), encoder.total_out());
        (result, totals, encoder.is_finished())
    })
}

fn decode(encoded: &[u8]) -> Vec<u8> {
    let mut decoder = Decoder::new().unwrap();
    run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

struct ParsedBlock {
    /// Position in the stream, with the padding and the check.
    range: Range<usize>,
    /// Compressed and uncompressed size from the header.
    header_sizes: Option<(u64, u64)>,
    /// The filters with their properties.
    filters: Vec<(u64, Vec<u8>)>,
    packed: Vec<u8>,
    check: Vec<u8>,
    uncompressed_size: u64,
}

fn read_integer(bytes: &mut &[u8]) -> u64 {
    let mut value = 0;
    for shift in (0..63).step_by(7) {
        let byte = bytes[0];
        *bytes = &bytes[1..];
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            assert!(byte != 0 || shift == 0, "the integer is not minimal");
            return value;
        }
    }
    panic!("the integer is too long");
}

/// Removes a CRC32 of the bytes before it from the end of `bytes`.
fn split_crc(bytes: &[u8]) -> &[u8] {
    let (data, crc) = bytes.split_at(bytes.len() - 4);
    assert_eq!(crc, crc32(data).to_le_bytes());
    data
}

fn check_size(check: Check) -> usize {
    match check {
        Check::None => 0,
        Check::Crc32 => 4,
        Check::Crc64 => 8,
        Check::Sha256 => 32,
    }
}

fn check_of(check: Check, data: &[u8]) -> Vec<u8> {
    match check {
        Check::None => Vec::new(),
        Check::Crc32 => crc32(data).to_le_bytes().to_vec(),
        Check::Crc64 => crc64(data).to_le_bytes().to_vec(),
        Check::Sha256 => sha256(data).to_vec(),
    }
}

fn parse_block(stream: &[u8], range: Range<usize>, check: Check, sizes: (u64, u64)) -> ParsedBlock {
    let bytes = &stream[range.clone()];
    let (unpadded_size, uncompressed_size) = sizes;
    let header_size = (usize::from(bytes[0]) + 1) * 4;
    let header = split_crc(&bytes[..header_size]);
    let flags = header[1];
    assert_eq!(flags & 0x3c, 0);
    let mut fields = &header[2..];
    let header_sizes = match flags >> 6 {
        0 => None,
        3 => Some((read_integer(&mut fields), read_integer(&mut fields))),
        _ => panic!("only one of the sizes is there"),
    };
    let filters = (0..=flags & 3)
        .map(|_| {
            let id = read_integer(&mut fields);
            let (props, rest) = fields[1..].split_at(usize::from(fields[0]));
            fields = rest;
            (id, props.to_vec())
        })
        .collect();
    assert!(fields.len() < 4 && fields.iter().all(|byte| *byte == 0));

    let packed_size = unpadded_size as usize - header_size - check_size(check);
    let (packed, rest) = bytes[header_size..].split_at(packed_size);
    let (padding, check) = rest.split_at(rest.len() - check_size(check));
    assert!(padding.len() < 4 && padding.iter().all(|byte| *byte == 0));
    if let Some(header_sizes) = header_sizes {
        assert_eq!(header_sizes, (packed_size as u64, uncompressed_size));
    }
    ParsedBlock {
        range,
        header_sizes,
        filters,
        packed: packed.to_vec(),
        check: check.to_vec(),
        uncompressed_size,
    }
}

/// Splits a stream into its blocks and checks every other field against the specification.
fn parse(stream: &[u8], check: Check) -> Vec<ParsedBlock> {
    let flags = [0, [0, 1, 4, 10][check as usize]];
    assert_eq!(stream.len() % 4, 0);
    assert_eq!(stream[..6], [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0]);
    assert_eq!(split_crc(&stream[6..12]), flags);

    let (stream, footer) = stream.split_at(stream.len() - 12);
    assert_eq!(footer[..4], crc32(&footer[4..10]).to_le_bytes());
    assert_eq!(footer[8..10], flags);
    assert_eq!(&footer[10..], b"YZ");
    let backward_size = u32::from_le_bytes(footer[4..8].try_into().unwrap());

    let index_start = stream.len() - (backward_size as usize + 1) * 4;
    let mut index = split_crc(&stream[index_start..]);
    assert_eq!(index[0], 0);
    index = &index[1..];
    let mut start = 12;
    let blocks = (0..read_integer(&mut index))
        .map(|_| {
            let sizes = (read_integer(&mut index), read_integer(&mut index));
            let end = start + (sizes.0 as usize).next_multiple_of(4);
            let block = parse_block(stream, start..end, check, sizes);
            start = end;
            block
        })
        .collect();
    assert!(index.len() < 4 && index.iter().all(|byte| *byte == 0));
    assert_eq!(start, index_start);
    blocks
}

/// Checks the fields of the stream, the checks and the decoded data.
fn assert_valid(stream: &[u8], data: &[u8], check: Check, context: &str) {
    let mut rest = data;
    for block in parse(stream, check) {
        assert_ne!(block.uncompressed_size, 0, "{context}");
        let (block_data, next) = rest.split_at(block.uncompressed_size as usize);
        assert_eq!(block.check, check_of(check, block_data), "{context}");
        rest = next;
    }
    assert!(rest.is_empty(), "{context}");
    assert!(decode(stream) == data, "{context}");
}

/// Compares the encoder with the SDK for every pair of buffer sizes.
///
/// When the input ends at the end of a block, the SDK adds an empty block, and the encoder does
/// not.
fn assert_equals_sdk(data: &[u8], options: &XzOptions, check: Check, sizes: &[(usize, usize)]) {
    let options = &options.clone().with_check(check);
    let expected = encode_with_sdk(data, options);
    let mut expected_blocks = parse(&expected, check);
    let has_empty_block = expected_blocks
        .last()
        .is_some_and(|block| block.uncompressed_size == 0);

    for &(input_len, output_len) in sizes {
        let context = format!("{options:?}, {} bytes, input by {input_len}", data.len());
        let encoded = encode_in_pieces(data, options, input_len, output_len);
        if !has_empty_block {
            assert!(encoded == expected, "{context}");
        }
    }

    let encoded = compress(data, options).unwrap().compressed;
    let context = format!("{options:?}, {} bytes", data.len());
    if has_empty_block {
        let empty = expected_blocks.pop().unwrap();
        let blocks = parse(&encoded, check);
        assert_eq!(blocks.len(), expected_blocks.len(), "{context}");
        let end = empty.range.start;
        assert!(encoded[..end] == expected[..end], "{context}");
        for &(input_len, output_len) in sizes {
            let split = encode_in_pieces(data, options, input_len, output_len);
            assert!(split == encoded, "{context}, input by {input_len}");
        }
    }
    assert_valid(&encoded, data, check, &context);
}

fn fast_lzma2(dict_size: u32) -> Lzma2Options {
    let lzma = LzmaOptions::builder()
        .algorithm(Algorithm::Fast)
        .match_finder(MatchFinder::HashChain4)
        .dict_size(dict_size)
        .unwrap()
        .build();
    Lzma2Options::default().with_lzma_options(lzma)
}

fn normal_lzma2(dict_size: u32) -> Lzma2Options {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    Lzma2Options::default().with_lzma_options(lzma)
}

fn fast_options() -> XzOptions {
    XzOptions::default().with_lzma2_options(fast_lzma2(1 << 16))
}

#[test]
fn output_equals_the_sdk_for_any_split() {
    let sizes = [(usize::MAX, 1 << 16), (4099, 777)];
    for lzma2 in [fast_lzma2(1 << 20), normal_lzma2(1 << 12)] {
        let options = XzOptions::default().with_lzma2_options(lzma2);
        for data in [b"x".to_vec(), text(100_000), mixed(300_000)] {
            assert_equals_sdk(&data, &options, Check::Crc32, &sizes);
        }
    }
    let data = mixed(20_000);
    assert_equals_sdk(&data, &fast_options(), Check::Crc32, &[(1, 1)]);
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn output_equals_the_sdk_with_every_check() {
    for check in CHECKS {
        for len in 1..=5 {
            assert_equals_sdk(&text(len), &fast_options(), check, &[(1, 1)]);
        }
        assert_equals_sdk(&text(50_000), &fast_options(), check, &[(999, 999)]);
    }
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn output_equals_the_sdk_with_every_filter() {
    let offsets = supported_filters().into_iter().map(|filter| match filter {
        Filter::Branch { filter, .. } => Filter::Branch {
            filter,
            start_offset: 0xffff_fff0,
        },
        delta => delta,
    });
    for filter in supported_filters().into_iter().chain(offsets) {
        let options = fast_options().with_filter(filter);
        // More than the filter buffers in one piece.
        let data = branch_heavy_data(70_001);
        let sizes = [(usize::MAX, 1 << 16), (1021, 4096), (7, 4096)];
        assert_equals_sdk(&data, &options, Check::Crc32, &sizes);
        for len in 1..40 {
            assert_equals_sdk(&data[..len], &options, Check::Crc32, &[(1, 64)]);
        }
    }
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn output_equals_the_sdk_with_filters_and_several_chunks() {
    // Zeros fill an LZMA2 chunk up to its largest input size of 2 MiB.
    let mut data = branch_heavy_data(50_001);
    data.resize(5 << 20, 0);
    data.extend(branch_heavy_data(50_002));
    for filter in [BranchFilter::X86.into(), Filter::Delta { distance: 3 }] {
        let options = fast_options().with_filter(filter);
        let sizes = [(usize::MAX, 1 << 16), (99_991, 1000)];
        assert_equals_sdk(&data, &options, Check::Crc64, &sizes);
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn output_equals_the_sdk_with_blocks() {
    for lzma2 in [fast_lzma2(1 << 16), normal_lzma2(1 << 16)] {
        for (block_size, len) in [
            (1, 5),
            (1000, 999),
            (1000, 1000),
            (1000, 3001),
            (100_000, 250_000),
        ] {
            for has_sizes in [false, true] {
                let options = XzOptions::default()
                    .with_lzma2_options(lzma2.clone())
                    .with_block_size(block_size)
                    .with_force_write_sizes_in_header(has_sizes);
                let sizes = [(usize::MAX, 1 << 16), (333, 50)];
                assert_equals_sdk(&mixed(len), &options, Check::Crc64, &sizes);
            }
        }
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn output_equals_the_sdk_with_filters_and_blocks() {
    let data = branch_heavy_data(3500);
    for filter in supported_filters() {
        for block_size in [7, 1001] {
            for has_sizes in [false, true] {
                let options = fast_options()
                    .with_filter(filter)
                    .with_block_size(block_size)
                    .with_force_write_sizes_in_header(has_sizes);
                let data = &data[..data.len().min(block_size as usize * 50)];
                assert_equals_sdk(data, &options, Check::Sha256, &[(100, 100)]);
            }
        }
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn block_sizes_mean_the_same_as_in_the_sdk() {
    let data = text(10_000);
    for block_size in [None, Some(0), Some(3000), Some(u64::MAX)] {
        for lzma2_block_size in [
            None,
            Some(0),
            Some(700),
            Some(3000),
            Some(4000),
            Some(u64::MAX),
        ] {
            for reduce_size in [None, Some(5000), Some(1 << 20)] {
                let mut lzma2 = fast_lzma2(1 << 16);
                if let Some(size) = lzma2_block_size {
                    lzma2 = lzma2.with_block_size(size);
                }
                let mut options = XzOptions::default()
                    .with_lzma2_options(lzma2)
                    .with_force_write_sizes_in_header(true);
                if let Some(size) = block_size {
                    options = options.with_block_size(size);
                }
                if let Some(size) = reduce_size {
                    options = options.with_reduce_size(size);
                }
                assert_equals_sdk(&data, &options, Check::Crc32, &[(333, 1000)]);
            }
        }
    }
}

#[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
#[test]
fn thread_options_do_not_change_the_output() {
    let options = fast_options().with_block_size(1000);
    let threads = options
        .clone()
        .with_num_total_threads(NonZeroU32::new(8).unwrap())
        .with_num_block_threads_reduced(2)
        .with_num_block_threads_max(4);
    let data = text(5000);
    assert_eq!(compress(&data, &options), compress(&data, &threads));
}

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
#[test]
fn thread_options_are_refused() {
    let threads = XzOptions::default().with_num_total_threads(NonZeroU32::new(8).unwrap());
    for options in [threads, XzOptions::default().with_reduce_size(1)] {
        let error = Encoder::new(options).err();
        assert!(matches!(error, Some(Error::UnsupportedFeature(_))));
    }
}

#[test]
fn every_option_gives_a_valid_stream() {
    let data = [branch_heavy_data(1200), text(1800)].concat();
    let mut chains = vec![Vec::new()];
    chains.extend(supported_filters().into_iter().map(|filter| vec![filter]));
    for check in CHECKS {
        for chain in &chains {
            for block_size in [0, 999, 1000] {
                let options = fast_options()
                    .with_check(check)
                    .with_filters(chain)
                    .with_block_size(block_size)
                    .with_force_write_sizes_in_header(block_size == 999);
                let context = format!("{options:?}");
                let encoded = encode_in_pieces(&data, &options, 100, 100);
                assert_valid(&encoded, &data, check, &context);

                let blocks = parse(&encoded, check);
                let block_count = match block_size {
                    0 => 1,
                    size => data.len().div_ceil(size as usize),
                };
                assert_eq!(blocks.len(), block_count, "{context}");
                for block in &blocks {
                    assert_eq!(block.header_sizes.is_some(), block_size == 999, "{context}");
                    assert_eq!(block.filters.len(), chain.len() + 1, "{context}");
                    assert_eq!(block.filters.last().unwrap().0, 0x21, "{context}");
                }
            }
        }
    }
}

#[test]
fn a_filter_chain_is_written_as_in_the_specification() {
    let filters = [
        Filter::Delta { distance: 3 },
        Filter::Branch {
            filter: BranchFilter::Arm,
            start_offset: 0x1234_5678,
        },
        BranchFilter::X86.into(),
    ];
    let options = fast_options().with_filters(&filters);
    let encoded = compress(b"x", &options).unwrap().compressed;
    // Filter count minus one, then the ID, the size of the properties and the properties of each.
    let header = [
        &[4, 3][..],
        &[3, 1, 2],
        &[7, 4, 0x78, 0x56, 0x34, 0x12],
        &[4, 0],
        &[0x21, 1, 8],
    ]
    .concat();
    assert_eq!(encoded[12..28], header);
    assert_eq!(encoded[28..32], crc32(&header).to_le_bytes());
}

#[test]
fn filter_chains_give_valid_streams() {
    let x86 = Filter::from(BranchFilter::X86);
    let ia64 = Filter::Branch {
        filter: BranchFilter::Ia64,
        start_offset: 0x40,
    };
    let sparc = Filter::Branch {
        filter: BranchFilter::Sparc,
        start_offset: 0xffff_fffc,
    };
    let delta = Filter::Delta { distance: 4 };
    let mut chains = vec![
        vec![x86, x86],
        vec![delta, x86, delta],
        vec![ia64, sparc, x86],
        vec![x86, ia64, ia64],
    ];
    for first in supported_filters() {
        chains.extend(
            supported_filters()
                .into_iter()
                .map(|last| vec![first, last]),
        );
    }

    let data = branch_heavy_data(2017);
    for chain in &chains {
        for block_size in [0, 19, 1001] {
            // The dictionary is small, because SDK 9.20 clears it for every block.
            let options = XzOptions::default()
                .with_lzma2_options(fast_lzma2(1 << 12))
                .with_filters(chain)
                .with_block_size(block_size)
                .with_force_write_sizes_in_header(block_size == 19);
            let data = if block_size == 19 {
                &data[..100]
            } else {
                &data
            };
            let context = format!("{options:?}");
            let encoded = encode_in_pieces(data, &options, 100, 100);
            assert_valid(&encoded, data, Check::Crc32, &context);
            assert!(encode_in_pieces(data, &options, 1, 1 << 16) == encoded);
            for block in parse(&encoded, Check::Crc32) {
                let filters: Vec<_> = chain
                    .iter()
                    .map(|filter| (filter_id(*filter).into(), filter_properties(*filter)))
                    .collect();
                assert_eq!(block.filters[..chain.len()], filters, "{context}");
            }
        }
    }
}

#[test]
fn sizes_in_the_header_need_a_block_size() {
    let data = text(3000);
    let expected = compress(&data, &fast_options()).unwrap().compressed;
    for block_size in [None, Some(0), Some(u64::MAX)] {
        let mut options = fast_options().with_force_write_sizes_in_header(true);
        if let Some(size) = block_size {
            options = options.with_block_size(size);
        }
        let encoded = compress(&data, &options).unwrap().compressed;
        let blocks = parse(&encoded, Check::Crc32);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].header_sizes, None);
        assert!(encoded == expected, "{block_size:?}");
    }
}

#[test]
fn the_index_lists_many_blocks() {
    // The number of blocks takes two bytes in the index.
    let data = text(3000);
    for has_sizes in [false, true] {
        let options = XzOptions::default()
            .with_lzma2_options(fast_lzma2(1 << 12))
            .with_block_size(10)
            .with_force_write_sizes_in_header(has_sizes);
        let encoded = encode_in_pieces(&data, &options, 7, 100);
        assert_eq!(parse(&encoded, Check::Crc32).len(), 300);
        assert_valid(&encoded, &data, Check::Crc32, "300 blocks");
    }
}

#[test]
fn blocks_do_not_depend_on_each_other() {
    let data = mixed(3500);
    let x86 = Filter::from(BranchFilter::X86);
    let delta = Filter::Delta { distance: 3 };
    for filters in [&[][..], &[x86], &[delta], &[x86, delta, x86]] {
        let options = fast_options().with_filters(filters).with_block_size(1000);
        let encoded = compress(&data, &options).unwrap().compressed;
        let blocks = parse(&encoded, Check::Crc32);
        assert_eq!(blocks.len(), 4);
        for (block, block_data) in blocks.iter().zip(data.chunks(1000)) {
            let single = compress(block_data, &options).unwrap().compressed;
            assert!(
                encoded[block.range.clone()]
                    == single[parse(&single, Check::Crc32)[0].range.clone()]
            );
        }
    }
}

#[test]
fn blocks_have_the_same_data_as_one_stream_of_the_sdk() {
    let data = mixed(3500);
    let options = fast_options().with_block_size(1000);
    let encoded = compress(&data, &options).unwrap().compressed;
    for (block, block_data) in parse(&encoded, Check::Crc32).iter().zip(data.chunks(1000)) {
        // In older versions `Xz_Encode` has no block size. Only 9.20 does not make the dictionary
        // smaller for small blocks.
        #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
        let options = options.clone();
        #[cfg(feature = "sdk-16-04")]
        let options = XzOptions::default().with_lzma2_options(fast_lzma2(1 << 12));
        #[cfg(feature = "sdk-9-20")]
        let options = fast_options();
        let expected = encode_with_sdk(block_data, &options);
        let expected = &parse(&expected, Check::Crc32)[0];
        assert!(block.packed == expected.packed);
        assert_eq!(block.filters, expected.filters);
    }
}

#[test]
fn empty_input_gives_a_stream_without_blocks() {
    crate::sdk::initialize_xz_crc_tables();
    let mut expected = Vec::new();
    let mut out_stream = VecOutStream::new(&mut expected);
    // SAFETY: The CRC tables are initialized above, and `out_stream` is live during the call.
    let code = unsafe { lzma_sdk_c_sys::Xz_EncodeEmpty(out_stream.as_ptr()) };
    assert_eq!(code, 0);

    for check in CHECKS {
        let options = XzOptions::default()
            .with_check(check)
            .with_filter(BranchFilter::X86)
            .with_block_size(10)
            .with_force_write_sizes_in_header(true);
        let encoded = encode_in_pieces(&[], &options, 1, 5);
        assert_eq!(encoded.len(), 32);
        assert!(parse(&encoded, check).is_empty());
        assert!(decode(&encoded).is_empty());
        if check == Check::None {
            assert_eq!(encoded, expected);
        }
    }
}

#[test]
fn input_that_ends_with_a_block_adds_no_empty_block() {
    let data = text(3000);
    for has_sizes in [false, true] {
        let options = fast_options()
            .with_block_size(1000)
            .with_force_write_sizes_in_header(has_sizes);
        // The end comes with the last bytes, or in a call without input.
        let with_input = encode_in_pieces(&data, &options, 1000, 1 << 16);
        let mut encoder = Encoder::new(options).unwrap();
        let mut encoded = vec![0_u8; 1 << 16];
        let (consumed, written) = encoder
            .process(&data, &mut encoded, LzmaAction::Run)
            .unwrap();
        assert_eq!(consumed, data.len());
        let (_, end) = encoder
            .process(&[], &mut encoded[written..], LzmaAction::Finish)
            .unwrap();
        assert!(encoder.is_finished());
        assert!(encoded[..written + end] == with_input);
        assert_eq!(parse(&with_input, Check::Crc32).len(), 3);
    }
}

#[test]
fn a_full_block_is_written_before_more_input_arrives() {
    for has_sizes in [false, true] {
        let options = fast_options()
            .with_block_size(1000)
            .with_force_write_sizes_in_header(has_sizes);
        let mut encoder = Encoder::new(options).unwrap();
        let mut output = vec![0_u8; 1 << 12];
        let data = noise(1000);
        let (_, header_len) = encoder
            .process(&data[..999], &mut output, LzmaAction::Run)
            .unwrap();
        assert_eq!(header_len, 12);
        let (_, block_len) = encoder
            .process(&data[999..], &mut output, LzmaAction::Run)
            .unwrap();
        assert!(block_len > 1000);
    }
}

#[test]
fn queues_stay_small() {
    const BLOCK_SIZE: usize = 300_000;
    let data = noise(1 << 20);
    let mut output = vec![0_u8; 1 << 16];
    for filters in [&[][..], &[BranchFilter::X86.into(); 3]] {
        let options = fast_options()
            .with_filters(filters)
            .with_block_size(BLOCK_SIZE as u64)
            .with_force_write_sizes_in_header(true);
        let mut encoder = Encoder::new(options).unwrap();
        for _ in 0..3 {
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let (consumed, written) =
                    encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
                assert!(consumed != 0 || written != 0, "no progress and no error");
                rest = &rest[consumed..];
                // The input of one block, and the output with the spare room of a `Vec`.
                assert!(encoder.inner.queued_memory() <= 4 * BLOCK_SIZE);
            }
        }
    }
}

#[test]
fn the_memory_estimate_covers_an_encoder() {
    const BLOCK_SIZE: usize = 1 << 21;
    let data = noise(BLOCK_SIZE + 1000);
    let options = fast_options().with_block_size(BLOCK_SIZE as u64);
    let with_filters = options.clone().with_filters(&[BranchFilter::X86.into(); 3]);
    let with_sizes = options.clone().with_force_write_sizes_in_header(true);
    for (options, held_size) in [
        (fast_options(), 0),
        (options, 0),
        (with_filters, 0),
        // The estimate has room for the time when the queue moves to a larger allocation.
        (with_sizes, 3 * BLOCK_SIZE as u64),
    ] {
        let estimate = options.memory_usage().unwrap();
        let old_size = allocated_size();
        let mut encoder = Encoder::new(options.clone()).unwrap();
        let mut queued = 0;
        run_stream(&data, usize::MAX, 1 << 16, |input, output, action| {
            let result = encoder.process(input, output, action);
            queued = queued.max(encoder.inner.queued_memory());
            (result, encoder.is_finished())
        });
        let size = (allocated_size() - old_size + queued) as u64;
        let context = format!("{options:?}: {size} of {estimate}");
        assert!(size <= estimate, "{context}");
        assert!(
            estimate <= size + size / 4 + held_size + (1 << 20),
            "{context}"
        );
    }
}

#[test]
fn one_long_block_is_written_while_input_arrives() {
    let data = noise(5 << 20);
    let mut output = vec![0_u8; 1 << 16];
    for filters in [&[][..], &[BranchFilter::X86.into(); 3]] {
        let mut encoder = Encoder::new(fast_options().with_filters(filters)).unwrap();
        let mut encoded = Vec::new();
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (consumed, written) = encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
            assert!(consumed != 0 || written != 0, "no progress and no error");
            rest = &rest[consumed..];
            encoded.extend_from_slice(&output[..written]);
            // The input of one chunk with the spare room of a `Vec`, and the output.
            assert!(encoder.inner.queued_memory() <= 2 * Lzma2ChunkCoder::MAX_INPUT + (1 << 17));
        }
        assert!(encoded.len() > data.len() / 2);

        while !encoder.is_finished() {
            let (_, written) = encoder
                .process(&[], &mut output, LzmaAction::Finish)
                .unwrap();
            encoded.extend_from_slice(&output[..written]);
        }
        assert!(decode(&encoded) == data);
    }
}

#[test]
fn the_constructor_checks_the_options() {
    let lzma = LzmaOptions::builder()
        .literal_context_bits(LiteralContextBits::new(4).unwrap())
        .literal_pos_bits(LiteralPosBits::new(4).unwrap())
        .build();
    let lzma2 = Lzma2Options::default().with_lzma_options(lzma);
    let options = XzOptions::default().with_lzma2_options(lzma2);
    assert_eq!(Encoder::new(options.clone()).err(), Some(Error::Param));
    assert_eq!(compress(&[], &options), Err(Error::Param));

    for distance in [0, 257] {
        let options = XzOptions::default().with_filter(Filter::Delta { distance });
        let error = Encoder::new(options).err();
        assert!(matches!(error, Some(Error::InvalidOption { .. })));
    }

    for filter in ALL_BRANCH_FILTERS {
        let result = Encoder::new(XzOptions::default().with_filter(filter));
        if filter.is_supported() {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result.err(), Some(Error::UnsupportedFeature(_))));
        }
    }
}

#[test]
fn failed_allocations_are_reported_by_the_constructor() {
    let mut count = 0;
    while let Err(error) = with_allocations(count, || Encoder::new(fast_options())) {
        assert_eq!(error, Error::Mem);
        count += 1;
    }
    assert!(count > 3);
}

#[test]
fn a_new_block_needs_no_more_sdk_memory() {
    let data = mixed(3500);
    let options = fast_options().with_block_size(1000);
    let mut encoder = Encoder::new(options.clone()).unwrap();
    let encoded = without_memory(|| {
        run_stream(&data, 700, 500, |input, output, action| {
            let result = encoder.process(input, output, action);
            (result, encoder.is_finished())
        })
    });
    assert!(encoded == compress(&data, &options).unwrap().compressed);
}

/// Checks that `break_encoder` makes a block fail and that every later call returns `error`.
fn assert_error_is_kept(options: &XzOptions, error: &Error, break_encoder: fn(&mut Encoder, bool)) {
    let mut encoder = Encoder::new(options.clone()).unwrap();
    let mut output = [0_u8; 512];
    // The stream header does not wait for a block.
    assert_eq!(
        encoder.process(&[], &mut output, LzmaAction::Run),
        Ok((0, 12))
    );
    break_encoder(&mut encoder, true);
    let result = encoder.process(b"0123456789", &mut output, LzmaAction::Run);
    assert!(matches!(result, Ok((10, _))));
    let totals = (encoder.total_in(), encoder.total_out());

    break_encoder(&mut encoder, false);
    for action in [LzmaAction::Run, LzmaAction::Finish, LzmaAction::Run] {
        let result = encoder.process(b"more", &mut output, action);
        assert_eq!(result, Err(error.clone()));
    }
    assert_eq!((encoder.total_in(), encoder.total_out()), totals);
    assert!(!encoder.is_finished());
}

#[test]
fn a_failed_allocation_is_reported_by_every_later_call() {
    for has_sizes in [false, true] {
        let options = fast_options()
            .with_block_size(10)
            .with_force_write_sizes_in_header(has_sizes);
        assert_error_is_kept(&options, &Error::Mem, |encoder, fails| {
            encoder.inner.set_output_fails(fails);
        });
        assert_error_is_kept(&options, &Error::Mem, |encoder, fails| {
            encoder.inner.parts().1.index.fails = fails;
        });
    }
}

#[test]
fn a_missing_part_of_a_later_block_is_not_its_end() {
    let options = fast_options().with_block_size(1000);
    let mut encoder = Encoder::new(options).unwrap();
    let mut output = vec![0_u8; 1 << 12];
    let result = encoder.process(&text(1000), &mut output, LzmaAction::Run);
    assert!(matches!(result, Ok((1000, _))));

    // The block starts with this call, and the encoder codes it without the rest of its input.
    encoder.process(b"a", &mut output, LzmaAction::Run).unwrap();
    encoder.inner.code_too_early_after(1);
    let result = encoder.process(b"b", &mut output, LzmaAction::Run);
    assert!(matches!(result, Ok((1, _))));
    let result = encoder.process(&[], &mut output, LzmaAction::Run);
    assert_eq!(result, Err(Error::Read));
}

#[test]
fn more_input_than_the_format_allows_is_an_error() {
    let mut encoder = Encoder::new(fast_options()).unwrap();
    let left = encoder.inner.parts().1.index.uncompressed_left();
    encoder.inner.parts().1.index.push(100, left - 5).unwrap();

    let mut output = [0_u8; 64];
    let result = encoder.process(b"0123456789", &mut output, LzmaAction::Run);
    assert!(matches!(result, Ok((5, _))));
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        let result = encoder.process(b"56789", &mut output, action);
        assert_eq!(result, Err(Error::SizeOverflow));
    }
    assert_eq!(encoder.total_in(), 5);
}

#[test]
fn calls_after_the_end_do_not_change_the_stream() {
    let mut encoder = Encoder::new(fast_options()).unwrap();
    let mut output = [0_u8; 512];
    encoder
        .process(b"abc", &mut output, LzmaAction::Finish)
        .unwrap();
    assert!(encoder.is_finished());
    for action in [LzmaAction::Run, LzmaAction::Finish] {
        assert_eq!(encoder.process(&[], &mut output, action), Ok((0, 0)));
        assert_eq!(
            encoder.process(b"d", &mut output, action),
            Err(Error::Param)
        );
    }
    assert!(encoder.is_finished());
    assert_eq!(encoder.total_in(), 3);
}

#[test]
fn a_full_output_buffer_is_an_error_only_at_the_end() {
    let mut encoder = Encoder::new(fast_options()).unwrap();
    // The stream header waits for room.
    assert_eq!(encoder.process(&[], &mut [], LzmaAction::Run), Ok((0, 0)));
    assert_eq!(
        encoder.process(b"abc", &mut [], LzmaAction::Finish),
        Ok((3, 0))
    );
    let result = encoder.process(&[], &mut [], LzmaAction::Finish);
    assert_eq!(result, Err(Error::OutputEof));

    let mut output = [0_u8; 512];
    let (_, written) = encoder
        .process(&[], &mut output, LzmaAction::Finish)
        .unwrap();
    assert_eq!(decode(&output[..written]), b"abc");
}

/// Repeats the call until `action` is complete and adds the output to `encoded`.
fn write(
    encoder: &mut Encoder,
    data: &[u8],
    action: LzmaAction,
    output_len: usize,
    encoded: &mut Vec<u8>,
) {
    let mut output = vec![0_u8; output_len];
    let mut rest = data;
    while !encoder.is_finished() {
        let (consumed, written) = encoder.process(rest, &mut output, action).unwrap();
        rest = &rest[consumed..];
        encoded.extend_from_slice(&output[..written]);
        let is_run_over = action == LzmaAction::Run && rest.is_empty();
        if is_run_over || action.is_flush() && encoder.is_flushed() {
            break;
        }
    }
    assert!(rest.is_empty());
}

#[test]
fn a_full_flush_ends_the_block() {
    let data = branch_heavy_data(5000);
    let x86 = Filter::from(BranchFilter::X86);
    for action in [LzmaAction::FullFlush, LzmaAction::FullBarrier] {
        for filters in [&[][..], &[x86], &[Filter::Delta { distance: 2 }, x86]] {
            for (block_size, has_sizes) in [(0, false), (1000, false), (1000, true)] {
                for output_len in [1, 1 << 12] {
                    let options = fast_options()
                        .with_filters(filters)
                        .with_block_size(block_size)
                        .with_force_write_sizes_in_header(has_sizes);
                    let context = format!("{action:?}, {output_len}, {options:?}");
                    let mut encoder = Encoder::new(options).unwrap();
                    let mut encoded = Vec::new();
                    let mut expected_sizes = Vec::new();
                    let mut rest = data.as_slice();
                    // Some of the flushes come at the end of a full block.
                    for size in [300, 1000, 0, 1, 1300, 0, 2000, 399] {
                        let (piece, next) = rest.split_at(size);
                        rest = next;
                        write(&mut encoder, piece, action, output_len, &mut encoded);

                        let max_size = if block_size == 0 { 5000 } else { 1000 };
                        expected_sizes.extend(piece.chunks(max_size).map(<[u8]>::len));
                        let mut decoded = vec![0_u8; 5000];
                        let (_, decoded_len) = Decoder::new()
                            .unwrap()
                            .process(&encoded, &mut decoded, LzmaAction::Run)
                            .unwrap();
                        let input_len = data.len() - rest.len();
                        assert!(decoded[..decoded_len] == data[..input_len], "{context}");
                    }
                    let finish = LzmaAction::Finish;
                    write(&mut encoder, &[], finish, output_len, &mut encoded);

                    assert_valid(&encoded, &data, Check::Crc32, &context);
                    let sizes: Vec<_> = parse(&encoded, Check::Crc32)
                        .iter()
                        .map(|block| block.uncompressed_size as usize)
                        .collect();
                    assert_eq!(sizes, expected_sizes, "{context}");
                }
            }
        }
    }
}

#[test]
fn a_block_goes_on_after_a_sync_flush() {
    let data = mixed(5000);
    let mut encoder = Encoder::new(fast_options().with_block_size(1000)).unwrap();
    let mut encoded = Vec::new();
    for piece in data.chunks(250) {
        write(
            &mut encoder,
            piece,
            LzmaAction::SyncFlush,
            100,
            &mut encoded,
        );
    }
    write(&mut encoder, &[], LzmaAction::Finish, 100, &mut encoded);
    assert_valid(&encoded, &data, Check::Crc32, "sync flushes");
    assert_eq!(parse(&encoded, Check::Crc32).len(), 5);
}

#[test]
fn a_flush_needs_no_more_sdk_memory() {
    let data = mixed(3000);
    let mut encoder = Encoder::new(fast_options()).unwrap();
    let mut encoded = Vec::new();
    without_memory(|| {
        for (piece, action) in data
            .chunks(500)
            .zip([LzmaAction::SyncFlush, LzmaAction::FullFlush].repeat(3))
        {
            write(&mut encoder, piece, action, 100, &mut encoded);
        }
        write(&mut encoder, &[], LzmaAction::Finish, 100, &mut encoded);
    });
    assert_valid(&encoded, &data, Check::Crc32, "no memory");
}

fn lzma2_with_lc(lzma: LzmaOptionsBuilder, lc: u32) -> Lzma2Options {
    let lzma = lzma
        .dict_size(1 << 16)
        .unwrap()
        .literal_context_bits(LiteralContextBits::new(lc).unwrap())
        .build();
    Lzma2Options::default().with_lzma_options(lzma)
}

#[test]
fn every_block_can_have_its_own_filters() {
    let delta = Filter::Delta { distance: 4 };
    let x86 = Filter::from(BranchFilter::X86);
    let chains: [(Lzma2Options, &[Filter]); 7] = [
        (fast_lzma2(1 << 16), &[x86]),
        (normal_lzma2(1 << 12), &[]),
        (fast_lzma2(1 << 20), &[delta, x86]),
        // Only the filters change, and then only one option.
        (fast_lzma2(1 << 20), &[delta]),
        (lzma2_with_lc(LzmaOptions::builder(), 3), &[delta]),
        (lzma2_with_lc(LzmaOptions::builder(), 0), &[x86, x86, x86]),
        // The block size of the stream stays.
        (fast_lzma2(1 << 14).with_block_size(700), &[]),
    ];
    let data = branch_heavy_data(1500);
    for block_size in [0, 1000] {
        for output_len in [1, 1 << 12] {
            let base = XzOptions::default()
                .with_block_size(block_size)
                .with_check(Check::Sha256);
            let first = base.clone().with_lzma2_options(normal_lzma2(1 << 14));
            let mut encoder = Encoder::new(first).unwrap();
            let mut encoded = Vec::new();
            let mut expected = Vec::new();
            for (lzma2, filters) in &chains {
                encoder.update_filters(lzma2.clone(), filters).unwrap();
                let flush = LzmaAction::FullFlush;
                write(&mut encoder, &data, flush, output_len, &mut encoded);

                let options = base
                    .clone()
                    .with_block_size(if block_size == 0 {
                        u64::MAX
                    } else {
                        block_size
                    })
                    .with_lzma2_options(lzma2.clone())
                    .with_filters(filters);
                let single = compress(&data, &options).unwrap().compressed;
                for block in parse(&single, Check::Sha256) {
                    expected.extend_from_slice(&single[block.range]);
                }
            }
            write(
                &mut encoder,
                &[],
                LzmaAction::Finish,
                output_len,
                &mut encoded,
            );
            assert_valid(&encoded, &data.repeat(7), Check::Sha256, "all chains");
            assert!(encoded[12..12 + expected.len()] == expected);
        }
    }
}

#[test]
fn filters_can_change_while_no_block_is_open() {
    let mut encoder = Encoder::new(fast_options().with_block_size(10)).unwrap();
    let x86 = [BranchFilter::X86.into()];
    let mut output = [0_u8; 200];
    encoder
        .process(b"01234", &mut output, LzmaAction::Run)
        .unwrap();
    let result = encoder.update_filters(fast_lzma2(1 << 12), &x86);
    assert_eq!(result, Err(Error::Param));
    // The block is full, but there is no room for it.
    encoder.process(b"56789", &mut [], LzmaAction::Run).unwrap();
    let result = encoder.update_filters(fast_lzma2(1 << 12), &x86);
    assert_eq!(result, Err(Error::Param));
    encoder.process(&[], &mut output, LzmaAction::Run).unwrap();
    encoder.update_filters(fast_lzma2(1 << 12), &x86).unwrap();
}

#[test]
fn a_failed_update_leaves_the_old_filters() {
    let data = branch_heavy_data(3000);
    let old = fast_options().with_filter(BranchFilter::X86);
    let run = |update: &dyn Fn(&mut Encoder)| {
        let mut encoder = Encoder::new(old.clone()).unwrap();
        let mut encoded = Vec::new();
        for piece in data.chunks(1000) {
            update(&mut encoder);
            write(
                &mut encoder,
                piece,
                LzmaAction::FullFlush,
                100,
                &mut encoded,
            );
        }
        write(&mut encoder, &[], LzmaAction::Finish, 100, &mut encoded);
        encoded
    };
    let expected = run(&|_| {});

    let encoded = run(&|encoder| {
        let delta = Filter::Delta { distance: 0 };
        let result = encoder.update_filters(fast_lzma2(1 << 16), &[delta]);
        assert!(matches!(result, Err(Error::InvalidOption { .. })));
        let result = encoder.update_filters(normal_lzma2(1 << 16), &[BranchFilter::X86.into(); 4]);
        assert!(matches!(result, Err(Error::InvalidOption { .. })));
        let lp = LiteralPosBits::new(2).unwrap();
        let bad = lzma2_with_lc(LzmaOptions::builder().literal_pos_bits(lp), 3);
        assert_eq!(encoder.update_filters(bad, &[]), Err(Error::Param));
    });
    assert!(encoded == expected);

    let same_but_lc = LzmaOptions::builder()
        .algorithm(Algorithm::Fast)
        .match_finder(MatchFinder::HashChain4);
    // The first options need a new SDK encoder. The second ones need three allocations: the filter
    // buffer and two tables of probabilities.
    for (lzma2, needs_only_probabilities) in [
        (normal_lzma2(1 << 14), false),
        (lzma2_with_lc(same_but_lc, 0), true),
    ] {
        let delta = [Filter::Delta { distance: 4 }];
        let mut count = 0;
        loop {
            let has_failed = Cell::new(false);
            let encoded = run(&|encoder| {
                let result =
                    with_allocations(count, || encoder.update_filters(lzma2.clone(), &delta));
                if let Err(error) = result {
                    assert_eq!(error, Error::Mem);
                    has_failed.set(true);
                }
            });
            if !has_failed.get() {
                assert!(encoded != expected);
                break;
            }
            assert!(encoded == expected, "{count} allocations");
            count += 1;
        }
        assert_eq!(count == 3, needs_only_probabilities, "{count} allocations");
    }
}

#[test]
fn compress_returns_the_payload_size() {
    let input = text(1000);
    let compressed = compress(&input, &XzOptions::default()).unwrap();
    assert_eq!(compressed.uncompressed_len, input.len());
    assert!(decode(&compressed.compressed) == input);
}

#[test]
fn the_encoder_can_move_to_another_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Encoder>();
}
