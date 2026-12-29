//! Flushes the encoders and changes their options in the middle of a stream.

use lzma_sdk::lzma::{
    Algorithm, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder, PosBits,
};
use lzma_sdk::{
    AloneDecoder, AloneEncoder, BranchFilter, Decoder, Encoder, Error, Filter, Lzma2Decoder,
    Lzma2Encoder, Lzma2Options, LzmaAction, LzmaOptions, LzmaOptionsBuilder, LzmaProps, RawDecoder,
    RawEncoder, XzOptions,
};

const FLUSHES: [LzmaAction; 3] = [
    LzmaAction::SyncFlush,
    LzmaAction::FullFlush,
    LzmaAction::FullBarrier,
];

enum AnyEncoder {
    Lzma2(Box<Lzma2Encoder>),
    Xz(Box<Encoder>),
}

impl AnyEncoder {
    fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize), Error> {
        match self {
            Self::Lzma2(encoder) => encoder.process(input, output, action),
            Self::Xz(encoder) => encoder.process(input, output, action),
        }
    }

    fn is_flushed(&self) -> bool {
        match self {
            Self::Lzma2(encoder) => encoder.is_flushed(),
            Self::Xz(encoder) => encoder.is_flushed(),
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Lzma2(encoder) => encoder.is_finished(),
            Self::Xz(encoder) => encoder.is_finished(),
        }
    }

    fn update(&mut self, options: Lzma2Options, filters: &[Filter]) -> Result<(), Error> {
        match self {
            Self::Lzma2(encoder) => encoder.update_options(options),
            Self::Xz(encoder) => encoder.update_filters(options, filters),
        }
    }
}

enum AnyDecoder {
    Lzma2(Box<Lzma2Decoder>),
    Xz(Box<Decoder>),
}

/// An encoder with a decoder that gets its output at once.
struct Pair {
    encoder: AnyEncoder,
    decoder: AnyDecoder,
    input: Vec<u8>,
    encoded: Vec<u8>,
    decoded: Vec<u8>,
}

impl Pair {
    fn lzma2(options: &Lzma2Options, filters: &[Filter]) -> Self {
        let encoder = Lzma2Encoder::with_filters(options.clone(), filters).unwrap();
        let decoder = Lzma2Decoder::with_filters(encoder.property(), filters).unwrap();
        Self::new(
            AnyEncoder::Lzma2(Box::new(encoder)),
            AnyDecoder::Lzma2(Box::new(decoder)),
        )
    }

    fn xz(options: &Lzma2Options, filters: &[Filter]) -> Self {
        let options = XzOptions::default()
            .with_lzma2_options(options.clone())
            .with_filters(filters);
        Self::new(
            AnyEncoder::Xz(Box::new(Encoder::new(options).unwrap())),
            AnyDecoder::Xz(Box::new(Decoder::new().unwrap())),
        )
    }

    fn new(encoder: AnyEncoder, decoder: AnyDecoder) -> Self {
        Self {
            encoder,
            decoder,
            input: Vec::new(),
            encoded: Vec::new(),
            decoded: Vec::new(),
        }
    }

    /// Repeats the call until `action` is complete and returns the number of bytes written.
    fn write(&mut self, data: &[u8], action: LzmaAction, output_len: usize) -> usize {
        let start = self.encoded.len();
        let mut output = vec![0_u8; output_len];
        let mut rest = data;
        loop {
            let (consumed, written) = self.encoder.process(rest, &mut output, action).unwrap();
            rest = &rest[consumed..];
            self.encoded.extend_from_slice(&output[..written]);
            let is_complete = match action {
                LzmaAction::Run => rest.is_empty(),
                LzmaAction::Finish => self.encoder.is_finished(),
                _ => self.encoder.is_flushed(),
            };
            if is_complete {
                break;
            }
            assert!(consumed != 0 || written != 0, "no progress and no error");
        }
        assert!(rest.is_empty());

        self.input.extend_from_slice(data);
        self.decode(start);
        self.encoded.len() - start
    }

