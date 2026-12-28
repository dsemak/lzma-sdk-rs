//! Moves decoders to another thread in the middle of a stream.

use std::thread;

use lzma_sdk::lzma::EndMarkerMode;
use lzma_sdk::{
    AloneDecoder, AloneEncoder, Decoder, Encoder, Error, Lzma2Decoder, Lzma2Encoder, Lzma2Options,
    LzmaAction, LzmaOptions, RawDecoder, RawEncoder, XzOptions,
};

/// The `process` method of a decoder.
type Process<D> = fn(&mut D, &[u8], &mut [u8], LzmaAction) -> Result<(usize, usize), Error>;

/// Returns bytes that do not compress well, so that both threads get data to decode.
fn payload() -> Vec<u8> {
    let mut value = 1_u32;
    (0..20_000)
        .map(|_| {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (value >> 16) as u8 & 0x3f
        })
        .collect()
}

/// Decodes all of `input` in small chunks and returns the output.
fn decode<D>(decoder: &mut D, process: Process<D>, input: &[u8], action: LzmaAction) -> Vec<u8> {
    let mut restored = Vec::new();
    let mut output = [0_u8; 512];

    for mut chunk in input.chunks(7) {
        while !chunk.is_empty() {
            let (consumed, written) = process(decoder, chunk, &mut output, action).unwrap();
            assert!(consumed != 0 || written != 0, "decoder made no progress");
            chunk = &chunk[consumed..];
            restored.extend_from_slice(&output[..written]);
        }
    }

    restored
}

/// Decodes the first half of `encoded` on this thread, then moves the decoder to another thread and
/// decodes the rest there.
fn decode_on_two_threads<D>(mut decoder: D, process: Process<D>, encoded: &[u8]) -> Vec<u8>
where
    D: Send + 'static,
{
    let (first, second) = encoded.split_at(encoded.len() / 2);
    let second = second.to_vec();

    let mut restored = decode(&mut decoder, process, first, LzmaAction::Run);
    let rest = thread::spawn(move || decode(&mut decoder, process, &second, LzmaAction::Finish))
        .join()
        .unwrap();
    restored.extend(rest);

    restored
}

#[test]
fn raw_decoder_can_change_threads() {
    let payload = payload();
    let options = LzmaOptions::default().with_end_marker(EndMarkerMode::Enabled);
    let mut encoder = RawEncoder::new(options);
    encoder
        .process(&payload, &mut [], LzmaAction::Finish)
        .unwrap();
    let encoded = encoder.encoded().unwrap();

    let decoder = RawDecoder::new(&encoded.properties().unwrap()).unwrap();
    let restored = decode_on_two_threads(decoder, RawDecoder::process, &encoded.compressed);
    assert_eq!(restored, payload);
}

#[test]
fn lzma2_decoder_can_change_threads() {
    let payload = payload();
    let mut encoder = Lzma2Encoder::new(Lzma2Options::default());
    encoder
        .process(&payload, &mut [], LzmaAction::Finish)
        .unwrap();
    let encoded = encoder.encoded().unwrap();

    let decoder = Lzma2Decoder::new(encoded.property).unwrap();
    let restored = decode_on_two_threads(decoder, Lzma2Decoder::process, &encoded.compressed);
    assert_eq!(restored, payload);
}

#[test]
fn xz_decoder_can_change_threads() {
    let payload = payload();
    let mut encoder = Encoder::new(XzOptions::default());
    encoder
        .process(&payload, &mut [], LzmaAction::Finish)
        .unwrap();
    let encoded = encoder.encoded().unwrap();

    let decoder = Decoder::new().unwrap();
    let restored = decode_on_two_threads(decoder, Decoder::process, &encoded.compressed);
    assert_eq!(restored, payload);
}

#[test]
fn alone_decoder_can_change_threads() {
    let payload = payload();
    let mut encoder = AloneEncoder::new(LzmaOptions::default());
    let mut encoded = vec![0_u8; payload.len() * 2];
    let (_, written) = encoder
        .process(&payload, &mut encoded, LzmaAction::Finish)
        .unwrap();
    assert!(encoder.is_finished());

    let decoder = AloneDecoder::new().unwrap();
    let restored = decode_on_two_threads(decoder, AloneDecoder::process, &encoded[..written]);
    assert_eq!(restored, payload);
}
