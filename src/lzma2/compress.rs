//! Compression of data in memory as `LZMA2`.

use std::ptr;

use crate::error::{map_status, Error, Result};
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
use crate::sdk::SliceInStream;
use crate::sdk::VecOutStream;
use crate::{Lzma2Options, Lzma2Property};

use super::sdk_encoder::EncoderHandle;

/// Slack added to the input length to allocate the output buffer.
const ENCODE_OUTPUT_CAPACITY_SLACK: usize = 1024;

/// Output of an `LZMA2` encode operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedData {
    /// One-byte `LZMA2` property header required for decompression.
    pub property: Lzma2Property,
    /// Number of bytes in the original uncompressed payload.
    pub uncompressed_len: usize,
    /// Encoded `LZMA2` payload bytes.
    pub compressed: Vec<u8>,
}

/// Compresses a slice of raw input data with the specified `LZMA2` compression options.
///
/// The property byte, which a decoder needs, is in [`CompressedData::property`]. It is not a part of
/// [`CompressedData::compressed`].
///
/// # Arguments
///
/// * `input` - The raw data to be compressed.
/// * `options` - Compression settings to use.
///
/// # Errors
///
/// Returns the errors of [`Lzma2Encoder::new`](crate::Lzma2Encoder::new), or [`Error::Mem`] if there is
/// not enough memory for the output.
///
/// # Returns
///
/// [`CompressedData`] with the property byte, the encoded output and the length of the input.
pub fn compress(input: &[u8], options: &Lzma2Options) -> Result<CompressedData> {
    let encoder = EncoderHandle::new(&options.to_raw_props()?)?;

    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    // SAFETY: The encoder handle is valid and the provided size describes the in-memory input slice.
    unsafe {
        lzma_sdk_c_sys::Lzma2Enc_SetDataSize(encoder.handle(), input.len() as u64);
    }

    let property = encoder.property();

    let mut compressed = Vec::new();
    compressed
        .try_reserve_exact(input.len().saturating_add(ENCODE_OUTPUT_CAPACITY_SLACK))
        .map_err(|_| Error::Mem)?;

    let mut out_stream = VecOutStream::new(&mut compressed);

    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    let code = {
        let mut input_stream = SliceInStream::new(input);

        // SAFETY: The encoder handle is valid and both stream wrappers outlive the call.
        unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Encode(
                encoder.handle(),
                out_stream.as_ptr(),
                input_stream.as_ptr(),
                ptr::null_mut(),
            )
        }
    };

    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    // SAFETY: The encoder handle is valid, `out_stream` lives for the duration of the call,
    // and the SDK contract permits using an in-memory input buffer with a null input stream.
    let code = unsafe {
        lzma_sdk_c_sys::Lzma2Enc_Encode2(
            encoder.handle(),
            out_stream.as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            input.as_ptr(),
            input.len(),
            ptr::null_mut(),
        )
    };

    if out_stream.is_out_of_memory() {
        return Err(Error::Mem);
    }
    if code != lzma_sdk_c_sys::SZ_OK as i32 {
        return Err(map_status(code));
    }

    Ok(CompressedData {
        property,
        uncompressed_len: input.len(),
        compressed,
    })
}

#[cfg(test)]
mod tests {
    use super::compress;
    use crate::lzma2::testing::{decode, normal_options};
    use crate::testing::alloc::with_allocations;
    use crate::testing::text;
    use crate::{Error, Lzma2Encoder, Lzma2Options};

    #[test]
    fn failed_allocations_are_reported_by_compress() {
        let options = normal_options(1 << 16);
        let mut count = 0;
        while let Err(error) = with_allocations(count, || compress(b"abc", &options)) {
            assert_eq!(error, Error::Mem);
            count += 1;
        }
        assert!(count > 3);
    }

    #[test]
    fn compress_returns_property_and_payload_metadata() {
        let input = text(1000);
        let options = Lzma2Options::default();
        let compressed = compress(&input, &options).unwrap();

        assert_eq!(compressed.uncompressed_len, input.len());
        assert_eq!(
            compressed.property,
            Lzma2Encoder::new(options.clone()).unwrap().property()
        );
        assert!(decode(&compressed.compressed, &options) == input);
    }
}
