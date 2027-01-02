//! Streaming raw `LZMA` encoder.

use std::fmt;

use crate::coder::{
    encoder_memory, fmt_coder, max_queued_input, Chunk, ChunkCoder, ChunkEncoder, FilterCoder,
    LzmaEnc, LOOKAHEAD,
};
use crate::error::{Error, Result};
use crate::sdk::alloc;
use crate::Filter;

use super::{Action, LzmaOptions, LZMA_PROPS_SIZE};

/// Largest number of input bytes that one step may read.
///
/// `LzmaEnc_CodeOneBlock` returns when it has coded 128 KiB (32 KiB with SDK 9.20) and the match finder
/// is not ahead. Before that the optimizer may look at `kNumOpts` positions, which is 4096 up to SDK
/// 16.04 and 2048 later, and at one more match of up to 273 bytes. In the fast mode the match finder
/// is ahead by one match at most, because `build.rs` makes the function return in a longer run too.
const MAX_STEP_INPUT: usize = (1 << 17) + 4096 + 273 + LOOKAHEAD;

/// Returns the most memory that [`Encoder`] uses with `props`.
pub fn memory_usage(mut props: lzma_sdk_c_sys::CLzmaEncProps) -> u64 {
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
    /// Creates an encoder and allocates its memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option,
    /// [`Error::Param`] if the SDK does not accept the options, or [`Error::Mem`] if there is not
    /// enough memory.
    pub fn new(options: LzmaOptions) -> Result<Self> {
        Self::with_filters(options, &[])
    }

    /// Creates an encoder that passes the input through up to three `filters` first, in the given
    /// order.
    ///
    /// Without an end marker a decoder needs the size of the data, see
    /// [`RawDecoder::with_filters`](crate::RawDecoder::with_filters).
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`], [`Error::InvalidOption`] if there are more than three
    /// filters or a filter has an option that is not valid, or [`Error::UnsupportedFeature`] if the
    /// selected SDK version does not have a filter.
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
    /// `header` gets the five-byte properties.
    pub(crate) fn with_header<const N: usize>(
        options: LzmaOptions,
        header: impl FnOnce([u8; LZMA_PROPS_SIZE]) -> [u8; N],
    ) -> Result<Self> {
        let mut encoder = Self::new(options)?;
        encoder.inner.push_header(&header(encoder.props))?;
        Ok(encoder)
    }

    /// Encodes the next chunk of input, see the [streaming rules](crate#streaming).
    ///
    /// The encoder collects input until it has enough for the next chunk, so a call may write
    /// nothing. The encoded bytes do not depend on how the input is split. After the end a call
    /// without input returns `Ok((0, 0))`.
    ///
    /// # Errors
    ///
    /// These errors do not change the encoder:
    ///
    /// - [`Error::Param`] if input follows after [`LzmaAction::Finish`](crate::LzmaAction::Finish)
    ///   has taken all input
    /// - [`Error::UnsupportedFeature`] for the flushing actions, because the format has no way to
    ///   flush
    ///
    /// [`Error::OutputEof`] means that a call with
    /// [`LzmaAction::Finish`](crate::LzmaAction::Finish) can neither consume input nor write
    /// output, because `output` is empty and there is more to write. The end of the stream has
    /// started then: repeat the call with room in `output`.
    ///
    /// After any other error, such as a failed allocation, every call returns the same error.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: Action,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once the stream has ended and all output is written.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Returns the number of input bytes consumed so far.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the number of output bytes written so far.
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }

    /// Returns the five-byte properties, which a decoder needs. They are known before the first
    /// call of [`Self::process`].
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
mod tests;