    /// Like [`Self::write`], but also checks that all input can be decoded now.
    fn flush(&mut self, data: &[u8], action: LzmaAction, context: &str) -> usize {
        let written = self.write(data, action, 1 << 12);
        self.assert_decoded(context);
        written
    }

    fn assert_decoded(&self, context: &str) {
        assert!(
            self.decoded == self.input,
            "{context}: {} of {} bytes",
            self.decoded.len(),
            self.input.len()
        );
    }

    /// Decodes the output from position `start` on.
    fn decode(&mut self, start: usize) {
        let mut rest = &self.encoded[start..];
        let mut output = vec![0_u8; 1 << 16];
        loop {
            let result = match &mut self.decoder {
                AnyDecoder::Lzma2(decoder) => decoder.process(rest, &mut output, LzmaAction::Run),
                AnyDecoder::Xz(decoder) => decoder.process(rest, &mut output, LzmaAction::Run),
            };
            let (consumed, written) = result.unwrap();
            rest = &rest[consumed..];
            self.decoded.extend_from_slice(&output[..written]);
            if consumed == 0 && written == 0 {
                break;
            }
        }
        assert!(rest.is_empty());
    }
}

struct Random(u32);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize % limit
    }

    fn bytes(&mut self, len: usize, limit: usize) -> Vec<u8> {
        (0..len).map(|_| self.below(limit) as u8).collect()
    }

    /// Returns new bytes and copies of parts of `old`.
    fn mixture(&mut self, old: &[u8], len: usize) -> Vec<u8> {
        let mut data = Vec::new();
        while data.len() < len {
            let count = 1 + self.below(300);
            match self.below(4) {
                0 => data.extend(self.bytes(count, 256)),
                1 => data.extend(self.bytes(count, 2)),
                _ if old.len() > count => {
                    let start = self.below(old.len() - count);
                    data.extend_from_slice(&old[start..start + count]);
                }
                _ => data.resize(data.len() + count, 0),
            }
        }
        data.truncate(len);
        data
    }
}

fn small_dict() -> LzmaOptionsBuilder {
    LzmaOptions::builder().dict_size(1 << 12).unwrap()
}

fn lzma2(options: LzmaOptionsBuilder) -> Lzma2Options {
    Lzma2Options::default().with_lzma_options(options.build())
}

fn with_lc_lp_pb(options: LzmaOptionsBuilder, lc: u32, lp: u32, pb: u32) -> Lzma2Options {
    let options = options
        .literal_context_bits(LiteralContextBits::new(lc).unwrap())
        .literal_pos_bits(LiteralPosBits::new(lp).unwrap())
        .pos_bits(PosBits::new(pb).unwrap());
    lzma2(options)
}

/// Returns options for every match finder in both modes.
fn all_finders(dict_size: u32, fast_bytes: u32) -> Vec<Lzma2Options> {
    let finders = [
        MatchFinder::HashChain4,
        MatchFinder::BinaryTree2,
        MatchFinder::BinaryTree3,
        MatchFinder::BinaryTree4,
    ];
    let mut options = Vec::new();
    for algorithm in [Algorithm::Fast, Algorithm::Normal] {
        for finder in finders {
            options.push(lzma2(
                LzmaOptions::builder()
                    .dict_size(dict_size)
                    .unwrap()
                    .fast_bytes(FastBytes::new(fast_bytes).unwrap())
                    .algorithm(algorithm)
                    .match_finder(finder),
            ));
        }
    }
    options
}

