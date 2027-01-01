//! Tests of the memory use and of the block headers that the decoder accepts.

use std::mem::size_of;

use crate::coder::BASE_MEMORY;
use crate::sdk::OutputQueue;
use crate::testing::alloc::{allocated_size, measure_memory, with_allocations};
use crate::xz::header::{block_header, block_header_size, stream_header, BlockSizes, FilterFlags};
use crate::xz::index::Index;
use crate::xz::{compress, Check};
use crate::{
    BranchFilter, DecoderOptions, Error, Filter, Lzma2Options, Lzma2Property, LzmaAction,
    LzmaOptions, XzOptions,
};

use super::Decoder;

fn sample_payload() -> Vec<u8> {
    b"xz incremental decode".repeat(96)
}

const CHAINS: [&[Filter]; 3] = [
    &[],
    &[Filter::Delta { distance: 4 }],
    &[
        Filter::Branch {
            filter: BranchFilter::X86,
            start_offset: 0,
        },
        Filter::Branch {
            filter: BranchFilter::Ia64,
            start_offset: 16,
        },
        Filter::Delta { distance: 256 },
    ],
];

fn compress_with(data: &[u8], dict_size: u32, filters: &[Filter]) -> Vec<u8> {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    let options = XzOptions::default()
        .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma))
        .with_filters(filters);
    compress(data, &options).unwrap().compressed
}

/// Decodes into `buffer` and drops the output, so that only the decoder needs memory.
fn decode_without_output(
    decoder: &mut Decoder,
    input: &[u8],
    buffer: &mut [u8],
) -> Result<u64, Error> {
    let mut offset = 0;
    while !decoder.is_finished() {
        offset += decoder
            .process(&input[offset..], buffer, LzmaAction::Finish)?
            .0;
    }
    Ok(decoder.total_out())
}

#[test]
fn the_memory_usage_is_the_most_that_the_decoder_requests() {
    assert!(size_of::<Decoder>() as u64 + 256 <= BASE_MEMORY);

    let data = sample_payload().repeat(100);
    for filters in CHAINS {
        for dict_size in [1 << 12, 3 << 11, 1 << 20, 3 << 21, 1 << 24] {
            let input = compress_with(&data, dict_size, filters);
            for buffer_len in [100, data.len()] {
                let context = format!("{filters:?}, {dict_size} bytes of dictionary");
                let mut buffer = vec![0; buffer_len];
                let (usage, used) = measure_memory(|| {
                    let mut decoder = Box::new(Decoder::new().unwrap());
                    let result = decode_without_output(&mut decoder, &input, &mut buffer);
                    assert_eq!(result, Ok(data.len() as u64));
                    decoder.memory_usage()
                });
                assert!(used <= usage, "{context}: {used} is more than {usage}");
                // The rest is for buffers that not every chain fills.
                let spare = if filters.is_empty() { 1 << 13 } else { 1 << 17 };
                assert!(used + spare >= usage, "{context}: {used} of {usage}");

                let options = DecoderOptions::new().with_memory_limit(usage - 1);
                let mut decoder = Decoder::with_options(options).unwrap();
                let (result, used) =
                    measure_memory(|| decode_without_output(&mut decoder, &input, &mut buffer));
                let error = Error::MemoryLimit {
                    required: usage,
                    limit: usage - 1,
                };
                assert_eq!(result, Err(error), "{context}");
                assert!(used < 256, "{context}: {used} bytes over the limit");
            }
        }
    }
}

#[test]
fn blocks_never_need_memory_for_two_decoders() {
    let data = sample_payload();
    let mut input = Vec::new();
    let sizes = [1 << 20, 1 << 22, 1 << 12, 1 << 22, 1 << 21];
    for dict_size in sizes {
        for filters in CHAINS {
            input.extend(compress_with(&data, dict_size, filters));
        }
    }
    let largest = compress_with(&data, 1 << 22, CHAINS[2]);
    let mut buffer = [0; 1000];
    let mut decoder = Decoder::new().unwrap();
    decode_without_output(&mut decoder, &largest, &mut buffer).unwrap();
    let limit = decoder.memory_usage();

    let options = DecoderOptions::new().with_memory_limit(limit);
    let (result, used) = measure_memory(|| {
        let mut decoder = Decoder::with_options(options).unwrap();
        decode_without_output(&mut decoder, &input, &mut buffer)
    });
    assert_eq!(result, Ok((sizes.len() * CHAINS.len() * data.len()) as u64));
    assert!(used <= limit, "{used} is more than {limit}");
}

#[test]
fn a_dictionary_of_the_same_size_is_kept() {
    let data = sample_payload();
    let mut buffer = [0; 1000];
    let mut decoder = Decoder::new().unwrap();
    let input = compress_with(&data, 1 << 16, &[]);
    decode_without_output(&mut decoder, &input, &mut buffer).unwrap();

    for filters in CHAINS {
        decoder.reset();
        let input = compress_with(&data, 1 << 16, filters).repeat(3);
        let old_size = allocated_size();
        let result = decode_without_output(&mut decoder, &input, &mut buffer);
        assert_eq!(result, Ok(3 * data.len() as u64));
        assert_eq!(allocated_size(), old_size);
    }
}

