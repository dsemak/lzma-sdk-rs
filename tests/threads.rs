//! Moves encoders and decoders to another thread in the middle of a stream.

use std::num::NonZeroU32;
use std::thread;

use lzma_sdk::lzma::EndMarkerMode;
use lzma_sdk::{
    AloneDecoder, AloneEncoder, Archive, AutoDecoder, BranchConverter, Crc64, Decoder,
    DecoderOptions, DeltaFilter, Encoder, Error, FileIndex, FileInfoDecoder, IndexDecoder,
    LzipDecoder, Lzma2Decoder, Lzma2Encoder, Lzma2Options, LzmaAction, LzmaOptions, LzmaProps,
    RawDecoder, RawEncoder, Sha256, Stream, ThreadedDecoder, ThreadedDecoderOptions,
    ThreadedEncoder, ThreadedOptions, XzOptions,
};

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<AloneDecoder>();
    assert_send::<AloneEncoder>();
    assert_send::<Archive>();
    assert_send::<AutoDecoder>();
    assert_send::<BranchConverter>();
    assert_send::<Crc64>();
    assert_send::<Decoder>();
    assert_send::<DeltaFilter>();
    assert_send::<Encoder>();
    assert_send::<FileIndex>();
    assert_send::<FileInfoDecoder>();
    assert_send::<IndexDecoder>();
    assert_send::<LzipDecoder>();
    assert_send::<Lzma2Decoder>();
    assert_send::<Lzma2Encoder>();
    assert_send::<RawDecoder>();
    assert_send::<RawEncoder>();
    assert_send::<Sha256>();
    assert_send::<ThreadedDecoder>();
    assert_send::<ThreadedEncoder>();
};

/// The `process` method of an encoder or a decoder.
type Process<C> = fn(&mut C, &[u8], &mut [u8], LzmaAction) -> Result<(usize, usize), Error>;

/// Returns `len` bytes that do not compress well, so that both threads get data to decode.
fn payload(len: usize) -> Vec<u8> {
    let mut value = 1_u32;
    (0..len)
        .map(|_| {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (value >> 16) as u8 & 0x3f
        })
        .collect()
}

/// Passes all of `input` through `coder` in small chunks and returns the output.
fn process_all<C>(coder: &mut C, process: Process<C>, input: &[u8], action: LzmaAction) -> Vec<u8> {
    let mut result = Vec::new();
    let mut output = [0_u8; 512];

    for mut chunk in input.chunks(7) {
        while !chunk.is_empty() {
            let (consumed, written) = process(coder, chunk, &mut output, action).unwrap();
            assert!(consumed != 0 || written != 0, "no progress");
            chunk = &chunk[consumed..];
            result.extend_from_slice(&output[..written]);
        }
    }

    result
}

/// Decodes the first half of `encoded` on this thread, then moves the decoder to another thread and
/// decodes the rest there.
fn decode_on_two_threads<D>(mut decoder: D, process: Process<D>, encoded: &[u8]) -> Vec<u8>
where
    D: Send + 'static,
{
    let (first, second) = encoded.split_at(encoded.len() / 2);
    let second = second.to_vec();

    let mut restored = process_all(&mut decoder, process, first, LzmaAction::Run);
    let rest =
        thread::spawn(move || process_all(&mut decoder, process, &second, LzmaAction::Finish))
            .join()
            .unwrap();
    restored.extend(rest);

    restored
}

/// Encodes most of `input` on this thread, then moves the encoder to another thread and encodes the
/// rest there. `input` must be long enough for the encoder to write output on this thread.
fn encode_on_two_threads<E>(mut encoder: E, process: Process<E>, input: &[u8]) -> Vec<u8>
where
    E: Send + 'static,
{
    let (first, second) = input.split_at(input.len() - 20_000);
    let second = second.to_vec();

    let mut encoded = process_all(&mut encoder, process, first, LzmaAction::Run);
    assert!(encoded.len() > 100);
    let rest = thread::spawn(move || {
        let mut encoded = process_all(&mut encoder, process, &second, LzmaAction::Run);
        let mut output = [0_u8; 512];
        loop {
            let (_, written) = process(&mut encoder, &[], &mut output, LzmaAction::Finish).unwrap();
            if written == 0 {
                return encoded;
            }
            encoded.extend_from_slice(&output[..written]);
        }
    })
    .join()
    .unwrap();
    encoded.extend(rest);

    encoded
}