#[test]
fn input_of_any_size_can_be_decoded_after_a_flush() {
    let sizes = [0, 1, 2, 3, 272, 273, 274, 300, 1, 1, 0, 0, 5, 300];
    for fast_bytes in [5, 273] {
        for options in all_finders(1 << 12, fast_bytes) {
            for mut pair in [Pair::lzma2(&options, &[]), Pair::xz(&options, &[])] {
                let mut random = Random(1);
                for size in sizes {
                    let data = random.mixture(&pair.input, size);
                    let context = format!("{size} bytes, {options:?}");
                    let written = pair.flush(&data, LzmaAction::SyncFlush, &context);
                    if size == 0 && !pair.input.is_empty() {
                        assert_eq!(written, 0, "{context}");
                    }
                }
                pair.write(&[], LzmaAction::Finish, 100);
                pair.assert_decoded("the end");
            }
        }
    }
}

#[test]
fn matches_stay_right_over_many_flushes() {
    for (dict_size, fast_bytes) in [(1 << 12, 32), (5000, 273), (1 << 16, 64)] {
        for (seed, options) in (1..).zip(all_finders(dict_size, fast_bytes)) {
            let mut random = Random(seed);
            let mut pair = Pair::lzma2(&options, &[]);
            for _ in 0..80 {
                let len = random.below(400);
                let data = random.mixture(&pair.input, len);
                let context = format!("seed {seed}, {options:?}");
                if random.below(4) == 0 {
                    pair.write(&data, LzmaAction::Run, 1 << 12);
                } else {
                    pair.flush(&data, LzmaAction::SyncFlush, &context);
                }
            }
            pair.write(&[], LzmaAction::Finish, 1 << 12);
            pair.assert_decoded("the end");
        }
    }
}

#[test]
fn matches_reach_over_a_flush() {
    let part = Random(1).bytes(3000, 256);
    for dict_size in [1 << 12, 1 << 16] {
        for options in all_finders(dict_size, 32) {
            let mut pair = Pair::lzma2(&options, &[]);
            for _ in 0..30 {
                for piece in part.chunks(500) {
                    pair.flush(piece, LzmaAction::SyncFlush, "repeated data");
                }
            }
            // The first part does not compress. Each later piece of 500 bytes takes about 40 bytes: a
            // match, the header and the literals at the end where the finder does not look.
            assert!(
                pair.encoded.len() < part.len() + 29 * 6 * 60,
                "{} bytes, {options:?}",
                pair.encoded.len()
            );
        }
    }
}

#[test]
fn a_flush_works_when_the_match_finder_buffer_is_full() {
    // The buffer holds a few megabytes. Only small pieces with a flush after each one fill it up to
    // the end, so that the data has to move before the next piece fits.
    let options = lzma2(
        small_dict()
            .algorithm(Algorithm::Fast)
            .match_finder(MatchFinder::HashChain4),
    );
    let data = Random(1).bytes(3000, 256).repeat(1334);
    let (start, rest) = data.split_at(3_000_000);
    let mut pair = Pair::lzma2(&options, &[]);
    pair.write(start, LzmaAction::Run, 1 << 12);
    for piece in rest.chunks(200) {
        pair.write(piece, LzmaAction::SyncFlush, 1 << 12);
    }
    pair.assert_decoded("a full buffer");
}

#[test]
fn flushes_around_the_largest_chunk_work() {
    const CHUNK: usize = 1 << 21;
    let options = lzma2(
        small_dict()
            .algorithm(Algorithm::Fast)
            .match_finder(MatchFinder::HashChain4),
    );
    for len in [CHUNK - 4096, CHUNK, CHUNK + 547, CHUNK + 549] {
        let mut pair = Pair::lzma2(&options, &[]);
        pair.flush(&vec![0; len], LzmaAction::SyncFlush, "zeros");
        pair.flush(b"end", LzmaAction::SyncFlush, "the rest");
        assert_eq!(pair.input.len(), len + 3);
    }

    // Chunks without compression.
    let noise = Random(1).bytes(1 << 17, 256);
    for len in [(1 << 16) - 1, 1 << 16, (1 << 16) + 1, 1 << 17] {
        let mut pair = Pair::xz(&options, &[]);
        for _ in 0..2 {
            pair.flush(&noise[..len], LzmaAction::SyncFlush, "noise");
        }
    }
}

