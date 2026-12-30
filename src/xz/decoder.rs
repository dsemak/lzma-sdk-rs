//! Incremental `XZ` decoder.
//!
//! It reads the container and checks the integrity of the decoded data.

use std::fmt;
use std::mem::MaybeUninit;

use crate::checksum::initialize_sha256;
use crate::decode::{Progress, Step, StepState};
use crate::error::{map_status, Error, Result};
use crate::{alloc, fmt_coder, initialize_xz_crc_tables, LzmaAction};

/// Outcome reported by the `XZ` decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStatus {
    /// The SDK did not provide a more specific status value.
    NotSpecified,
    /// The stream finished with an end marker.
    FinishedWithMark,
    /// The stream is still in progress.
    NotFinished,
    /// More input is required to continue decoding.
    NeedsMoreInput,
}

impl DecodeStatus {
    fn from_raw(status: lzma_sdk_c_sys::ECoderStatus) -> Self {
        match status {
            value if value == lzma_sdk_c_sys::ECoderStatus_CODER_STATUS_FINISHED_WITH_MARK => {
                Self::FinishedWithMark
            }
            value if value == lzma_sdk_c_sys::ECoderStatus_CODER_STATUS_NOT_FINISHED => {
                Self::NotFinished
            }
            value if value == lzma_sdk_c_sys::ECoderStatus_CODER_STATUS_NEEDS_MORE_INPUT => {
                Self::NeedsMoreInput
            }
            _ => Self::NotSpecified,
        }
    }
}

/// Stateful `XZ` decoder for incremental processing.
pub struct Decoder {
    state: lzma_sdk_c_sys::CXzUnpacker,
    initialized: bool,
    progress: Progress,
}

impl Decoder {
    /// Creates a new `XZ` decoder.
    ///
    /// # Returns
    ///
    /// A new [`Decoder`] instance.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`](crate::error::Error) if the decoder failed to initialize.
    pub fn new() -> Result<Self> {
        initialize_xz_crc_tables();
        initialize_sha256();

        let mut state = MaybeUninit::<lzma_sdk_c_sys::CXzUnpacker>::zeroed();

        init_unpacker(state.as_mut_ptr())?;

        // SAFETY: The storage was zeroed, zero is valid for every field, and `init_unpacker` returned
        // success.
        let state = unsafe { state.assume_init() };

        let mut decoder = Self {
            state,
            initialized: true,
            progress: Progress::default(),
        };

        decoder.reset();

        Ok(decoder)
    }

    /// Resets the decoder so it can process a new `XZ` stream.
    pub fn reset(&mut self) {
        let result = if self.progress.has_failed() {
            recreate_unpacker(&mut self.state)
        } else {
            reset_unpacker(&mut self.state)
        };

        self.progress.reset(result.err());
    }

