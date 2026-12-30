use std::convert::Infallible;
use std::io::{Read, Seek};

use super::{ArchiveEntry, ArchiveLimits};
use crate::error::{Error, Result};

/// Owned archive handle to a read-only `.7z` archive.
///
/// Archives need `sdk-16-04` or newer, so with `sdk-9-20` a value of this type cannot be created.
#[derive(Debug)]
pub struct Archive {
    never: Infallible,
}

impl Archive {
    /// Returns [`Error::UnsupportedFeature`].
    pub fn open(data: &[u8]) -> Result<Self> {
        Self::open_with_limits(data, ArchiveLimits::new())
    }

    /// Returns [`Error::UnsupportedFeature`].
    pub fn open_with_limits(_data: &[u8], _limits: ArchiveLimits) -> Result<Self> {
        Err(unsupported())
    }

    /// Returns [`Error::UnsupportedFeature`].
    pub fn open_reader<R>(reader: R) -> Result<Self>
    where
        R: Read + Seek + Send + 'static,
    {
        Self::open_reader_with_limits(reader, ArchiveLimits::new())
    }

    /// Returns [`Error::UnsupportedFeature`].
    pub fn open_reader_with_limits<R>(_reader: R, _limits: ArchiveLimits) -> Result<Self>
    where
        R: Read + Seek + Send + 'static,
    {
        Err(unsupported())
    }

    /// Returns an immutable slice of all archive entries.
    pub fn entries(&self) -> &[ArchiveEntry] {
        match self.never {}
    }

    /// Returns a reference to a specific archive entry by index, or `None` if out-of-bounds.
    pub fn entry(&self, _index: usize) -> Option<&ArchiveEntry> {
        match self.never {}
    }

    /// Extracts a file entry by index and returns its uncompressed contents as a new `Vec<u8>`.
    pub fn read_file(&mut self, _index: usize) -> Result<Vec<u8>> {
        match self.never {}
    }

    /// Releases any current cached decompression buffer for solid blocks.
    pub fn clear_cache(&mut self) {
        match self.never {}
    }
}

fn unsupported() -> Error {
    Error::UnsupportedFeature("7z archives require sdk-16-04 or newer".to_string())
}
