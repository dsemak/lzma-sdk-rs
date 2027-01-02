//! The error type of the crate.

use std::error::Error as StdError;
use std::fmt;
use std::io;

/// Result with the [`Error`] of this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors of all encoders, decoders and options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The input is damaged.
    Data,
    /// There was not enough memory, or an archive is over one of its
    /// [`ArchiveLimits`](crate::ArchiveLimits).
    Mem,
    /// An encoder or a decoder needs more memory than the limit that the caller has set allows.
    MemoryLimit {
        /// Smallest limit in bytes that would be enough.
        required: u64,
        /// The limit in bytes.
        limit: u64,
    },
    /// An integrity check does not match the decoded data.
    Crc,
    /// The data uses a feature that is not supported.
    Unsupported,
    /// A parameter is not valid, or the call is not allowed now.
    Param,
    /// The input ended before the end of the stream.
    InputEof,
    /// The output buffer was too small.
    OutputEof,
    /// A read callback of the SDK has failed.
    Read,
    /// A write callback of the SDK has failed.
    Write,
    /// The progress callback of the SDK has failed.
    Progress,
    /// The SDK has failed without a more specific status.
    Fail,
    /// A thread did not start or has panicked, or the SDK reported an error of its threads.
    Thread,
    /// The SDK found an error in the structure of an archive.
    Archive,
    /// The input is not a recognized archive, or it is not a file of the format that the decoder reads.
    NoArchive,
    /// A buffer size overflowed `usize`, or a stream would be larger than its format allows.
    SizeOverflow,
    /// A [`std::io`] operation of a reader or writer has failed.
    Io {
        /// Kind of the error. The rest of the original error is not kept.
        kind: io::ErrorKind,
        /// The operation that failed.
        context: String,
    },
    /// The value of an option is not valid.
    InvalidOption {
        /// Name of the option.
        name: String,
        /// What is wrong, as text.
        details: String,
    },
    /// The selected SDK version or the encoder cannot do this.
    UnsupportedFeature(String),
    /// A status code of the SDK without a variant of its own.
    Unknown(i32),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data => formatter.write_str("LZMA data error"),
            Self::Mem => formatter.write_str("LZMA memory allocation error"),
            Self::MemoryLimit { required, limit } => write!(
                formatter,
                "LZMA memory limit of {limit} bytes is too low, {required} bytes are needed"
            ),
            Self::Crc => formatter.write_str("LZMA CRC error"),
            Self::Unsupported => formatter.write_str("LZMA unsupported feature"),
            Self::Param => formatter.write_str("LZMA invalid parameter"),
            Self::InputEof => formatter.write_str("LZMA input ended early"),
            Self::OutputEof => formatter.write_str("LZMA output buffer too small"),
            Self::Read => formatter.write_str("LZMA read error"),
            Self::Write => formatter.write_str("LZMA write error"),
            Self::Progress => formatter.write_str("LZMA progress callback error"),
            Self::Fail => formatter.write_str("LZMA internal failure"),
            Self::Thread => formatter.write_str("LZMA threading error"),
            Self::Archive => formatter.write_str("LZMA archive error"),
            Self::NoArchive => formatter.write_str("LZMA file format not recognized"),
            Self::SizeOverflow => formatter.write_str("LZMA size overflow"),
            Self::Io { kind, context } => write!(formatter, "{context} I/O error: {kind}"),
            Self::InvalidOption { name, details } => {
                write!(formatter, "invalid option `{name}`: {details}")
            }
            Self::UnsupportedFeature(feature) => {
                write!(formatter, "unsupported feature: {feature}")
            }
            Self::Unknown(code) => write!(formatter, "unknown LZMA status code {code}"),
        }
    }
}

impl StdError for Error {}

impl Error {
    /// Returns a short message in the style of `xz`.
    pub fn xz_message(&self) -> &'static str {
        match self {
            Self::Data => "Compressed data is corrupt",
            Self::Mem => "Memory allocation failed",
            Self::MemoryLimit { .. } => "Memory usage limit reached",
            Self::Crc => "Integrity check failed",
            Self::Unsupported | Self::UnsupportedFeature(_) => "Unsupported options",
            Self::Param | Self::InvalidOption { .. } => "Invalid or unsupported options",
            Self::InputEof => "Unexpected end of input",
            Self::OutputEof => "Output buffer is too small",
            Self::Read => "Read error",
            Self::Write => "Write error",
            Self::NoArchive => "File format not recognized",
            Self::Progress | Self::Fail | Self::Thread | Self::Archive => "Internal error (bug)",
            Self::SizeOverflow => "Size overflow",
            Self::Io { .. } => "I/O error",
            Self::Unknown(_) => "Unknown error",
        }
    }
}

/// Returns an [`Error::InvalidOption`].
pub(crate) fn invalid_option(name: String, details: String) -> Error {
    Error::InvalidOption { name, details }
}

/// Returns the error for a status code of the SDK.
pub(crate) fn map_status(code: i32) -> Error {
    match code {
        value if value == lzma_sdk_c_sys::SZ_OK as i32 => {
            unreachable!("success code should not be mapped as an error")
        }
        value if value == lzma_sdk_c_sys::SZ_ERROR_DATA as i32 => Error::Data,
        value if value == lzma_sdk_c_sys::SZ_ERROR_MEM as i32 => Error::Mem,
        value if value == lzma_sdk_c_sys::SZ_ERROR_CRC as i32 => Error::Crc,
        value if value == lzma_sdk_c_sys::SZ_ERROR_UNSUPPORTED as i32 => Error::Unsupported,
        value if value == lzma_sdk_c_sys::SZ_ERROR_PARAM as i32 => Error::Param,
        value if value == lzma_sdk_c_sys::SZ_ERROR_INPUT_EOF as i32 => Error::InputEof,
        value if value == lzma_sdk_c_sys::SZ_ERROR_OUTPUT_EOF as i32 => Error::OutputEof,
        value if value == lzma_sdk_c_sys::SZ_ERROR_READ as i32 => Error::Read,
        value if value == lzma_sdk_c_sys::SZ_ERROR_WRITE as i32 => Error::Write,
        value if value == lzma_sdk_c_sys::SZ_ERROR_PROGRESS as i32 => Error::Progress,
        value if value == lzma_sdk_c_sys::SZ_ERROR_FAIL as i32 => Error::Fail,
        value if value == lzma_sdk_c_sys::SZ_ERROR_THREAD as i32 => Error::Thread,
        value if value == lzma_sdk_c_sys::SZ_ERROR_ARCHIVE as i32 => Error::Archive,
        value if value == lzma_sdk_c_sys::SZ_ERROR_NO_ARCHIVE as i32 => Error::NoArchive,
        value => Error::Unknown(value),
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn a_memory_limit_has_its_own_messages() {
        let error = Error::MemoryLimit {
            required: 2000,
            limit: 1000,
        };
        assert_eq!(
            error.to_string(),
            "LZMA memory limit of 1000 bytes is too low, 2000 bytes are needed"
        );
        assert_eq!(error.xz_message(), "Memory usage limit reached");
    }
}