    /// Decodes a chunk of raw `XZ`-encoded input into the provided output buffer.
    ///
    /// Advances the decoder state by processing up to `input.len()` bytes, writing
    /// up to `output.len()` bytes, according to the specified [`LzmaAction`].
    ///
    /// # Arguments
    ///
    /// * `input` - Encoded XZ input bytes to be consumed.
    /// * `output` - Mutable output buffer for decoded bytes.
    /// * `action` - Whether to continue decoding ([`LzmaAction::Run`](crate::LzmaAction::Run)) or
    ///   finish ([`LzmaAction::Finish`](crate::LzmaAction::Finish)).
    ///
    /// # Returns
    ///
    /// Returns [`Ok((input_consumed, output_written))`] with the number of input bytes consumed and
    /// output bytes written in this step.
    ///
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) only says that no input follows after
    /// `input`. The output may be of any size: repeat the call with the input that is left until
    /// [`Self::is_finished`] returns `true`.
    ///
    /// The input may hold several streams, so [`Self::is_finished`] is also `true` between them.
    ///
    /// # Errors
    ///
    /// Returns an error if the decode operation cannot proceed or the stream is corrupted.
    ///
    /// With [`LzmaAction::Finish`](crate::LzmaAction::Finish) a call that can neither consume input
    /// nor write output before the end of the stream fails with
    /// [`Error::InputEof`](crate::error::Error::InputEof) if the stream is truncated, or with
    /// [`Error::OutputEof`](crate::error::Error::OutputEof) if `output` is empty and there is more
    /// to write. These two errors do not change the decoder. If the input ends in padding after a
    /// stream and the padding is not a multiple of four bytes, the error is
    /// [`Error::Data`](crate::error::Error::Data).
    ///
    /// After any other error every call returns the same error until [`Self::reset`] is called. If
    /// a call uses input or writes output before it finds the error, it returns `Ok` with the
    /// counts, and the next call returns the error.
    ///
    /// If a block with a delta or branch filter is damaged, SDK 9.20 and 16.04 may drop data that has
    /// not passed the filter yet. How much of the block is decoded then depends on the buffer sizes.
    /// With SDK 9.20 this is so for any damaged block. Before SDK 23.01 the input count may leave out
    /// the input used just before damaged data.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        let state = &mut self.state;
        self.progress
            .process(input, output, action, |input, output| {
                decode(state, input, output, action.is_finish())
            })
    }

    /// Returns `true` once the decoder has finished the current stream.
    pub fn is_finished(&self) -> bool {
        self.progress.is_finished()
    }

    /// Returns the total number of compressed bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.progress.total_in()
    }

    /// Returns the total number of decoded bytes produced so far.
    pub fn total_out(&self) -> u64 {
        self.progress.total_out()
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "Decoder", totals, self.is_finished())
    }
}

// SAFETY: The decoder owns the buffers that `state` points to. They come from `malloc`, which lets
// any thread free them. The allocator is static. The LZMA2 state on the heap may keep a pointer to
// old input or into itself, but the SDK sets it again before it reads it. The SDK has no
// thread-local data.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `self.state` was initialized by the SDK and is freed exactly once here.
            unsafe {
                lzma_sdk_c_sys::XzUnpacker_Free(&mut self.state);
            }
        }
    }
}

/// Performs a single raw `XZ` decode operation into the provided output buffer.
///
/// This function advances the decoder state by consuming bytes from the input and producing
/// decoded output. It handles incremental decoding and may be called repeatedly for streaming.
///
/// # Arguments
///
/// - `state`: Mutable reference to the decoder state allocated by the LZMA SDK.
/// - `input`: Slice of input (compressed) bytes to decode from.
/// - `output`: Mutable slice to receive decoded bytes.
/// - `src_finished`: Whether `input` holds the last bytes of the stream. SDK 9.20 and 16.04
///   ignore it.
///
/// # Returns
///
/// Returns a [`Step`] with details on how many bytes were consumed from the input and written to the
/// output, as well as the operation status. The SDK sets both numbers even if it fails, but
/// before 23.01 the first one leaves out the input of the step that failed.
fn decode(
    state: &mut lzma_sdk_c_sys::CXzUnpacker,
    input: &[u8],
    output: &mut [u8],
    src_finished: bool,
) -> Step {
    let mut input_consumed = input.len();
    let mut output_written = output.len();
    let mut status = lzma_sdk_c_sys::ECoderStatus_CODER_STATUS_NOT_SPECIFIED;

    // `CODER_FINISH_END` fails if the block does not end within `output`.
    let finish_mode = lzma_sdk_c_sys::ECoderFinishMode_CODER_FINISH_ANY;
    // `XzUnpacker_Code` declares this parameter as `int` in SDK 9.20.
    #[cfg(feature = "sdk-9-20")]
    let finish_mode = finish_mode as std::ffi::c_int;

    // `XzUnpacker_Code` has no `srcFinished` parameter before SDK 19.00.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let _ = src_finished;

    // SAFETY: `state` is an initialized unpacker, both buffers are valid for the lengths
    // passed with them, and `status` is a live out-parameter.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let code = unsafe {
        lzma_sdk_c_sys::XzUnpacker_Code(
            state,
            output.as_mut_ptr(),
            &mut output_written,
            input.as_ptr(),
            &mut input_consumed,
            finish_mode,
            &mut status,
        )
    };

    // SAFETY: `state` is an initialized unpacker, both buffers are valid for the lengths
    // passed with them, and `status` is a live out-parameter.
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    let code = unsafe {
        lzma_sdk_c_sys::XzUnpacker_Code(
            state,
            output.as_mut_ptr(),
            &mut output_written,
            input.as_ptr(),
            &mut input_consumed,
            i32::from(src_finished),
            finish_mode,
            &mut status,
        )
    };

    let is_finished = stream_finished(state)
        || matches!(
            DecodeStatus::from_raw(status),
            DecodeStatus::FinishedWithMark
        );

    let state = if code != lzma_sdk_c_sys::SZ_OK as i32 {
        if can_continue_after_error(state) {
            StepState::FailedWithOutput(map_status(code))
        } else {
            StepState::Failed(map_status(code))
        }
    } else if src_finished && input.is_empty() && has_partial_padding(state) {
        StepState::Failed(Error::Data)
    } else if is_finished {
        StepState::Finished
    } else {
        StepState::InProgress
    };

    Step {
        consumed: input_consumed,
        written: output_written,
        state,
    }
}

