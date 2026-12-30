use std::fmt;
use std::io::{Cursor, Read, Seek};
use std::mem::MaybeUninit;
use std::panic;
use std::ptr;
use std::slice;

use super::{ArchiveEntry, ArchiveLimits};
use crate::error::{map_status, Error, Result};
use crate::stream::{LookStream, ReadSeek};
use crate::{alloc, initialize_xz_crc_tables};

/// Sentinel value indicating an empty solid block cache.
const SOLID_CACHE_EMPTY: u32 = u32::MAX;

/// Owned archive handle to a read-only `.7z` archive in memory or from an input reader.
pub struct Archive {
    /// Lower-level SDK archive descriptor structure.
    db: lzma_sdk_c_sys::CSzArEx,
    /// Wrapped lookahead stream, used by the SDK for seek/read operations.
    stream: LookStream,
    /// Cached enumeration of all `ArchiveEntry` items found in the archive header.
    entries: Vec<ArchiveEntry>,
    /// SDK-managed cache: current solid block index. Used to avoid redundant decompression.
    cached_block_index: u32,
    /// SDK-managed pointer to currently cached block buffer (if any).
    cached_block_buffer: *mut u8,
    /// SDK-managed byte count for the current cached block.
    cached_block_buffer_size: usize,
    /// Limits checked on open and before a block is unpacked.
    limits: ArchiveLimits,
}

impl Archive {
    /// Opens an archive from a contiguous in-memory byte slice.
    ///
    /// The slice is copied into owned storage, so the resulting archive can outlive the slice.
    ///
    /// # Arguments
    ///
    /// * `data` - The input byte slice to open as an archive.
    ///
    /// # Returns
    ///
    /// A new `Archive` instance if the input is a valid `.7z` archive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Mem`] if there is not enough memory for the header or the entries, and
    /// another error if the input is not a valid `.7z` archive.
    pub fn open(data: &[u8]) -> Result<Self> {
        Self::open_with_limits(data, ArchiveLimits::new())
    }

    /// Opens an archive from a contiguous in-memory byte slice with the given limits.
    ///
    /// # Arguments
    ///
    /// * `data` - The input byte slice to open as an archive.
    /// * `limits` - Limits that apply to this archive until it is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Mem`] if the archive has more entries than allowed, and the same errors as
    /// [`Self::open`].
    pub fn open_with_limits(data: &[u8], limits: ArchiveLimits) -> Result<Self> {
        Self::open_reader_with_limits(Cursor::new(data.to_vec()), limits)
    }

    /// Opens an archive from any seekable, readable source.
    ///
    /// # Arguments
    ///
    /// * `reader` - The seekable, readable source to open as an archive.
    ///
    /// # Returns
    ///
    /// A new `Archive` instance if the input is a valid `.7z` archive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if `reader` fails, [`Error::Mem`] if there is not enough memory for the
    /// header or the entries, and another error if the input is not a valid `.7z` archive.
    ///
    /// A reader that reports more bytes than requested gives [`Error::Io`] with
    /// [`ErrorKind::InvalidData`](std::io::ErrorKind::InvalidData).
    ///
    /// # Panics
    ///
    /// A panic in `reader` is passed on to the caller.
    pub fn open_reader<R>(reader: R) -> Result<Self>
    where
        R: Read + Seek + Send + 'static,
    {
        Self::open_reader_with_limits(reader, ArchiveLimits::new())
    }

    /// Opens an archive from any seekable, readable source with the given limits.
    ///
    /// # Arguments
    ///
    /// * `reader` - The seekable, readable source to open as an archive.
    /// * `limits` - Limits that apply to this archive until it is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Mem`] if the archive has more entries than allowed, and the same errors as
    /// [`Self::open_reader`].
    ///
    /// # Panics
    ///
    /// A panic in `reader` is passed on to the caller.
    pub fn open_reader_with_limits<R>(reader: R, limits: ArchiveLimits) -> Result<Self>
    where
        R: Read + Seek + Send + 'static,
    {
        Self::open_boxed(Box::new(reader), limits)
    }