#[test]
fn a_chunk_can_be_coded_without_a_flush_between_two_flushes() {
    // More than the largest chunk takes, so `Run` has to code one.
    const RUN_LEN: usize = (1 << 21) + 20_000;
    let part = Random(1).bytes(3000, 256);
    let data: Vec<u8> = part.iter().copied().cycle().take(RUN_LEN).collect();
    for (algorithm, finder) in [
        (Algorithm::Fast, MatchFinder::HashChain4),
        (Algorithm::Normal, MatchFinder::BinaryTree4),
    ] {
        let options = lzma2(small_dict().algorithm(algorithm).match_finder(finder));
        for create in [Pair::lzma2, Pair::xz] {
            let context = format!("{options:?}");
            let mut pair = create(&options, &[]);
            pair.flush(&data[..1000], LzmaAction::SyncFlush, &context);
            let written = pair.write(&data, LzmaAction::Run, 1 << 12);
            assert_ne!(written, 0, "{context}");
            pair.flush(&part, LzmaAction::SyncFlush, &context);
            pair.write(&[], LzmaAction::Finish, 1 << 12);
            pair.assert_decoded("the end");
        }
    }
}

#[test]
fn flushes_work_with_blocks_inside_lzma2_data() {
    for options in all_finders(1 << 12, 32) {
        let options = options.with_block_size(1000);
        let mut random = Random(3);
        let mut pair = Pair::lzma2(&options, &[]);
        for size in [999, 1, 1000, 1001, 998, 1, 2000, 300, 700, 0, 5] {
            let data = random.mixture(&pair.input, size);
            pair.flush(&data, LzmaAction::SyncFlush, &format!("{options:?}"));
        }
        pair.write(&[], LzmaAction::Finish, 100);
        pair.assert_decoded("the end");
    }
}

#[test]
fn a_block_can_end_right_after_a_sync_flush() {
    let (sync, full) = (LzmaAction::SyncFlush, LzmaAction::FullFlush);
    for options in all_finders(1 << 12, 32) {
        let mut random = Random(4);
        let mut pair = Pair::xz(&options, &[]);
        for next in [full, sync] {
            for (size, action) in [(700, sync), (0, full), (700, next)] {
                let data = random.mixture(&pair.input, size);
                pair.flush(&data, action, &format!("{action:?}, {options:?}"));
            }
        }
        pair.write(&[], LzmaAction::Finish, 100);
        pair.assert_decoded("the end");
    }
}

#[test]
fn a_sync_flush_at_the_end_of_a_full_block_costs_nothing() {
    let mut random = Random(1);
    let mut data = Vec::new();
    for _ in 0..2 {
        let noise = random.bytes(800, 256);
        data.extend_from_slice(&noise);
        // Many short matches start in the last bytes of the block.
        for piece in noise.chunks(20).step_by(4) {
            data.extend_from_slice(piece);
        }
    }
    for options in all_finders(1 << 12, 273) {
        let create_xz = || {
            let options = XzOptions::default()
                .with_lzma2_options(options.clone())
                .with_block_size(1000);
            Pair::new(
                AnyEncoder::Xz(Box::new(Encoder::new(options).unwrap())),
                AnyDecoder::Xz(Box::new(Decoder::new().unwrap())),
            )
        };
        let create_lzma2 = || Pair::lzma2(&options.clone().with_block_size(1000), &[]);
        let run = |mut pair: Pair, action| {
            for block in data.chunks(1000) {
                pair.write(block, action, 1 << 12);
            }
            pair.write(&[], LzmaAction::Finish, 1 << 12);
            pair.assert_decoded("the end");
            pair.encoded
        };

        let sync = LzmaAction::SyncFlush;
        assert!(run(create_xz(), sync) == run(create_xz(), LzmaAction::Run));
        // SDK 9.20 and 16.04 do not split LZMA2 data into blocks.
        if cfg!(not(any(feature = "sdk-9-20", feature = "sdk-16-04"))) {
            assert!(run(create_lzma2(), sync) == run(create_lzma2(), LzmaAction::Run));
        }
    }
}

