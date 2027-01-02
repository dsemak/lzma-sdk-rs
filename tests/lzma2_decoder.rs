//! Round trips and resets of the `LZMA2` decoder.

mod common;

use lzma_sdk::lzma2::compress;
use lzma_sdk::{Lzma2Decoder, Lzma2Options};

fn sample_payload() -> Vec<u8> {
    b"incremental lzma2 decode".repeat(64)
}

fn decode_all(decoder: &mut Lzma2Decoder, compressed: &[u8], output_chunk_len: usize) -> Vec<u8> {
    common::decode_all(compressed, output_chunk_len, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

#[test]
fn process_round_trips_incrementally_and_tracks_totals() {
    let input = sample_payload();
    let compressed = compress(&input, &Lzma2Options::default()).unwrap();
    let mut decoder = Lzma2Decoder::new(compressed.property).unwrap();

    let restored = decode_all(&mut decoder, &compressed.compressed, 37);

    assert_eq!(restored, input);
    assert!(decoder.is_finished());
    assert_eq!(decoder.total_in(), compressed.compressed.len() as u64);
    assert_eq!(decoder.total_out(), input.len() as u64);
}

#[test]
fn reset_clears_state_for_a_new_stream() {
    let input = sample_payload();
    let compressed = compress(&input, &Lzma2Options::default()).unwrap();
    let mut decoder = Lzma2Decoder::new(compressed.property).unwrap();

    let restored = decode_all(&mut decoder, &compressed.compressed, 41);
    assert_eq!(restored, input);

    decoder.reset();
    assert!(!decoder.is_finished());
    assert_eq!(decoder.total_in(), 0);
    assert_eq!(decoder.total_out(), 0);

    let restored = decode_all(&mut decoder, &compressed.compressed, 29);
    assert_eq!(restored, input);
}