/// Returns a stream without a check. Every block has 5 bytes of compressed data and the output `x`,
/// and `sizes` in its header.
fn stream_of_small_blocks(block_count: usize, sizes: Option<BlockSizes>) -> Vec<u8> {
    let filters = FilterFlags::new(&[], Lzma2Property::new(0));
    let header = block_header(&filters, sizes);
    // One stored byte, the end of the LZMA2 data and three bytes of padding.
    let block = [&header[..], &[1, 0, 0, b'x', 0, 0, 0, 0]].concat();
    let mut index = Index::new();
    for _ in 0..block_count {
        index.push(header.len() as u64 + 5, 1).unwrap();
    }
    let mut end = OutputQueue::new();
    index.write(Check::None, &mut end).unwrap();
    let mut end_bytes = vec![0; end.len()];
    end.drain(&mut end_bytes);
    [
        stream_header(Check::None),
        block.repeat(block_count),
        end_bytes,
    ]
    .concat()
}

#[test]
fn sizes_in_the_block_header_must_be_the_real_ones() {
    let decode = |sizes: (u64, u64), piece_len: usize| {
        let sizes = BlockSizes {
            compressed: sizes.0,
            uncompressed: sizes.1,
        };
        let input = stream_of_small_blocks(1, Some(sizes));
        let mut decoder = Decoder::new().unwrap();
        let mut buffer = vec![0; piece_len];
        for piece in input.chunks(piece_len) {
            let mut rest = piece;
            while !rest.is_empty() {
                let (consumed, _) = decoder.process(rest, &mut buffer, LzmaAction::Run)?;
                rest = &rest[consumed..];
            }
        }
        decode_without_output(&mut decoder, &[], &mut buffer)
    };

    for piece_len in [1, 100] {
        assert_eq!(decode((5, 1), piece_len), Ok(1));
        // In the first two only one size is wrong, and it is too large.
        for sizes in [(6, 1), (5, 2), (9, 9), (4, 1), (5, 0)] {
            let result = decode(sizes, piece_len);
            assert_eq!(result, Err(Error::Data), "{sizes:?} by {piece_len}");
        }
    }
}

#[test]
fn data_that_goes_on_after_the_compressed_size_is_an_error_at_once() {
    let sizes = BlockSizes {
        compressed: 4,
        uncompressed: 1,
    };
    let mut input = stream_of_small_blocks(1, Some(sizes));
    let block_start = stream_header(Check::None).len();
    let header_size = block_header_size(input[block_start]).unwrap();
    input.truncate(block_start + header_size + 4);

    let mut decoder = Decoder::new().unwrap();
    let result = decode_without_output(&mut decoder, &input, &mut [0; 100]);
    assert_eq!(result, Err(Error::Data));
}

#[test]
fn a_stream_with_many_blocks_needs_no_more_memory() {
    const BLOCK_COUNT: usize = 100_000;

    let input = stream_of_small_blocks(BLOCK_COUNT, None);

    let mut buffer = [0; 1000];
    let (usage, used) = measure_memory(|| {
        let mut decoder = Decoder::new().unwrap();
        let result = decode_without_output(&mut decoder, &input, &mut buffer);
        assert_eq!(result, Ok(BLOCK_COUNT as u64));
        decoder.memory_usage()
    });
    assert!(used <= usage, "{used} is more than {usage}");
}

#[test]
fn a_failed_allocation_is_reported_until_reset() {
    let data = sample_payload();
    for filters in CHAINS {
        let small = compress_with(&data, 1 << 12, &[]);
        let large = compress_with(&data, 1 << 16, filters);
        let mut buffer = [0; 1000];
        let mut decoder = Decoder::new().unwrap();
        let mut count = 0;
        loop {
            // The decoder has the memory of another block when the allocation fails.
            decoder.reset();
            decode_without_output(&mut decoder, &small, &mut buffer).unwrap();
            decoder.reset();
            let result = with_allocations(count, || {
                decode_without_output(&mut decoder, &large, &mut buffer)
            });
            let Err(error) = result else {
                break;
            };
            assert_eq!(error, Error::Mem);
            let again = decoder.process(&large, &mut buffer, LzmaAction::Run);
            assert_eq!(again, Err(Error::Mem));

            decoder.reset();
            assert_eq!(decoder.memory_usage(), BASE_MEMORY);
            let result = decode_without_output(&mut decoder, &large, &mut buffer);
            assert_eq!(result, Ok(data.len() as u64));
            count += 1;
        }
        // The dictionary, and with filters one buffer more than there are filters.
        let buffers = if filters.is_empty() {
            0
        } else {
            filters.len() + 1
        };
        assert_eq!(count, 1 + buffers);
    }
}