#[test]
fn the_output_does_not_depend_on_the_buffer_sizes() {
    let delta = [Filter::Delta { distance: 3 }];
    let data = Random(5).mixture(&[], 2000);
    for create in [Pair::lzma2, Pair::xz] {
        let run = |output_len| {
            let mut pair = create(&lzma2(small_dict()), &delta);
            for piece in data.chunks(301) {
                pair.write(piece, LzmaAction::SyncFlush, output_len);
                pair.assert_decoded("a flush");
            }
            pair.write(&[], LzmaAction::Finish, output_len);
            pair.encoded
        };
        let expected = run(1 << 16);
        for output_len in [1, 7, 100] {
            assert!(run(output_len) == expected, "output by {output_len}");
        }
    }
}

#[test]
fn a_flush_is_complete_when_the_output_is_filled_exactly() {
    let data = Random(1).bytes(100, 256);
    for create in [Pair::lzma2, Pair::xz] {
        let size = create(&lzma2(small_dict()), &[]).write(&data, LzmaAction::SyncFlush, 1000);

        let mut encoder = create(&lzma2(small_dict()), &[]).encoder;
        let mut output = vec![0_u8; size];
        let result = encoder.process(&data, &mut output[1..], LzmaAction::SyncFlush);
        assert_eq!(result, Ok((100, size - 1)));
        assert!(!encoder.is_flushed());
        let result = encoder.process(&[], &mut output[..1], LzmaAction::SyncFlush);
        assert_eq!(result, Ok((0, 1)));
        assert!(encoder.is_flushed());

        encoder.process(&[], &mut [], LzmaAction::Run).unwrap();
        assert!(encoder.is_flushed());
        encoder.process(b"x", &mut [], LzmaAction::Run).unwrap();
        assert!(!encoder.is_flushed());
    }
}

#[test]
fn a_flush_with_nothing_to_write_does_not_change_the_stream() {
    let data = Random(1).mixture(&[], 1000);
    for (create, flushes) in [
        (Pair::lzma2 as fn(&_, &_) -> Pair, &FLUSHES[..1]),
        (Pair::xz, &FLUSHES[..]),
    ] {
        let mut plain = create(&lzma2(small_dict()), &[]);
        plain.write(&data, LzmaAction::Finish, 1000);

        let mut flushed = create(&lzma2(small_dict()), &[]);
        // The header of an `.xz` stream does not belong to the flush.
        flushed.write(&[], LzmaAction::Run, 1000);
        for &flush in flushes {
            assert_eq!(flushed.write(&[], flush, 1000), 0);
            // There is nothing to write, so this needs no room.
            assert_eq!(flushed.write(&[], flush, 0), 0);
        }
        flushed.write(&data, LzmaAction::Finish, 1000);
        assert!(flushed.encoded == plain.encoded);
    }
}

#[test]
fn an_incomplete_flush_accepts_only_the_same_call() {
    let data = Random(1).bytes(100, 256);
    for (create, flushes) in [
        (Pair::lzma2 as fn(&_, &_) -> Pair, &FLUSHES[..1]),
        (Pair::xz, &FLUSHES[..]),
    ] {
        for &flush in flushes {
            let options = lzma2(small_dict());
            let mut pair = create(&options, &[]);
            let expected = create(&options, &[]).write(&data, flush, 1000);
            let encoder = &mut pair.encoder;

            assert_eq!(encoder.process(&data, &mut [], flush), Ok((100, 0)));
            assert_eq!(
                encoder.process(&[], &mut [], flush),
                Err(Error::OutputEof),
                "{flush:?}"
            );
            let mut output = [0_u8; 1000];
            for other in [LzmaAction::Run, LzmaAction::Finish]
                .into_iter()
                .chain(FLUSHES)
                .filter(|other| *other != flush)
            {
                let result = encoder.process(&[], &mut output, other);
                assert_eq!(result, Err(Error::Param), "{flush:?}, {other:?}");
            }
            let result = encoder.process(b"more", &mut output, flush);
            assert_eq!(result, Err(Error::Param));
            assert_eq!(encoder.update(options, &[]), Err(Error::Param));

            let result = encoder.process(&[], &mut output, flush);
            assert_eq!(result, Ok((0, expected)), "{flush:?}");
            assert!(encoder.is_flushed());
        }
    }
}