    /// Helper that wraps an existing boxed `ReadSeek` object and builds the archive.
    ///
    /// # Arguments
    ///
    /// * `reader` - The boxed trait object for user data source.
    /// * `limits` - Limits that apply to the archive.
    ///
    /// # Returns
    ///
    /// A new `Archive` instance if the input is a valid `.7z` archive.
    ///
    /// # Errors
    ///
    /// Returns an error if the input is not a valid `.7z` archive.
    fn open_boxed(reader: Box<dyn ReadSeek>, limits: ArchiveLimits) -> Result<Self> {
        // The upstream SDK decoder must have its CRC tables initialized before any archive op.
        initialize_xz_crc_tables();

        let mut db = MaybeUninit::<lzma_sdk_c_sys::CSzArEx>::zeroed();
        // SAFETY: `db` is valid storage, and zero is valid for every field of `CSzArEx`.
        let db = unsafe {
            lzma_sdk_c_sys::SzArEx_Init(db.as_mut_ptr());
            db.assume_init()
        };

        // From here on `Drop` frees `db` on every error path.
        let mut archive = Self {
            db,
            stream: LookStream::new(reader),
            entries: Vec::new(),
            cached_block_index: SOLID_CACHE_EMPTY,
            cached_block_buffer: ptr::null_mut(),
            cached_block_buffer_size: 0,
            limits,
        };

        archive.stream.clear_last_error();
        // SAFETY: `db` was set up by `SzArEx_Init`, and the pointer from `stream` stays valid while
        // `archive` is alive.
        let code = unsafe {
            lzma_sdk_c_sys::SzArEx_Open(&mut archive.db, archive.stream.as_ptr(), alloc(), alloc())
        };
        archive.check_status(code, "open archive")?;

        archive.entries = collect_entries(&archive.db, limits.max_entries)?;
        Ok(archive)
    }

    /// Turns the status of an SDK call into a result.
    ///
    /// Drops the cached block if the call failed: the SDK leaves a buffer there that it has not
    /// filled, and would use it for the next file of the same block.
    fn check_status(&mut self, code: i32, context: &str) -> Result<()> {
        if code == lzma_sdk_c_sys::SZ_OK as i32 {
            return Ok(());
        }

        self.clear_cache();
        if let Some(payload) = self.stream.take_panic() {
            panic::resume_unwind(payload);
        }

        // Return any lower-level I/O error, otherwise convert SDK status to error enum.
        Err(self
            .stream
            .last_error_kind()
            .map(|kind| Error::Io {
                kind,
                context: context.to_string(),
            })
            .unwrap_or_else(|| map_status(code)))
    }

    /// Returns an immutable slice of all archive entries, in the order they appear in the header.
    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.entries
    }

    /// Returns a reference to a specific archive entry by index, or `None` if out-of-bounds.
    pub fn entry(&self, index: usize) -> Option<&ArchiveEntry> {
        self.entries.get(index)
    }

    /// Extracts a file entry by index and returns its uncompressed contents as a new `Vec<u8>`.
    ///
    /// # Arguments
    ///
    /// * `index` - The index of the entry to extract.
    ///
    /// # Returns
    ///
    /// A new `Vec<u8>` containing the uncompressed contents of the entry.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error::Param)` if the entry is out of bounds or refers to a directory, and
    /// `Err(Error::Mem)` if its block is over [`ArchiveLimits::max_block_size`] or there is not
    /// enough memory.
    ///
    /// # Panics
    ///
    /// A panic in the reader is passed on to the caller. The archive can still be used after it.
    pub fn read_file(&mut self, index: usize) -> Result<Vec<u8>> {
        let entry = self.entries.get(index).ok_or(Error::Param)?;
        if entry.is_dir {
            // Directories cannot be extracted.
            return Err(Error::Param);
        }

        let entry_index = entry.index;

        if let Some(max_block_size) = self.limits.max_block_size {
            if !block_fits(&self.db, index, max_block_size) {
                return Err(Error::Mem);
            }
        }

        let mut offset = 0usize;
        let mut processed = 0usize;
        self.stream.clear_last_error();
        // SAFETY:
        //   - `db` was filled by `SzArEx_Open`, and `entry_index` is below its number of files.
        //   - The cache fields are either empty or were set by the previous successful call, which
        //     used the same allocator.
        let code = unsafe {
            lzma_sdk_c_sys::SzArEx_Extract(
                &self.db,
                self.stream.as_ptr(),
                entry_index,
                &mut self.cached_block_index,
                &mut self.cached_block_buffer,
                &mut self.cached_block_buffer_size,
                &mut offset,
                &mut processed,
                alloc(),
                alloc(),
            )
        };
        self.check_status(code, "extract archive entry")?;

        if processed == 0 {
            // A valid (but empty) file: return an empty Vec.
            return Ok(Vec::new());
        }

        if self.cached_block_buffer.is_null()
            || !is_in_block(offset, processed, self.cached_block_buffer_size)
        {
            return Err(Error::Archive);
        }

        // SAFETY: The buffer is not null, holds `cached_block_buffer_size` decoded bytes, and
        // `offset + processed` is within that size.
        let bytes =
            unsafe { slice::from_raw_parts(self.cached_block_buffer.add(offset), processed) };
        let mut data = Vec::new();
        data.try_reserve_exact(processed).map_err(|_| Error::Mem)?;
        data.extend_from_slice(bytes);
        Ok(data)
    }

    /// Releases any current cached decompression buffer for solid blocks.
    pub fn clear_cache(&mut self) {
        if !self.cached_block_buffer.is_null() {
            // SAFETY:
            //   - The solid cache buffer (if present) is owned by this archive and allocated by the SDK.
            //   - Only free via the matching SDK allocator.
            unsafe {
                lzma_sdk_c_sys::free_with_default_alloc(self.cached_block_buffer.cast());
            }
        }

        self.cached_block_index = SOLID_CACHE_EMPTY;
        self.cached_block_buffer = ptr::null_mut();
        self.cached_block_buffer_size = 0;
    }
}