/// Initializes the `XZ` unpacker state.
#[cfg(any(
    feature = "sdk-16-04",
    feature = "sdk-19-00",
    feature = "sdk-23-01",
    feature = "sdk-26-00"
))]
fn init_unpacker(state: *mut lzma_sdk_c_sys::CXzUnpacker) -> Result<()> {
    // SAFETY: `state` points to valid storage for the unpacker and the allocator remains valid.
    unsafe {
        lzma_sdk_c_sys::XzUnpacker_Construct(state, alloc());
        lzma_sdk_c_sys::XzUnpacker_Init(state);
    }
    Ok(())
}

/// Initializes the legacy `XZ` unpacker state.
#[cfg(feature = "sdk-9-20")]
fn init_unpacker(state: *mut lzma_sdk_c_sys::CXzUnpacker) -> Result<()> {
    // SAFETY: `state` points to valid storage for the legacy unpacker create routine.
    let code = unsafe { lzma_sdk_c_sys::XzUnpacker_Create(state, alloc()) };

    if code != lzma_sdk_c_sys::SZ_OK as i32 {
        return Err(map_status(code));
    }
    Ok(())
}

/// Resets the `XZ` unpacker state.
#[cfg(any(
    feature = "sdk-16-04",
    feature = "sdk-19-00",
    feature = "sdk-23-01",
    feature = "sdk-26-00"
))]
fn reset_unpacker(state: &mut lzma_sdk_c_sys::CXzUnpacker) -> Result<()> {
    // SAFETY: `state` is an initialized unpacker owned by the caller.
    unsafe {
        lzma_sdk_c_sys::XzUnpacker_Init(state);
    }
    Ok(())
}

/// Resets the legacy `XZ` unpacker state. SDK 9.20 has no `XzUnpacker_Init`.
#[cfg(feature = "sdk-9-20")]
fn reset_unpacker(state: &mut lzma_sdk_c_sys::CXzUnpacker) -> Result<()> {
    recreate_unpacker(state)
}

/// Frees the unpacker and initializes it again.
///
/// This is needed after an error: `XzUnpacker_Init` keeps the filter chain, and SDK 16.04 would
/// reuse a chain that was only partly set up and call a null function pointer.
fn recreate_unpacker(state: &mut lzma_sdk_c_sys::CXzUnpacker) -> Result<()> {
    // SAFETY: `state` is an initialized unpacker owned by the caller, and `init_unpacker` clears
    // the freed pointers before anything else uses it.
    unsafe {
        lzma_sdk_c_sys::XzUnpacker_Free(state);
    }

    // The SDK clears the old results only after it has set up the filter chain of a block.
    // `can_continue_after_error` must not see them if that setup fails.
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    {
        state.decoder.results = Default::default();
    }

    init_unpacker(state)
}

