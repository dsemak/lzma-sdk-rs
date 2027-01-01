//! Streaming raw `LZMA` encoder.

use std::fmt;

use crate::alloc;
use crate::chain::FilterCoder;
use crate::encode::{
    encoder_memory, max_queued_input, Chunk, ChunkCoder, ChunkEncoder, LzmaEnc, LOOKAHEAD,
};
use crate::error::{Error, Result};
use crate::{fmt_coder, Filter};

use super::{Action, LzmaOptions, LZMA_PROPS_SIZE};

/// Largest number of input bytes that one step may read.
///
/// `LzmaEnc_CodeOneBlock` returns when it has coded 128 KiB (32 KiB with SDK 9.20) and the match finder
/// is not ahead. Before that the optimizer may look at `kNumOpts` positions, which is 4096 up to SDK
/// 16.04 and 2048 later, and at one more match of up to 273 bytes. In the fast mode the match finder
/// is ahead by one match at most, because `build.rs` makes the function return in a longer run too.
const MAX_STEP_INPUT: usize = (1 << 17) + 4096 + 273 + LOOKAHEAD;

/// Returns the most memory that [`Encoder`] uses with `props`.
pub(super) fn memory_usage(mut props: lzma_sdk_c_sys::CLzmaEncProps) -> u64 {
    // SAFETY: `props` is a valid props struct.
    unsafe { lzma_sdk_c_sys::LzmaEncProps_Normalize(&mut props) };
    encoder_memory(&props, 0) + max_queued_input(MAX_STEP_INPUT as u64)
}

struct StepCoder {
    /// Number of input bytes coded so far.
    processed: u64,
}

impl StepCoder {
    fn new(enc: &LzmaEnc) -> Result<Self> {
        // SAFETY: The encoder has its properties, and its streams live as long as it does.
        enc.check(unsafe {
            lzma_sdk_c_sys::LzmaEncStep_Prepare(
                enc.handle(),
                enc.out_stream(),
                enc.in_stream(),
                alloc(),
                alloc(),
            )
        })?;
        Ok(Self { processed: 0 })
    }
}

impl ChunkCoder for StepCoder {
    const MAX_INPUT: usize = MAX_STEP_INPUT;

    fn check_flush(&self, _enc: &LzmaEnc, _action: Action) -> Result<()> {
        Err(Error::UnsupportedFeature(
            "LZMA streams cannot be flushed".into(),
        ))
    }

    fn code(&mut self, enc: &mut LzmaEnc, _available: usize) -> Result<Chunk> {
        let mut finished = 0;
        let mut processed = 0;
        // SAFETY: `StepCoder::new` has started the stream, and both out-parameters are live.
        enc.check(unsafe {
            lzma_sdk_c_sys::LzmaEncStep_Code(enc.handle(), &mut finished, &mut processed)
        })?;

        // One step codes less than `MAX_STEP_INPUT` bytes.
        let coded = (processed - self.processed) as usize;
        self.processed = processed;
        Ok(Chunk {
            coded,
            is_last: finished != 0,
        })
    }
}

/// Streaming raw `LZMA` encoder.
///
/// It writes output while input arrives. Its memory use depends on the options, mostly on the
/// dictionary size, but not on the size of the input.
pub struct Encoder {
    inner: ChunkEncoder<StepCoder>,
    props: [u8; LZMA_PROPS_SIZE],
}

impl Encoder {
    /// Creates a raw `LZMA` encoder and allocates its memory.
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use for the encoder. Thread options do not change the output,
    ///   because the SDK is built in single-thread mode.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK
    /// version does not have an option, [`Error::Param`](crate::Error::Param) if the SDK does not accept
    /// the options, or [`Error::Mem`](crate::Error::Mem) if there is not enough memory.
    pub fn new(options: LzmaOptions) -> Result<Self> {
        Self::with_filters(options, &[])
    }