impl fmt::Debug for Archive {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Archive")
            .field("entry_count", &self.entries.len())
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

// SAFETY: The archive owns everything that its pointers refer to. `db` and the cached block come from
// `malloc`, which lets any thread free them. The state of `stream` is on the heap and has pointers only
// to itself, the reader in it is `Send`, and so is a caught panic. The SDK has no thread-local data.
unsafe impl Send for Archive {}

impl Drop for Archive {
    fn drop(&mut self) {
        // Ensure the solid block cache is deallocated before we free the archive descriptor.
        self.clear_cache();

        // SAFETY:
        //   - The archive descriptor must have been initialized by `SzArEx_Init`.
        //   - This is the final step in the drop chain; after this point the archive must not be touched.
        unsafe {
            lzma_sdk_c_sys::SzArEx_Free(&mut self.db, alloc());
        }
    }
}

/// Enumerates all entries in the archive header and constructs a Vec of ArchiveEntry.
///
/// # Arguments
///
/// * `db` - The archive descriptor to collect entries from.
/// * `max_entries` - The largest accepted number of entries, if limited.
///
/// # Returns
///
/// A `Vec<ArchiveEntry>` containing all entries in the archive header.
///
/// # Errors
///
/// Returns [`Error::Mem`] if there are more than `max_entries` entries or not enough memory for them.
fn collect_entries(
    db: &lzma_sdk_c_sys::CSzArEx,
    max_entries: Option<usize>,
) -> Result<Vec<ArchiveEntry>> {
    let num_files = archive_num_files(db)?;
    if max_entries.is_some_and(|max_entries| num_files > max_entries) {
        return Err(Error::Mem);
    }

    let mut entries = Vec::new();
    entries
        .try_reserve_exact(num_files)
        .map_err(|_| Error::Mem)?;
    let mut name_utf16 = Vec::new();
    for index in 0..num_files {
        entries.push(ArchiveEntry {
            index: index as u32,
            name: entry_name(db, index, &mut name_utf16)?,
            is_dir: archive_is_dir(db, index),
            unpacked_size: unpacked_size(db, index)?,
            attributes: archive_attributes(db, index),
            created_time: archive_created_time(db, index),
            modified_time: archive_modified_time(db, index),
        });
    }
    Ok(entries)
}

/// Returns the name of an entry, or an empty name if the archive does not store names.
///
/// `name_utf16` is scratch space that is reused between calls.
fn entry_name(
    db: &lzma_sdk_c_sys::CSzArEx,
    index: usize,
    name_utf16: &mut Vec<u16>,
) -> Result<String> {
    if db.FileNameOffsets.is_null() {
        return Ok(String::new());
    }

    // SAFETY: `FileNameOffsets` is not null, so it has an item for each file and one more. With a
    // null destination the SDK only returns the length, including the null terminator.
    let name_len = unsafe { lzma_sdk_c_sys::SzArEx_GetFileNameUtf16(db, index, ptr::null_mut()) };
    name_utf16.clear();
    name_utf16.try_reserve(name_len).map_err(|_| Error::Mem)?;
    name_utf16.resize(name_len, 0);
    // SAFETY: As above, and `name_utf16` has room for the `name_len` units the SDK writes.
    let written =
        unsafe { lzma_sdk_c_sys::SzArEx_GetFileNameUtf16(db, index, name_utf16.as_mut_ptr()) };
    // Remove the trailing null (if present).
    name_utf16.truncate(written.saturating_sub(1));

    let chars = || {
        char::decode_utf16(name_utf16.iter().copied())
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
    };
    let mut name = String::new();
    name.try_reserve_exact(chars().map(char::len_utf8).sum())
        .map_err(|_| Error::Mem)?;
    name.extend(chars());
    Ok(name)
}

/// Returns whether the range of a file is inside its block.
///
/// The SDK checks this with a sum that can wrap.
fn is_in_block(offset: usize, len: usize, block_size: usize) -> bool {
    offset.checked_add(len).is_some_and(|end| end <= block_size)
}

/// Returns whether the solid block with the given entry can be unpacked within `max_block_size`.
///
/// The SDK allocates temporary buffers for a BCJ2 block from the sizes of the other coders, and
/// compares them with the block size only after it has filled them. In a valid block these sizes add
/// up to the block size, so their sum has the same limit.
fn block_fits(db: &lzma_sdk_c_sys::CSzArEx, index: usize, max_block_size: u64) -> bool {
    // SAFETY: `FileToFolder` has an item for each file.
    let folder = unsafe { *db.FileToFolder.add(index) };
    if folder == u32::MAX {
        // The entry has no data.
        return true;
    }

    let folder = folder as usize;
    // SAFETY: `folder` is the index of a folder in `db.db`. `FoToCoderUnpackSizes` has one more item
    // than there are folders, and its values are ascending positions in `CoderUnpackSizes`. The SDK
    // rejects folders without coders, so `CoderUnpackSizes` is not null.
    let (main, sizes) = unsafe {
        let start = *db.db.FoToCoderUnpackSizes.add(folder) as usize;
        let end = *db.db.FoToCoderUnpackSizes.add(folder + 1) as usize;
        (
            usize::from(*db.db.FoToMainUnpackSizeIndex.add(folder)),
            slice::from_raw_parts(db.db.CoderUnpackSizes.add(start), end - start),
        )
    };

    let others = sizes
        .iter()
        .enumerate()
        .filter(|(coder, _)| *coder != main)
        .try_fold(0_u64, |sum, (_, size)| sum.checked_add(*size));
    sizes[main] <= max_block_size && others.is_some_and(|sum| sum <= max_block_size)
}

/// Fetches the number of files in the archive, as reported by the SDK.
fn archive_num_files(db: &lzma_sdk_c_sys::CSzArEx) -> Result<usize> {
    usize::try_from(db.NumFiles).map_err(|_| Error::SizeOverflow)
}

/// Determines if the entry is a directory.
fn archive_is_dir(db: &lzma_sdk_c_sys::CSzArEx, index: usize) -> bool {
    bit_is_set(db.IsDirs, index)
}

/// Retrieves the unpacked size for a given entry.
fn unpacked_size(db: &lzma_sdk_c_sys::CSzArEx, index: usize) -> Result<u64> {
    // SAFETY: `UnpackPositions` holds NumFiles+1 items, giving start+end for each file.
    let start = unsafe { *db.UnpackPositions.add(index) };
    let end = unsafe { *db.UnpackPositions.add(index + 1) };
    end.checked_sub(start).ok_or(Error::SizeOverflow)
}

/// Retrieves the platform-specific (e.g. Windows) attributes, if defined.
fn archive_attributes(db: &lzma_sdk_c_sys::CSzArEx, index: usize) -> Option<u32> {
    bit_u32(&db.Attribs, index)
}

/// Retrieves the NTFS creation time, if defined.
fn archive_created_time(db: &lzma_sdk_c_sys::CSzArEx, index: usize) -> Option<u64> {
    bit_ntfs_time(&db.CTime, index)
}

/// Retrieves the NTFS modification time, if defined.
fn archive_modified_time(db: &lzma_sdk_c_sys::CSzArEx, index: usize) -> Option<u64> {
    bit_ntfs_time(&db.MTime, index)
}

/// Checks if the given bit flag is set in a bitfield (used for boolean per-entry properties).
///
/// Returns false if the flag array is null.
fn bit_is_set(bits: *mut u8, index: usize) -> bool {
    if bits.is_null() {
        return false;
    }

    // SAFETY: The SDK ensures these arrays have enough elements for all entries in the archive.
    let value = unsafe { *bits.add(index >> 3) };
    (value & (0x80 >> (index & 7))) != 0
}

/// Reads a `u32` value from an array if it is defined (i.e. the associated bit is set).
fn bit_u32(values: &lzma_sdk_c_sys::CSzBitUi32s, index: usize) -> Option<u32> {
    if !bit_is_set(values.Defs, index) || values.Vals.is_null() {
        return None;
    }

    // SAFETY: The values pointer is valid for the number of defined entries.
    Some(unsafe { *values.Vals.add(index) })
}

/// Reads a 64-bit time value from a bit array if present for the given entry.
fn bit_ntfs_time(values: &lzma_sdk_c_sys::CSzBitUi64s, index: usize) -> Option<u64> {
    if !bit_is_set(values.Defs, index) || values.Vals.is_null() {
        return None;
    }

    // SAFETY: Value must be valid for all bits that are set.
    let value = unsafe { *values.Vals.add(index) };
    Some((u64::from(value.High) << 32) | u64::from(value.Low))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Seek, SeekFrom};