#[test]
fn raw_encoder_and_decoder_can_change_threads() {
    let options = LzmaOptions::default().with_end_marker(EndMarkerMode::Enabled);
    let encoder = RawEncoder::new(options).unwrap();
    let props = LzmaProps::decode(&encoder.properties()).unwrap();
    let input = payload(300_000);
    let encoded = encode_on_two_threads(encoder, RawEncoder::process, &input);

    let decoder = RawDecoder::new(&props).unwrap();
    let restored = decode_on_two_threads(decoder, RawDecoder::process, &encoded);
    assert!(restored == input);
}

#[test]
fn lzma2_encoder_and_decoder_can_change_threads() {
    // Blocks make the encoder write output without 2 MiB of input.
    let options = Lzma2Options::default().with_block_size(100_000);
    let encoder = Lzma2Encoder::new(options).unwrap();
    let property = encoder.property();
    // SDK 9.20 and 16.04 ignore the block size.
    let input = payload(if cfg!(any(feature = "sdk-9-20", feature = "sdk-16-04")) {
        2_300_000
    } else {
        300_000
    });
    let encoded = encode_on_two_threads(encoder, Lzma2Encoder::process, &input);

    let decoder = Lzma2Decoder::new(property).unwrap();
    let restored = decode_on_two_threads(decoder, Lzma2Decoder::process, &encoded);
    assert!(restored == input);
}

#[test]
fn xz_encoder_and_decoder_can_change_threads() {
    let options = XzOptions::default().with_block_size(100_000);
    let encoder = Encoder::new(options).unwrap();
    let input = payload(300_000);
    let encoded = encode_on_two_threads(encoder, Encoder::process, &input);

    let decoder = Decoder::new().unwrap();
    let restored = decode_on_two_threads(decoder, Decoder::process, &encoded);
    assert!(restored == input);
}

#[test]
fn threaded_encoder_and_decoder_can_change_threads() {
    let options = XzOptions::default().with_block_size(50_000);
    let options = ThreadedOptions::new(options, NonZeroU32::new(3).unwrap());
    let mut encoder = Stream::new().threaded_encoder(options).unwrap();
    let input = payload(300_000);
    let (first, second) = input.split_at(120_000);

    let process = |encoder: &mut ThreadedEncoder, input: &[u8]| {
        process_all(encoder, ThreadedEncoder::process, input, LzmaAction::Run)
    };
    let mut encoded = process(&mut encoder, first);
    let second = second.to_vec();
    encoded.extend(
        thread::spawn(move || {
            let mut encoded = process(&mut encoder, &second);
            let mut output = [0_u8; 512];
            while !encoder.is_finished() {
                let (_, written) = encoder
                    .process(&[], &mut output, LzmaAction::Finish)
                    .unwrap();
                encoded.extend_from_slice(&output[..written]);
            }
            encoded
        })
        .join()
        .unwrap(),
    );

    let options = ThreadedDecoderOptions::new(DecoderOptions::new(), NonZeroU32::new(3).unwrap());
    let decoder = Stream::new().threaded_decoder(options).unwrap();
    let restored = decode_on_two_threads(decoder, ThreadedDecoder::process, &encoded);
    assert!(restored == input);
}

#[test]
fn alone_encoder_and_decoder_can_change_threads() {
    let encoder = AloneEncoder::new(LzmaOptions::default()).unwrap();
    let input = payload(300_000);
    let encoded = encode_on_two_threads(encoder, AloneEncoder::process, &input);

    let decoder = AloneDecoder::new().unwrap();
    let restored = decode_on_two_threads(decoder, AloneDecoder::process, &encoded);
    assert!(restored == input);

    let decoder = AutoDecoder::new().unwrap();
    let restored = decode_on_two_threads(decoder, AutoDecoder::process, &encoded);
    assert!(restored == input);
}