    /// Creates a raw `LZMA` encoder that passes the input through `filters` first.
    ///
    /// Without an end marker a decoder needs the size of the data, see
    /// [`RawDecoder::with_filters`](crate::RawDecoder::with_filters).
    ///
    /// # Arguments
    ///
    /// * `options` - The options as for [`Self::new`].
    /// * `filters` - Up to three filters in the order in which they are applied.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`](crate::Error::InvalidOption) if
    /// there are more than three filters or a filter has an option that is not valid, or
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version does
    /// not have a filter.
    pub fn with_filters(options: LzmaOptions, filters: &[Filter]) -> Result<Self> {
        let filters = FilterCoder::encoder(filters)?;
        let mut enc = LzmaEnc::new(&options.to_raw_encoder_props()?, filters)?;
        enc.reserve_input(MAX_STEP_INPUT as u64)?;
        let props = enc.properties()?;
        let coder = StepCoder::new(&enc)?;
        Ok(Self {
            inner: ChunkEncoder::new(enc, coder),
            props,
        })
    }

    /// Creates an encoder that writes the bytes returned by `header` before the encoded data.
    ///
    /// `header` gets the five-byte properties.
    pub(crate) fn with_header<const N: usize>(
        options: LzmaOptions,
        header: impl FnOnce([u8; LZMA_PROPS_SIZE]) -> [u8; N],
    ) -> Result<Self> {
        let mut encoder = Self::new(options)?;
        encoder.inner.push_header(&header(encoder.props))?;
        Ok(encoder)
    }