#[test]
fn a_flush_without_room_has_started() {
    for create in [Pair::lzma2, Pair::xz] {
        let mut pair = create(&lzma2(small_dict()), &[]);
        pair.write(b"abc", LzmaAction::Run, 100);

        let flush = LzmaAction::SyncFlush;
        let result = pair.encoder.process(&[], &mut [], flush);
        assert_eq!(result, Err(Error::OutputEof));
        let result = pair
            .encoder
            .process(b"more", &mut [0; 100], LzmaAction::Run);
        assert_eq!(result, Err(Error::Param));

        pair.flush(&[], flush, "the same action");
        pair.write(b"more", LzmaAction::Finish, 100);
        pair.assert_decoded("the end");
    }
}

#[test]
fn nothing_can_be_flushed_after_the_end() {
    for create in [Pair::lzma2, Pair::xz] {
        let mut pair = create(&lzma2(small_dict()), &[]);
        pair.encoder
            .process(b"abc", &mut [], LzmaAction::Finish)
            .unwrap();
        let mut output = [0_u8; 100];
        for _ in 0..2 {
            let result = pair
                .encoder
                .process(&[], &mut output, LzmaAction::SyncFlush);
            assert_eq!(result, Err(Error::Param));
            let result = pair.encoder.update(lzma2(small_dict()), &[]);
            assert_eq!(result, Err(Error::Param));
            pair.write(&[], LzmaAction::Finish, 100);
        }
        assert!(!pair.encoder.is_flushed());
        assert_eq!(pair.decoded, b"abc");
    }
}

#[test]
fn unsupported_flushes_take_no_input_and_do_not_break_the_encoder() {
    type Process<'a> =
        Box<dyn FnMut(&[u8], &mut [u8], LzmaAction) -> Result<(usize, usize), Error> + 'a>;

    let options = lzma2(small_dict());
    let x86 = [Filter::from(BranchFilter::X86)];
    let create = || -> [(Process, &[LzmaAction]); 6] {
        let xz = XzOptions::default().with_lzma2_options(options.clone());
        let sized = xz
            .clone()
            .with_block_size(1000)
            .with_force_write_sizes_in_header(true);
        let mut raw = RawEncoder::new(small_dict().build()).unwrap();
        let mut alone = AloneEncoder::new(small_dict().build()).unwrap();
        let mut plain = Lzma2Encoder::new(options.clone()).unwrap();
        let mut filtered = Lzma2Encoder::with_filters(options.clone(), &x86).unwrap();
        let mut filtered_xz = Encoder::new(xz.with_filters(&x86)).unwrap();
        let mut sized_xz = Encoder::new(sized).unwrap();
        [
            (Box::new(move |i, o, a| raw.process(i, o, a)), &FLUSHES),
            (Box::new(move |i, o, a| alone.process(i, o, a)), &FLUSHES),
            (
                Box::new(move |i, o, a| plain.process(i, o, a)),
                &FLUSHES[1..],
            ),
            (Box::new(move |i, o, a| filtered.process(i, o, a)), &FLUSHES),
            (
                Box::new(move |i, o, a| filtered_xz.process(i, o, a)),
                &FLUSHES[..1],
            ),
            (
                Box::new(move |i, o, a| sized_xz.process(i, o, a)),
                &FLUSHES[..1],
            ),
        ]
    };

    for ((mut expected, _), (mut process, flushes)) in create().into_iter().zip(create()) {
        let mut expected_output = [0_u8; 200];
        let expected_result = expected(b"abcdef", &mut expected_output, LzmaAction::Finish);

        let mut output = [0_u8; 200];
        for &flush in flushes {
            let result = process(b"abc", &mut output, flush);
            assert!(matches!(result, Err(Error::UnsupportedFeature(_))));
        }
        let result = process(b"abcdef", &mut output, LzmaAction::Finish);
        assert_eq!(result, expected_result);
        assert_eq!(output, expected_output);
    }
}

