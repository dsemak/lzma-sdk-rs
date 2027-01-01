//! Options and a decoder for the tests of the `LZMA2` encoder and its chunk coder.

use crate::lzma::{Algorithm, MatchFinder};
use crate::testing::run_stream;
use crate::{Lzma2Decoder, Lzma2Encoder, Lzma2Options, LzmaOptions};

pub(super) fn decode(encoded: &[u8], options: &Lzma2Options) -> Vec<u8> {
    let property = Lzma2Encoder::new(options.clone()).unwrap().property();
    let mut decoder = Lzma2Decoder::new(property).unwrap();
    run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
        let result = decoder.process(input, output, action);
        (result, decoder.is_finished())
    })
}

pub(super) fn fast_options() -> Lzma2Options {
    let lzma = LzmaOptions::builder()
        .algorithm(Algorithm::Fast)
        .match_finder(MatchFinder::HashChain4)
        .dict_size(1 << 22)
        .unwrap()
        .build();
    Lzma2Options::default().with_lzma_options(lzma)
}

pub(super) fn normal_options(dict_size: u32) -> Lzma2Options {
    let lzma = LzmaOptions::default().with_dict_size(dict_size).unwrap();
    Lzma2Options::default().with_lzma_options(lzma)
}