/// Checks if the `XZ` stream has finished.
///
/// # Arguments
///
/// - `state`: Reference to the decoder state allocated by the LZMA SDK.
///
/// # Returns
///
/// Returns `true` if the stream has finished, otherwise `false`.
fn stream_finished(state: &lzma_sdk_c_sys::CXzUnpacker) -> bool {
    // SAFETY: `state` points to a live unpacker owned by the caller.
    unsafe {
        lzma_sdk_c_sys::XzUnpacker_IsStreamWasFinished(
            state as *const lzma_sdk_c_sys::CXzUnpacker as *mut lzma_sdk_c_sys::CXzUnpacker,
        ) != 0
    }
}

/// Returns `true` if the filters may still hold output after a failed call.
///
/// The SDK stores the error of the LZMA2 decoder in `results`. In later calls it skips that decoder
/// and only runs the filters.
#[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
fn can_continue_after_error(state: &lzma_sdk_c_sys::CXzUnpacker) -> bool {
    state.state == lzma_sdk_c_sys::EXzState_XZ_STATE_BLOCK
        && state.decoder.numCoders > 1
        && state.decoder.results[0] != lzma_sdk_c_sys::SZ_OK as i32
}

/// SDK 9.20 and 16.04 do not store the error and would run the failed decoder again.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
fn can_continue_after_error(_: &lzma_sdk_c_sys::CXzUnpacker) -> bool {
    false
}

/// Returns `true` after stream padding whose size is not a multiple of four bytes.
fn has_partial_padding(state: &lzma_sdk_c_sys::CXzUnpacker) -> bool {
    state.state == lzma_sdk_c_sys::EXzState_XZ_STATE_STREAM_PADDING && state.padSize % 4 != 0
}

#[cfg(test)]
mod tests {
    use crate::{Error, LzmaAction, XzOptions};

    use super::super::encoder::compress;
    use super::Decoder;

    const HELLO: &[u8] = b"hello hello hello hello\n";

    /// `HELLO` compressed with `xz --check=crc32` from XZ Utils 5.8.5.
    const HELLO_XZ: &[u8] = &[
        0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x01, 0x69, 0x22, 0xde, 0x36, 0x04, 0xc0, 0x14,
        0x18, 0x21, 0x01, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0xf3,
        0x46, 0x45, 0xe0, 0x00, 0x17, 0x00, 0x0c, 0x5d, 0x00, 0x34, 0x19, 0x49, 0xee, 0x8d, 0xe9,
        0x56, 0x0a, 0xc1, 0x21, 0xb0, 0x00, 0x00, 0x00, 0x88, 0x59, 0x0b, 0x00, 0x01, 0x2c, 0x18,
        0xd3, 0x46, 0xdb, 0x0a, 0x90, 0x42, 0x99, 0x0d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x59,
        0x5a,
    ];

    fn sample_payload() -> Vec<u8> {
        b"xz incremental decode".repeat(96)
    }

    fn compressible_payload() -> Vec<u8> {
        vec![0_u8; 10_000]
    }

    fn decode_all(decoder: &mut Decoder, compressed: &[u8], output_chunk_len: usize) -> Vec<u8> {
        let mut restored = Vec::new();
        let mut offset = 0;
        let mut output = vec![0_u8; output_chunk_len];

        while !decoder.is_finished() {
            let action = if offset == compressed.len() {
                LzmaAction::Finish
            } else {
                LzmaAction::Run
            };
            let (consumed, written) = decoder
                .process(&compressed[offset..], &mut output, action)
                .unwrap();
            assert!(
                decoder.is_finished() || consumed != 0 || written != 0,
                "decoder made no progress"
            );
            offset += consumed;
            restored.extend_from_slice(&output[..written]);
        }

        restored
    }