#[test]
fn decoders_refuse_the_flushing_actions() {
    let mut raw = RawEncoder::new(small_dict().build()).unwrap();
    let props = LzmaProps::decode(&raw.properties()).unwrap();
    let mut encoded_raw = [0_u8; 100];
    raw.process(b"abc", &mut encoded_raw, LzmaAction::Finish)
        .unwrap();
    let mut alone = AloneEncoder::new(small_dict().build()).unwrap();
    let mut encoded_alone = [0_u8; 100];
    alone
        .process(b"abc", &mut encoded_alone, LzmaAction::Finish)
        .unwrap();
    let mut lzma2_pair = Pair::lzma2(&lzma2(small_dict()), &[]);
    lzma2_pair.write(b"abc", LzmaAction::Finish, 100);
    let mut xz_pair = Pair::xz(&lzma2(small_dict()), &[]);
    xz_pair.write(b"abc", LzmaAction::Finish, 100);

    let mut raw = RawDecoder::new(&props).unwrap();
    let mut alone = AloneDecoder::new().unwrap();
    let AnyEncoder::Lzma2(encoder) = &lzma2_pair.encoder else {
        unreachable!()
    };
    let mut lzma2 = Lzma2Decoder::new(encoder.property()).unwrap();
    let mut xz = Decoder::new().unwrap();
    let mut output = [0_u8; 3];
    for action in FLUSHES.into_iter().chain([LzmaAction::Run]) {
        for result in [
            raw.process(&encoded_raw, &mut output, action),
            alone.process(&encoded_alone, &mut output, action),
            lzma2.process(&lzma2_pair.encoded, &mut output, action),
            xz.process(&xz_pair.encoded, &mut output, action),
        ] {
            if action == LzmaAction::Run {
                assert_eq!(result.unwrap().1, 3);
                assert_eq!(&output, b"abc");
            } else {
                assert_eq!(result, Err(Error::Param));
            }
        }
    }
}

#[test]
fn lc_lp_and_pb_can_change_after_a_sync_flush() {
    let values = [
        (3, 0, 2),
        (0, 4, 0),
        (4, 0, 4),
        (0, 0, 0),
        (0, 0, 2),
        (3, 0, 2),
    ];
    for create in [Pair::lzma2, Pair::xz] {
        for algorithm in [Algorithm::Fast, Algorithm::Normal] {
            for flushed_len in [0, 1, 700] {
                let builder = || small_dict().algorithm(algorithm);
                let mut random = Random(7);
                let mut pair = create(&with_lc_lp_pb(builder(), 1, 1, 1), &[]);
                for (lc, lp, pb) in values {
                    let context = format!("lc {lc}, lp {lp}, pb {pb}, {flushed_len} bytes");
                    let data = random.mixture(&pair.input, flushed_len);
                    pair.flush(&data, LzmaAction::SyncFlush, &context);
                    pair.encoder
                        .update(with_lc_lp_pb(builder(), lc, lp, pb), &[])
                        .unwrap();

                    let start = pair.encoded.len();
                    let data = random.bytes(500, 4);
                    pair.flush(&data, LzmaAction::SyncFlush, &context);
                    if matches!(pair.encoder, AnyEncoder::Lzma2(_)) && start != 0 {
                        // The state is reset and the properties are set, but the dictionary stays.
                        assert_eq!(pair.encoded[start] >> 5, 6, "{context}");
                        let props = ((pb * 5 + lp) * 9 + lc) as u8;
                        assert_eq!(pair.encoded[start + 5], props, "{context}");
                    }
                }
                pair.write(&[], LzmaAction::Finish, 100);
                pair.assert_decoded("the end");
            }
        }
    }
}