    use crate::Error;

    use super::{bit_ntfs_time, bit_u32, is_in_block, Archive};

    /// Dummy reader that always fails for testing error handling and propagation.
    struct FailingReader {
        kind: io::ErrorKind,
    }

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(self.kind))
        }
    }

    impl Seek for FailingReader {
        fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
            Err(io::Error::from(self.kind))
        }
    }

    /// Test that open returns an archive-format error for non-7z input.
    #[test]
    fn rejects_non_archive_input() {
        let error = Archive::open(b"not a 7z archive").err().unwrap();
        assert!(matches!(
            error,
            Error::NoArchive | Error::Archive | Error::Data
        ));
    }

    /// Test that I/O errors from the upstream reader are preserved during open.
    #[test]
    fn open_reader_preserves_io_error_context() {
        let error = Archive::open_reader(FailingReader {
            kind: io::ErrorKind::PermissionDenied,
        })
        .err()
        .unwrap();

        assert_eq!(
            error,
            Error::Io {
                kind: io::ErrorKind::PermissionDenied,
                context: "open archive".to_string(),
            }
        );
    }

    /// Check the ends of the accepted range and a sum that wraps.
    #[test]
    fn file_range_must_be_inside_the_block() {
        assert!(is_in_block(1, 17, 18));
        assert!(is_in_block(18, 0, 18));
        assert!(!is_in_block(1, 18, 18));
        assert!(!is_in_block(1, usize::MAX, 18));
        assert!(!is_in_block(usize::MAX, 1, 18));
    }

    /// Confirm that `bit_u32` only reads entries if the defining bit is set.
    #[test]
    fn bit_u32_reads_only_defined_entries() {
        let mut defs = [0b1000_0000_u8];
        let mut vals = [0xDEAD_BEEF_u32, 0xCAFE_BABE_u32];
        let values = lzma_sdk_c_sys::CSzBitUi32s {
            Defs: defs.as_mut_ptr(),
            Vals: vals.as_mut_ptr(),
        };

        assert_eq!(bit_u32(&values, 0), Some(0xDEAD_BEEF));
        assert_eq!(bit_u32(&values, 1), None);
    }

    /// Confirm that `bit_ntfs_time` correctly combines high and low bits for NTFS times.
    #[test]
    fn bit_ntfs_time_combines_high_and_low_parts() {
        let mut defs = [0b1000_0000_u8];
        let mut vals = [
            lzma_sdk_c_sys::CNtfsFileTime {
                Low: 0x5566_7788,
                High: 0x1122_3344,
            },
            lzma_sdk_c_sys::CNtfsFileTime { Low: 0, High: 0 },
        ];
        let values = lzma_sdk_c_sys::CSzBitUi64s {
            Defs: defs.as_mut_ptr(),
            Vals: vals.as_mut_ptr(),
        };

        assert_eq!(bit_ntfs_time(&values, 0), Some(0x1122_3344_5566_7788));
        assert_eq!(bit_ntfs_time(&values, 1), None);
    }
}