    /// Processes the next chunk of input and writes encoded bytes into `output`.
    ///
    /// The encoder collects input until it has enough for the next chunk, so a call may write nothing.
    /// A call may also use only a part of the input, or none of it if `output` is full: repeat the
    /// call with the rest. The encoded bytes do not depend on how the input is split.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`. After that a call without input returns `Ok((0, 0))`.
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Param`](crate::Error::Param) if input is supplied after
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) has taken all input, and
    /// [`Error::OutputEof`](crate::Error::OutputEof) if a call with
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) can neither consume input nor write output,
    /// because `output` is empty and there is more to write. The end of the stream has started then:
    /// repeat the call with room in `output`. The flushing actions return
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature), because the format has no way
    /// to flush. `Param` and `UnsupportedFeature` do not change the encoder.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error. If a
    /// call uses input or writes output before it finds the error, it returns `Ok` with the counts,
    /// and the next call returns the error.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: Action,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once the encoded stream has been fully drained.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`].
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }

    /// Returns the five-byte raw-LZMA properties header, which a decoder needs.
    pub fn properties(&self) -> [u8; LZMA_PROPS_SIZE] {
        self.props
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "RawEncoder", totals, self.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::ptr;

    use super::{Encoder, MAX_STEP_INPUT};
    use crate::encode::testing::{better_matches, mixed, noise, run_stream, text};
    use crate::lzma::{
        Algorithm, EndMarkerMode, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder,
    };
    use crate::stream::{SliceInStream, VecOutStream};
    use crate::test_alloc::{allocated_size, with_allocations};
    use crate::{alloc, Error, LzmaAction, LzmaOptions, LzmaProps, RawDecoder};

    /// Encodes `input` with one call of `LzmaEnc_Encode`.
    fn encode_with_sdk(input: &[u8], options: &LzmaOptions) -> Vec<u8> {
        let props = options.to_raw_encoder_props().unwrap();
        let mut output = Vec::new();
        let mut in_stream = SliceInStream::new(input);
        let mut out_stream = VecOutStream::new(&mut output);
        // SAFETY: The streams outlive the calls, and the encoder is destroyed once.
        unsafe {
            let enc = lzma_sdk_c_sys::LzmaEnc_Create(alloc());
            let code = lzma_sdk_c_sys::LzmaEnc_SetProps(enc, &props);
            assert_eq!(code, 0);
            let code = lzma_sdk_c_sys::LzmaEnc_Encode(
                enc,
                out_stream.as_ptr(),
                in_stream.as_ptr(),
                ptr::null_mut(),
                alloc(),
                alloc(),
            );
            assert_eq!(code, 0);
            lzma_sdk_c_sys::LzmaEnc_Destroy(enc, alloc(), alloc());
        }
        output
    }

    fn encode_in_pieces(
        input: &[u8],
        options: &LzmaOptions,
        input_len: usize,
        output_len: usize,
    ) -> Vec<u8> {
        let mut encoder = Encoder::new(options.clone()).unwrap();
        let mut totals = (0, 0);
        let encoded = run_stream(input, input_len, output_len, |input, output, action| {
            let result = encoder.process(input, output, action);
            if let Ok((consumed, written)) = &result {
                totals.0 += *consumed as u64;
                totals.1 += *written as u64;
            }
            assert_eq!((encoder.total_in(), encoder.total_out()), totals);
            (result, encoder.is_finished())
        });
        assert_eq!(totals, (input.len() as u64, encoded.len() as u64));
        encoded
    }

    fn decode(encoded: &[u8], options: &LzmaOptions) -> Vec<u8> {
        let props = Encoder::new(options.clone()).unwrap().properties();
        let mut decoder = RawDecoder::new(&LzmaProps::decode(&props).unwrap()).unwrap();
        run_stream(encoded, usize::MAX, 1 << 16, |input, output, action| {
            let result = decoder.process(input, output, action);
            (result, decoder.is_finished())
        })
    }

    fn fast_options() -> LzmaOptions {
        LzmaOptions::builder()
            .algorithm(Algorithm::Fast)
            .match_finder(MatchFinder::HashChain4)
            .dict_size(1 << 18)
            .unwrap()
            .end_marker(EndMarkerMode::Enabled)
            .build()
    }

    fn normal_options() -> LzmaOptions {
        LzmaOptions::default()
            .with_dict_size(1 << 16)
            .unwrap()
            .with_end_marker(EndMarkerMode::Enabled)
    }

    #[test]
    fn output_equals_the_sdk_for_any_split() {
        let smallest_dict = normal_options()
            .with_dict_size(1 << 12)
            .unwrap()
            .with_end_marker(EndMarkerMode::Disabled);
        let most_fast_bytes = LzmaOptions::builder()
            .dict_size(1 << 16)
            .unwrap()
            .fast_bytes(FastBytes::new(273).unwrap())
            .end_marker(EndMarkerMode::Enabled)
            .build();
        let step = 1 << 17;

        for options in [
            fast_options(),
            normal_options(),
            smallest_dict,
            most_fast_bytes,
        ] {
            for data in [
                Vec::new(),
                b"x".to_vec(),
                text(step - 1),
                text(MAX_STEP_INPUT),
                vec![0; MAX_STEP_INPUT + 1],
                noise(step + 1),
                mixed(2 * step + 5000),
            ] {
                let expected = encode_with_sdk(&data, &options);
                for (input_len, output_len) in [(usize::MAX, 1 << 16), (4099, 777)] {
                    let encoded = encode_in_pieces(&data, &options, input_len, output_len);
                    assert!(
                        encoded == expected,
                        "{options:?}, {} bytes, input by {input_len}",
                        data.len()
                    );
                }
                // Without the marker the decoder does not know where the data ends.
                if options.end_marker() == EndMarkerMode::Enabled {
                    assert!(decode(&expected, &options) == data);
                }
            }
        }
    }

    #[test]
    fn output_equals_the_sdk_for_other_match_finders() {
        let data = mixed(2 * MAX_STEP_INPUT);
        for (algorithm, match_finder) in [
            (Algorithm::Normal, MatchFinder::HashChain4),
            (Algorithm::Normal, MatchFinder::BinaryTree2),
            (Algorithm::Normal, MatchFinder::BinaryTree3),
            (Algorithm::Fast, MatchFinder::BinaryTree4),
        ] {
            let options = LzmaOptions::builder()
                .algorithm(algorithm)
                .match_finder(match_finder)
                .fast_bytes(FastBytes::new(273).unwrap())
                .match_cycles(NonZeroU32::new(8))
                .dict_size(1 << 16)
                .unwrap()
                .build();
            let encoded = encode_in_pieces(&data, &options, 5000, 5000);
            assert!(encoded == encode_with_sdk(&data, &options), "{options:?}");
        }
    }

    #[test]
    fn single_byte_buffers_give_the_same_output() {
        let data = mixed(MAX_STEP_INPUT + 100);
        let options = fast_options();
        let encoded = encode_in_pieces(&data, &options, 1, 1);
        assert!(encoded == encode_with_sdk(&data, &options));
    }

    #[test]
    fn a_long_run_of_better_matches_does_not_read_past_the_input() {
        // A step of SDK 9.20 starts every 32 KiB. The run is long enough to pass `MAX_STEP_INPUT` from
        // the next start of a step.
        let data = better_matches((8 << 17) - 500, 140_000);
        let options = fast_options().with_dict_size(1 << 20).unwrap();
        let encoded = encode_in_pieces(&data, &options, 1000, 1 << 16);
        assert!(encoded == encode_with_sdk(&data, &options));
        assert!(decode(&encoded, &options) == data);
    }

    #[test]
    fn output_appears_before_the_input_ends() {
        let mut encoder = Encoder::new(normal_options()).unwrap();
        let data = noise(2 * MAX_STEP_INPUT);
        let mut output = vec![0_u8; 1 << 19];
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (consumed, written) = encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
            assert!(consumed != 0 || written != 0, "no progress and no error");
            rest = &rest[consumed..];
        }
        assert!(encoder.total_out() >= 1 << 16);
        assert!(!encoder.is_finished());
    }

    #[test]
    fn queues_stay_small() {
        let data = noise(100_000);
        let mut output = vec![0_u8; 1 << 16];
        let mut encoder = Encoder::new(fast_options()).unwrap();
        for _ in 0..20 {
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let (consumed, written) =
                    encoder.process(rest, &mut output, LzmaAction::Run).unwrap();
                assert!(consumed != 0 || written != 0, "no progress and no error");
                rest = &rest[consumed..];
                assert!(encoder.inner.queued_memory() <= 4 * MAX_STEP_INPUT);
            }
        }
    }

    #[test]
    fn failed_allocations_are_reported_by_the_constructor() {
        let mut count = 0;
        while let Err(error) = with_allocations(count, || Encoder::new(normal_options())) {
            assert_eq!(error, Error::Mem);
            count += 1;
        }
        assert!(count > 3);
    }

    #[test]
    fn the_memory_estimate_covers_an_encoder() {
        let data = noise(2 * MAX_STEP_INPUT);
        let many_literals = LzmaOptions::builder()
            .dict_size(1 << 16)
            .unwrap()
            .literal_context_bits(LiteralContextBits::MAX)
            .literal_pos_bits(LiteralPosBits::MAX)
            .build();
        for options in [fast_options(), normal_options(), many_literals] {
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
            assert!(estimate <= size + size / 4 + (1 << 20), "{context}");
        }
    }

    #[test]
    fn an_sdk_error_is_reported_by_every_later_call() {
        let mut encoder = Encoder::new(normal_options()).unwrap();
        let mut output = [0_u8; 64];
        encoder.inner.code_too_early_after(3);

        let result = encoder.process(b"abc", &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((3, 0)));
        for action in [LzmaAction::Run, LzmaAction::Finish, LzmaAction::Run] {
            let result = encoder.process(b"def", &mut output, action);
            assert_eq!(result, Err(Error::Read));
        }
        assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
        assert!(!encoder.is_finished());
    }

    #[test]
    fn a_failed_write_to_the_queue_is_out_of_memory_in_every_later_call() {
        let mut encoder = Encoder::new(normal_options()).unwrap();
        let mut output = [0_u8; 64];
        encoder.inner.set_output_fails(true);
        let result = encoder.process(b"abc", &mut output, LzmaAction::Finish);
        assert_eq!(result, Ok((3, 0)));

        encoder.inner.set_output_fails(false);
        for action in [LzmaAction::Run, LzmaAction::Finish] {
            let result = encoder.process(&[], &mut output, action);
            assert_eq!(result, Err(Error::Mem));
        }
        assert_eq!((encoder.total_in(), encoder.total_out()), (3, 0));
        assert!(!encoder.is_finished());
    }
}