#[test]
fn the_same_options_do_not_reset_the_state() {
    let options = lzma2(small_dict());
    for create in [Pair::lzma2, Pair::xz] {
        let run = |has_update: bool| {
            let mut pair = create(&options, &[]);
            pair.write(&[b'a'; 300], LzmaAction::SyncFlush, 100);
            if has_update {
                pair.encoder.update(options.clone(), &[]).unwrap();
            }
            pair.write(&[b'a'; 300], LzmaAction::Finish, 100);
            pair.encoded
        };
        assert_eq!(run(true), run(false));
    }
}

#[test]
fn an_update_is_compared_with_the_options_of_the_last_one() {
    let first = lzma2(small_dict());
    let larger_dict = || LzmaOptions::builder().dict_size(1 << 16).unwrap();
    let delta = [Filter::Delta { distance: 4 }];
    let data = Random(1).mixture(&[], 700);

    let mut pair = Pair::xz(&first, &[]);
    pair.encoder.update(lzma2(larger_dict()), &delta).unwrap();
    pair.flush(&data, LzmaAction::SyncFlush, "larger dictionary");
    for filters in [&[][..], &delta] {
        let result = pair.encoder.update(first.clone(), filters);
        assert!(matches!(result, Err(Error::InvalidOption { .. })));
    }
    pair.encoder
        .update(with_lc_lp_pb(larger_dict(), 0, 0, 0), &delta)
        .unwrap();
    pair.flush(&data, LzmaAction::FullFlush, "other lc");

    pair.encoder.update(first.clone(), &[]).unwrap();
    let start = pair.encoded.len();
    pair.flush(&data, LzmaAction::FullFlush, "the first options");

    let mut fresh = Pair::xz(&first, &[]);
    let header_size = fresh.write(&[], LzmaAction::Run, 100);
    fresh.write(&data, LzmaAction::FullFlush, 1000);
    assert!(pair.encoded[start..] == fresh.encoded[header_size..]);

    pair.write(&[], LzmaAction::Finish, 100);
    pair.assert_decoded("the end");
}

#[test]
fn a_refused_update_does_not_change_the_encoder() {
    let options = lzma2(small_dict());
    let delta = [Filter::Delta { distance: 1 }];
    let other_dict = lzma2(LzmaOptions::builder().dict_size(1 << 13).unwrap());
    let bad_lc_lp = with_lc_lp_pb(small_dict(), 4, 1, 0);
    let good = with_lc_lp_pb(small_dict(), 0, 0, 0);
    let data = Random(1).mixture(&[], 600);

    for create in [Pair::lzma2, Pair::xz] {
        let mut expected = create(&options, &[]);
        let mut pair = create(&options, &[]);
        for piece in data.chunks(200) {
            expected.write(piece, LzmaAction::Run, 1000);
            pair.write(piece, LzmaAction::Run, 1000);
            // There is input that is not flushed.
            assert_eq!(pair.encoder.update(good.clone(), &[]), Err(Error::Param));

            expected.write(&[], LzmaAction::SyncFlush, 1000);
            pair.write(&[], LzmaAction::SyncFlush, 1000);
            let encoder = &mut pair.encoder;
            let result = encoder.update(other_dict.clone(), &[]);
            assert!(matches!(result, Err(Error::InvalidOption { .. })));
            assert_eq!(encoder.update(bad_lc_lp.clone(), &[]), Err(Error::Param));
            if matches!(encoder, AnyEncoder::Xz(_)) {
                let result = encoder.update(good.clone(), &delta);
                assert!(matches!(result, Err(Error::InvalidOption { .. })));
            }
        }
        expected.write(&[], LzmaAction::Finish, 1000);
        pair.write(&[], LzmaAction::Finish, 1000);
        assert!(pair.encoded == expected.encoded);
    }
}
