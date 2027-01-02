//! Reader of `.7z` archives, built on the C decoder of the SDK.
//!
//! The header parser of SDK 9.20 reads and writes out of bounds on damaged files, so with
//! `sdk-9-20` opening an archive returns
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

/// A file or directory in a `.7z` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Index of the entry, from 0.
    pub index: u32,
    /// Name of the entry.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Uncompressed size in bytes.
    pub unpacked_size: u64,
    /// Attributes of the platform, if the archive has them.
    pub attributes: Option<u32>,
    /// NTFS creation time as a raw 64-bit value, if the archive has it.
    pub created_time: Option<u64>,
    /// NTFS modification time as a raw 64-bit value, if the archive has it.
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
    /// The SDK unpacks the whole block to read one file from it, so this is not a limit for the
    /// file.
    ///
    /// The temporary buffers of a BCJ2 block can take as much memory again as the block, so
    /// unpacked data can take up to twice the limit. The packed range coder stream of such a block
    /// is also read into memory and can be up to 5 bytes larger than the limit.
    pub fn max_block_size(mut self, max_block_size: u64) -> Self {
        self.max_block_size = Some(max_block_size);
        self
    }
}
