//! Read-only `.7z` archive support built on the portable C decoder from the upstream SDK.
//!
//! The current implementation supports listing entries and extracting files into memory.
//! Encrypted archives are not supported by this safe wrapper.
//!
//! Archives need `sdk-16-04` or newer. The header parser of SDK 9.20 reads and writes out of bounds
//! on damaged files, so with `sdk-9-20` opening an archive returns
//! [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature).

#[cfg(not(feature = "sdk-9-20"))]
mod look;
#[cfg(not(feature = "sdk-9-20"))]
mod reader;
#[cfg(feature = "sdk-9-20")]
mod unsupported;

#[cfg(not(feature = "sdk-9-20"))]
pub use reader::Archive;
#[cfg(feature = "sdk-9-20")]
pub use unsupported::Archive;

/// Metadata for a file or directory stored in a `.7z` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Zero-based index used by the SDK extraction routines.
    pub index: u32,
    /// UTF-8 file name decoded from the archive header.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Uncompressed size reported by the archive metadata.
    pub unpacked_size: u64,
    /// Optional platform attributes if present in the archive.
    pub attributes: Option<u32>,
    /// Optional NTFS creation timestamp encoded as a raw 64-bit value.
    pub created_time: Option<u64>,
    /// Optional NTFS modification timestamp encoded as a raw 64-bit value.
    pub modified_time: Option<u64>,
}

/// Limits for reading archives from untrusted sources. There are no limits by default.
///
/// The SDK reads the whole archive header before `max_entries` is checked. The header may be
/// compressed, so opening a small file can still take much more memory than its size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Largest accepted number of entries.
    max_entries: Option<usize>,
    /// Largest accepted unpacked size of a solid block.
    max_block_size: Option<u64>,
}

impl ArchiveLimits {
    /// Creates a value without limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Limits the number of files and directories in the archive.
    pub fn max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = Some(max_entries);
        self
    }

    /// Limits the unpacked size of a solid block in bytes.
    ///
    /// The SDK unpacks the whole block to read one file from it, so this bounds the size of the
    /// block and not of the file.
    ///
    /// The temporary buffers of a BCJ2 block can take as much memory again as the block, so unpacked
    /// data can take up to twice the limit. The packed range coder stream of such a block is also
    /// read into memory and can be up to 5 bytes larger than the limit.
    pub fn max_block_size(mut self, max_block_size: u64) -> Self {
        self.max_block_size = Some(max_block_size);
        self
    }
}
