//! State of encoders and decoders after a failed call.

use lzma_sdk::{
    AloneDecoder, AloneEncoder, Encoder, Error, Lzma2Encoder, Lzma2Options, LzmaAction,
    LzmaOptions, RawEncoder, XzOptions,
};

const PAYLOAD: &[u8] = b"a failed call must not change the stream";

/// Encodes `PAYLOAD` and reads the output in small pieces. With `refused_input` the encoder also gets
/// input that it must refuse, because the stream has already ended.
fn encode(
    mut process: impl FnMut(&[u8], &mut [u8], LzmaAction) -> Result<(usize, usize), Error>,
    refused_input: bool,
) -> Vec<u8> {
    let mut output = [0_u8; 7];
    let (_, mut written) = process(PAYLOAD, &mut output, LzmaAction::Finish).unwrap();
    let mut encoded = Vec::new();

    while written != 0 {
        encoded.extend_from_slice(&output[..written]);
        if refused_input {
            let result = process(b"extra", &mut output, LzmaAction::Finish);
            assert_eq!(result, Err(Error::Param));
        }
        (_, written) = process(&[], &mut output, LzmaAction::Finish).unwrap();
    }

    encoded
}

#[test]
fn refused_input_does_not_change_the_encoded_stream() {
    let [raw, raw_refused] = [false, true].map(|refused_input| {
        let mut encoder = RawEncoder::new(LzmaOptions::default());
        encode(|i, o, action| encoder.process(i, o, action), refused_input)
    });
    let [lzma2, lzma2_refused] = [false, true].map(|refused_input| {
        let mut encoder = Lzma2Encoder::new(Lzma2Options::default());
        encode(|i, o, action| encoder.process(i, o, action), refused_input)
    });
    let [xz, xz_refused] = [false, true].map(|refused_input| {
        let mut encoder = Encoder::new(XzOptions::default());
        encode(|i, o, action| encoder.process(i, o, action), refused_input)
    });
    let [alone, alone_refused] = [false, true].map(|refused_input| {
        let mut encoder = AloneEncoder::new(LzmaOptions::default());
        encode(|i, o, action| encoder.process(i, o, action), refused_input)
    });

    for (name, expected, encoded) in [
        ("raw LZMA", raw, raw_refused),
        ("LZMA2", lzma2, lzma2_refused),
        (".xz", xz, xz_refused),
        (".lzma", alone, alone_refused),
    ] {
        assert!(expected.len() > 7, "{name}: needs several calls");
        assert_eq!(encoded, expected, "{name}");
    }
}

#[test]
fn alone_decoder_keeps_the_error_of_a_bad_stream() {
    let mut encoder = AloneEncoder::new(LzmaOptions::default());
    let good = encode(|i, o, action| encoder.process(i, o, action), false);

    // The largest valid properties byte is (4 * 5 + 4) * 9 + 8 = 224, and the first byte after the
    // 13-byte header is always zero.
    for (name, position, value) in [("properties", 0, 225), ("first data byte", 13, 1)] {
        let mut bad = good.clone();
        bad[position] = value;

        for chunk_len in [bad.len(), 13, 1] {
            let context = format!("{name}, input by {chunk_len}");
            let mut decoder = AloneDecoder::new().unwrap();
            let mut output = [0_u8; 64];
            let mut total_in = 0;

            let error = bad
                .chunks(chunk_len)
                .find_map(
                    |chunk| match decoder.process(chunk, &mut output, LzmaAction::Run) {
                        Ok((consumed, written)) => {
                            assert_eq!((consumed, written), (chunk.len(), 0), "{context}");
                            total_in += consumed as u64;
                            None
                        }
                        Err(error) => Some(error),
                    },
                )
                .unwrap_or_else(|| panic!("{context}: no error"));
            assert_eq!(decoder.total_in(), total_in, "{context}");

            for action in [LzmaAction::Run, LzmaAction::Finish] {
                let result = decoder.process(&good, &mut output, action);
                assert_eq!(result, Err(error.clone()), "{context}");
            }
            assert_eq!(decoder.total_in(), total_in, "{context}");
            assert!(!decoder.is_finished(), "{context}");
        }
    }
}