    #[test]
    fn process_round_trips_incrementally_and_tracks_totals() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 53);

        assert_eq!(restored, input);
        assert!(decoder.is_finished());
        assert_eq!(decoder.total_in(), compressed.compressed.len() as u64);
        assert_eq!(decoder.total_out(), input.len() as u64);
    }

    #[test]
    fn finish_decodes_a_whole_stream_in_one_call() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut output = vec![0_u8; input.len()];

        let (consumed, written) = decoder
            .process(&compressed.compressed, &mut output, LzmaAction::Finish)
            .unwrap();

        assert_eq!(consumed, compressed.compressed.len());
        assert_eq!(written, input.len());
        assert_eq!(output, input);
        assert!(decoder.is_finished());
    }

    #[test]
    fn decodes_a_stream_written_by_xz_utils() {
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, HELLO_XZ, 7);

        assert_eq!(restored, HELLO);
        assert_eq!(decoder.total_in(), HELLO_XZ.len() as u64);
    }

    #[test]
    fn finish_does_not_report_a_truncated_stream_as_finished() {
        for len in 0..HELLO_XZ.len() {
            let mut decoder = Decoder::new().unwrap();
            let mut output = [0_u8; HELLO.len()];

            // The first call may use the input that there is.
            let result = decoder
                .process(&HELLO_XZ[..len], &mut output, LzmaAction::Finish)
                .and_then(|_| decoder.process(&[], &mut output, LzmaAction::Finish));

            assert_eq!(result, Err(Error::InputEof), "first {len} bytes");
            assert!(!decoder.is_finished(), "first {len} bytes");
        }
    }

    #[test]
    fn reset_clears_state_for_a_new_stream() {
        let input = sample_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 47);
        assert_eq!(restored, input);

        decoder.reset();
        assert!(!decoder.is_finished());
        assert_eq!(decoder.total_in(), 0);
        assert_eq!(decoder.total_out(), 0);

        let restored = decode_all(&mut decoder, &compressed.compressed, 31);
        assert_eq!(restored, input);
    }

    #[test]
    fn reset_drops_a_partly_decoded_stream() {
        let mut decoder = Decoder::new().unwrap();
        let mut output = [0_u8; HELLO.len()];
        decoder
            .process(&HELLO_XZ[..40], &mut output, LzmaAction::Run)
            .unwrap();

        decoder.reset();

        assert_eq!(decode_all(&mut decoder, HELLO_XZ, 7), HELLO);
    }

    #[test]
    fn decodes_highly_compressible_payload() {
        let input = compressible_payload();
        let compressed = compress(&input, &XzOptions::default()).unwrap();
        let mut decoder = Decoder::new().unwrap();

        let restored = decode_all(&mut decoder, &compressed.compressed, 257);

        assert_eq!(restored, input);
        assert!(decoder.is_finished());
    }

    /// The setup of the second stream fails before the SDK clears the result of the first one.
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    #[test]
    fn old_error_does_not_allow_calls_after_a_failed_filter_setup() {
        let options = XzOptions::default().with_filter(crate::BranchFilter::X86);
        let good = compress(&sample_payload(), &options).unwrap().compressed;
        let mut decoder = Decoder::new().unwrap();
        let mut output = [0_u8; 1];

        let mut bad_data = good.clone();
        // First byte of LZMA data: 12 bytes of stream header, 12 of block header, 6 of chunk header.
        bad_data[30] = 1;
        let error = loop {
            match decoder.process(
                &bad_data[decoder.total_in() as usize..],
                &mut output,
                LzmaAction::Run,
            ) {
                Ok(_) => {}
                Err(error) => break error,
            }
        };
        assert_eq!(error, Error::Data);
        assert_ne!(decoder.state.decoder.results[0], 0);

        // A block header with a PowerPC filter. Its start offset must be a multiple of four, but is 1.
        let mut header = vec![3, 1, 0x05, 4, 1, 0, 0, 0, 0x21, 1, 0, 0];
        header.extend_from_slice(&crate::crc32(&header).to_le_bytes());
        let bad_props = [&good[..12], &header, &[0]].concat();

        decoder.reset();
        let result = decoder.process(&bad_props, &mut output, LzmaAction::Run);
        assert_eq!(result, Ok((28, 0)));
        assert_eq!(decoder.state.decoder.numCoders, 2);
        assert!(!super::can_continue_after_error(&decoder.state));
        let result = decoder.process(&bad_props[28..], &mut output, LzmaAction::Run);
        assert_eq!(result, Err(Error::Unsupported));
    }
}
