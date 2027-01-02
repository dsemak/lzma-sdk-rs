//! Lists and extracts entries of small, partly damaged `.7z` archives.
#![cfg(not(feature = "sdk-9-20"))]

use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use lzma_sdk::{Archive, ArchiveLimits, Error};

const DATA: &[u8] = b"hello world, seven";

/// Unpacked data of [`bcj2_archive`].
const BCJ2_DATA: &[u8] = b"code\xe8\x00\x01\x00\x00tail";

/// Range coder stream of [`bcj2_archive`]. The code is equal to the first bound, which decodes a single
/// 1 bit and leaves 0.
const BCJ2_RANGE_CODER: [u8; 5] = [0, 0x7f, 0xff, 0xfc, 0];

/// Main stream of [`bcj2_archive`].
const BCJ2_MAIN: &[u8] = b"code\xe8tail";
/// Call stream of [`bcj2_archive`]: the big-endian target of the call, 0x100 bytes after its end at
/// offset 9.
const BCJ2_CALL: &[u8] = &[0, 0, 1, 9];

/// Folder with a BCJ2 coder.
const BCJ2: &[u8] = &[
    4, // Coders: three that store the data as is, then BCJ2 with 4 inputs and 1 output.
    1, 0, 1, 0, 1, 0, 0x14, 3, 3, 1, 0x1b, 4, 1, //
    5, 0, 4, 1, 3, 2, // Input and output of each bond.
    2, 6, 1, 0, // Inputs that read the packed streams.
];
/// Coder that stores the data as is.
const COPY: &[u8] = &[1, 1, 0];
/// LZMA coder with a 64 KiB dictionary.
const LZMA: &[u8] = &[1, 0x23, 3, 1, 1, 5, 0x5d, 0, 0, 1, 0];
/// Coder with an unknown method id.
const UNKNOWN: &[u8] = &[1, 1, 0x7f];

/// Encodes a number as in the archive header.
fn number(value: u64) -> Vec<u8> {
    let mut bytes = vec![0xff];
    bytes.extend_from_slice(&value.to_le_bytes());
    bytes
}

fn archive(packed: &[u8], header: &[u8]) -> Vec<u8> {
    let mut start = Vec::new();
    start.extend_from_slice(&(packed.len() as u64).to_le_bytes());
    start.extend_from_slice(&(header.len() as u64).to_le_bytes());
    start.extend_from_slice(&lzma_sdk::crc32(header).to_le_bytes());

    let mut archive = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
    archive.extend_from_slice(&lzma_sdk::crc32(&start).to_le_bytes());
    archive.extend_from_slice(&start);
    archive.extend_from_slice(packed);
    archive.extend_from_slice(header);
    archive
}

/// Builds a names property with a single entry name.
fn name(name: &str) -> Vec<u8> {
    let mut utf16 = vec![0];
    utf16.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
    utf16.extend_from_slice(&[0, 0]);

    let mut property = vec![0x11];
    property.extend(number(utf16.len() as u64));
    property.extend(utf16);
    property
}

/// Builds an archive with one file in each folder. No checksums of the data are stored.
///
/// `unpacked_sizes` has the sizes of all coders in all folders.
fn folders_archive(
    packed: &[&[u8]],
    folders: &[&[u8]],
    unpacked_sizes: &[u64],
    properties: &[u8],
) -> Vec<u8> {
    let count = number(folders.len() as u64);
    let mut header = vec![0x01, 0x04, 0x06, 0x00];
    header.extend(number(packed.len() as u64));
    header.push(0x09);
    for stream in packed {
        header.extend(number(stream.len() as u64));
    }
    header.extend_from_slice(&[0x00, 0x07, 0x0b]);
    header.extend(&count);
    header.push(0x00);
    header.extend(folders.concat());
    header.push(0x0c);
    for size in unpacked_sizes {
        header.extend(number(*size));
    }
    header.extend_from_slice(&[0x00, 0x08, 0x00, 0x00, 0x05]);
    header.extend(&count);
    header.extend_from_slice(properties);
    header.extend_from_slice(&[0x00, 0x00]);

    archive(&packed.concat(), &header)
}

/// Builds an archive with one file in each block.
///
/// `blocks` has the coder, the packed data and the unpacked size of each block.
fn blocks_archive(blocks: &[(&[u8], &[u8], u64)], properties: &[u8]) -> Vec<u8> {
    let packed: Vec<_> = blocks.iter().map(|(_, packed, _)| *packed).collect();
    let folders: Vec<_> = blocks.iter().map(|(coder, _, _)| *coder).collect();
    let unpacked_sizes: Vec<_> = blocks.iter().map(|(_, _, size)| *size).collect();
    folders_archive(&packed, &folders, &unpacked_sizes, properties)
}

/// Builds an archive with one BCJ2 block that unpacks to [`BCJ2_DATA`].
///
/// `unpacked_sizes` has the declared sizes of the jump, call and main streams and of the block.
fn bcj2_archive(unpacked_sizes: [u64; 4]) -> Vec<u8> {
    bcj2_archive_with_range_coder(unpacked_sizes, &BCJ2_RANGE_CODER)
}

fn bcj2_archive_with_range_coder(unpacked_sizes: [u64; 4], range_coder: &[u8]) -> Vec<u8> {
    folders_archive(
        &[BCJ2_MAIN, range_coder, BCJ2_CALL, &[]],
        &[BCJ2],
        &unpacked_sizes,
        &[],
    )
}

fn stored_archive() -> Vec<u8> {
    blocks_archive(&[(COPY, DATA, DATA.len() as u64)], &name("a"))
}

fn damaged_archive(unpacked_size: u64) -> Vec<u8> {
    blocks_archive(&[(LZMA, &[0xff; 18], unpacked_size)], &name("a"))
}

/// Builds an archive with an empty file, the file `a`, a directory and the file `b`. Both files with
/// data are in one block.
///
/// `sizes` has the unpacked sizes of `a` and of the block.
fn solid_archive(coder: &[u8], packed: &[u8], sizes: [u64; 2], checksums: [u32; 2]) -> Vec<u8> {
    let mut header = vec![0x01, 0x04, 0x06, 0x00, 0x01, 0x09];
    header.extend(number(packed.len() as u64));
    header.extend_from_slice(&[0x00, 0x07, 0x0b, 0x01, 0x00]);
    header.extend_from_slice(coder);
    header.push(0x0c);
    header.extend(number(sizes[1]));
    // Two files in the block, the size of the first one, and the checksums of both.
    header.extend_from_slice(&[0x00, 0x08, 0x0d, 0x02, 0x09]);
    header.extend(number(sizes[0]));
    header.extend_from_slice(&[0x0a, 0x01]);
    header.extend(checksums.iter().flat_map(|crc| crc.to_le_bytes()));
    // Of the four entries, the first and the third have no data. The first is a file.
    header.extend_from_slice(&[0x00, 0x00, 0x05, 0x04, 0x0e, 0x01, 0xa0, 0x0f, 0x01, 0x80]);
    header.extend(name("empty\0a\0dir\0b"));
    header.extend_from_slice(&[0x00, 0x00]);

    archive(packed, &header)
}

/// Reader that calls `hook` before each read. `hook` may return a result to use instead.
struct HookReader<F> {
    inner: Cursor<Vec<u8>>,
    hook: F,
}

impl<F: FnMut(&mut [u8]) -> Option<io::Result<usize>>> Read for HookReader<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match (self.hook)(buf) {
            Some(result) => result,
            None => self.inner.read(buf),
        }
    }
}

impl<F> Seek for HookReader<F> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn open_hooked<F>(data: Vec<u8>, hook: F) -> Result<Archive, Error>
where
    F: FnMut(&mut [u8]) -> Option<io::Result<usize>> + Send + 'static,
{
    Archive::open_reader(HookReader {
        inner: Cursor::new(data),
        hook,
    })
}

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

#[test]
fn stored_file_is_listed_and_extracted() {
    let data = blocks_archive(
        &[(COPY, DATA, DATA.len() as u64)],
        &name("d\u{e9}j\u{1f600}"),
    );
    let mut archive = Archive::open(&data).unwrap();

    assert_eq!(archive.entries().len(), 1);
    assert_eq!(archive.entries()[0].name, "d\u{e9}j\u{1f600}");
    assert_eq!(archive.entries()[0].unpacked_size, DATA.len() as u64);
    assert_eq!(archive.read_file(0).unwrap(), DATA);
    assert_eq!(archive.read_file(0).unwrap(), DATA);
}

#[test]
fn debug_output_has_no_names_or_data() {
    let data = blocks_archive(&[(COPY, DATA, DATA.len() as u64)], &name("secret"));
    let limits = ArchiveLimits::new().max_entries(5);
    let mut archive = Archive::open_with_limits(&data, limits).unwrap();
    assert_eq!(archive.read_file(0).unwrap(), DATA);
    assert_eq!(
        format!("{archive:?}"),
        format!("Archive {{ entry_count: 1, limits: {limits:?}, .. }}")
    );
}

#[test]
fn archive_can_change_threads() {
    let coder: [&[u8]; 2] = [COPY, COPY];
    let blocks = coder.map(|coder| (coder, DATA, DATA.len() as u64));
    let mut archive = Archive::open(&blocks_archive(&blocks, &[])).unwrap();
    assert_eq!(archive.read_file(0).unwrap(), DATA);

    // The other thread uses the cached block, replaces it and frees everything.
    thread::spawn(move || {
        for index in [0, 1] {
            assert_eq!(archive.read_file(index).unwrap(), DATA);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn archive_without_names_has_empty_names() {
    let data = blocks_archive(&[(COPY, DATA, DATA.len() as u64)], &[]);
    let mut archive = Archive::open(&data).unwrap();

    assert_eq!(archive.entries()[0].name, "");
    assert_eq!(archive.read_file(0).unwrap(), DATA);
}

#[test]
fn empty_names_property_is_rejected() {
    let data = blocks_archive(&[(COPY, DATA, DATA.len() as u64)], &[0x11, 0x01, 0x00]);

    assert_eq!(Archive::open(&data).err(), Some(Error::Archive));
}

#[test]
fn entries_of_a_solid_block_are_extracted() {
    let (a, b) = DATA.split_at(5);
    let size = DATA.len() as u64;
    let checksums = [lzma_sdk::crc32(a), lzma_sdk::crc32(b)];
    let data = solid_archive(COPY, DATA, [5, size], checksums);
    let mut archive = Archive::open(&data).unwrap();

    let entries: Vec<_> = archive
        .entries()
        .iter()
        .map(|entry| (entry.name.as_str(), entry.is_dir, entry.unpacked_size))
        .collect();
    assert_eq!(
        entries,
        [
            ("empty", false, 0),
            ("a", false, 5),
            ("dir", true, 0),
            ("b", false, size - 5)
        ]
    );
    for (index, expected) in [
        (3, Ok(b)),
        (0, Ok(&[][..])),
        (2, Err(Error::Param)),
        (4, Err(Error::Param)),
        (1, Ok(a)),
        (3, Ok(b)),
    ] {
        assert_eq!(
            archive.read_file(index),
            expected.map(<[u8]>::to_vec),
            "{index}"
        );
    }

    // The limit is for the block, so it also stops the small file, but not the one without data.
    let limits = ArchiveLimits::new().max_block_size(size - 1);
    let mut archive = Archive::open_with_limits(&data, limits).unwrap();
    assert_eq!(archive.read_file(1), Err(Error::Mem));
    assert_eq!(archive.read_file(0).unwrap(), b"");
}

#[test]
fn damaged_block_fails_for_each_of_its_files() {
    let data = solid_archive(LZMA, &[0xff; 18], [5, 4096], [0, 0]);
    let mut archive = Archive::open(&data).unwrap();

    for index in [1, 3, 1] {
        assert_eq!(archive.read_file(index), Err(Error::Data), "{index}");
    }
}

#[test]
fn wrong_checksum_fails_only_for_its_file() {
    let (a, b) = DATA.split_at(5);
    let checksums = [lzma_sdk::crc32(a), !lzma_sdk::crc32(b)];
    let data = solid_archive(COPY, DATA, [5, DATA.len() as u64], checksums);
    let mut archive = Archive::open(&data).unwrap();

    for _ in 0..2 {
        assert_eq!(archive.read_file(3), Err(Error::Crc));
        assert_eq!(archive.read_file(1).unwrap(), a);
    }
}

/// Changes each header byte, with a valid header checksum, and reads whatever still opens.
#[test]
fn changed_headers_do_not_crash() {
    let size = DATA.len() as u64;
    let limits = ArchiveLimits::new()
        .max_entries(1000)
        .max_block_size(1 << 16);
    let archives = [
        stored_archive(),
        damaged_archive(4096),
        bcj2_archive([0, 4, 9, BCJ2_DATA.len() as u64]),
        solid_archive(COPY, DATA, [5, size], [0, 0]),
    ];
    for data in archives {
        let packed_len = usize::try_from(u64::from_le_bytes(data[12..20].try_into().unwrap()));
        let (packed, header) = data[32..].split_at(packed_len.unwrap());
        for position in 0..header.len() {
            let byte = header[position];
            for value in [0, 1, 0x11, 0x7f, 0x80, 0xff, byte ^ 1, byte.wrapping_add(1)] {
                let mut header = header.to_vec();
                header[position] = value;
                let opened = Archive::open_with_limits(&archive(packed, &header), limits);
                if let Ok(mut archive) = opened {
                    for index in 0..archive.entries().len() {
                        if let Ok(file) = archive.read_file(index) {
                            assert_eq!(file.len() as u64, archive.entries()[index].unpacked_size);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn truncated_archive_is_rejected() {
    let data = stored_archive();
    for len in 0..data.len() {
        assert!(Archive::open(&data[..len]).is_err(), "{len}");
    }
}

#[test]
fn short_reads_give_the_whole_header_and_file() {
    /// Reader that returns at most 1000 bytes per call.
    struct ShortReader(Cursor<Vec<u8>>);

    impl Read for ShortReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len().min(1000);
            self.0.read(&mut buf[..len])
        }
    }

    impl Seek for ShortReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }

    // The header and the file are both larger than the lookahead buffer.
    let long_name = "n".repeat(200_000);
    let file: Vec<u8> = (0..600_000_u32).map(|i| (i % 251) as u8).collect();
    let data = blocks_archive(&[(COPY, &file, file.len() as u64)], &name(&long_name));

    let mut archive = Archive::open_reader(ShortReader(Cursor::new(data))).unwrap();
    assert!(archive.entries()[0].name == long_name);
    assert!(archive.read_file(0).unwrap() == file);
}

#[test]
fn damaged_file_fails_on_every_read() {
    for unpacked_size in [4096, 1 << 40] {
        let mut archive = Archive::open(&damaged_archive(unpacked_size)).unwrap();

        let first = archive.read_file(0).unwrap_err();
        assert!(matches!(first, Error::Data | Error::Mem), "{first:?}");
        assert_eq!(archive.read_file(0), Err(first));
    }
}

#[test]
fn read_can_be_repeated_after_an_io_error() {
    let fail = Arc::new(AtomicBool::new(false));
    let hook_fail = Arc::clone(&fail);
    let data = blocks_archive(&[(COPY, DATA, DATA.len() as u64), (UNKNOWN, &[], 1)], &[]);
    let mut archive = open_hooked(data, move |_| {
        hook_fail
            .load(Ordering::Relaxed)
            .then(|| Err(ErrorKind::TimedOut.into()))
    })
    .unwrap();
    let io_error = Error::Io {
        kind: ErrorKind::TimedOut,
        context: "extract archive entry".to_string(),
    };

    fail.store(true, Ordering::Relaxed);
    assert_eq!(archive.read_file(0), Err(io_error));
    // The unknown method is rejected before any read, so the old I/O error must not come back.
    assert_eq!(archive.read_file(1), Err(Error::Unsupported));

    fail.store(false, Ordering::Relaxed);
    assert_eq!(archive.read_file(0).unwrap(), DATA);
}

#[test]
fn reader_that_reports_too_many_bytes_is_rejected() {
    let error = open_hooked(stored_archive(), |buf| Some(Ok(buf.len() + 1)))
        .err()
        .unwrap();
    assert_eq!(
        error,
        Error::Io {
            kind: ErrorKind::InvalidData,
            context: "open archive".to_string(),
        }
    );

    let lie = Arc::new(AtomicBool::new(false));
    let hook_lie = Arc::clone(&lie);
    let mut archive = open_hooked(stored_archive(), move |buf| {
        hook_lie
            .load(Ordering::Relaxed)
            .then(|| Ok(buf.len() + 4096))
    })
    .unwrap();
    lie.store(true, Ordering::Relaxed);
    assert_eq!(
        archive.read_file(0),
        Err(Error::Io {
            kind: ErrorKind::InvalidData,
            context: "extract archive entry".to_string(),
        })
    );
}

#[test]
fn reader_gets_a_zeroed_buffer() {
    // Freed blocks with a marker, so that a buffer from `malloc` is likely to have old data.
    drop((0..2000).map(|_| vec![0x5a_u8; 128]).collect::<Vec<_>>());

    let dirty = Arc::new(AtomicUsize::new(0));
    let hook_dirty = Arc::clone(&dirty);
    let mut archive = open_hooked(stored_archive(), move |buf| {
        let nonzero = buf.iter().filter(|byte| **byte != 0).count();
        hook_dirty.fetch_add(nonzero, Ordering::Relaxed);
        None
    })
    .unwrap();
    archive.read_file(0).unwrap();

    assert_eq!(dirty.load(Ordering::Relaxed), 0);
}

#[test]
fn interrupted_reads_are_retried() {
    let mut interrupt = false;
    let mut archive = open_hooked(stored_archive(), move |_| {
        interrupt = !interrupt;
        interrupt.then(|| Err(ErrorKind::Interrupted.into()))
    })
    .unwrap();

    assert_eq!(archive.read_file(0).unwrap(), DATA);
}

#[test]
fn reader_panic_reaches_the_caller() {
    let payload =
        panic::catch_unwind(|| open_hooked(stored_archive(), |_| panic!("broken reader")))
            .err()
            .unwrap();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"broken reader"));

    let fail = Arc::new(AtomicBool::new(false));
    let hook_fail = Arc::clone(&fail);
    let mut archive = open_hooked(stored_archive(), move |_| {
        assert!(!hook_fail.load(Ordering::Relaxed), "broken reader");
        None
    })
    .unwrap();

    fail.store(true, Ordering::Relaxed);
    assert!(panic::catch_unwind(AssertUnwindSafe(|| archive.read_file(0))).is_err());

    fail.store(false, Ordering::Relaxed);
    assert_eq!(archive.read_file(0).unwrap(), DATA);
}

#[test]
fn seek_failures_reach_the_caller() {
    /// Reader with a `Seek` that gives the result of a function.
    struct SeekReader(fn() -> io::Result<u64>);

    impl Read for SeekReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }

    impl Seek for SeekReader {
        fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
            (self.0)()
        }
    }

    let error = Archive::open_reader(SeekReader(|| Err(ErrorKind::TimedOut.into())))
        .err()
        .unwrap();
    assert_eq!(
        error,
        Error::Io {
            kind: ErrorKind::TimedOut,
            context: "open archive".to_string(),
        }
    );

    let payload =
        panic::catch_unwind(|| Archive::open_reader(SeekReader(|| panic!("broken seek"))))
            .err()
            .unwrap();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"broken seek"));
}

#[test]
fn reader_is_dropped_with_the_archive() {
    let owner = Arc::new(());

    let held = Arc::clone(&owner);
    let archive = open_hooked(stored_archive(), move |_| {
        let _held = &held;
        None
    })
    .unwrap();
    assert_eq!(Arc::strong_count(&owner), 2);
    drop(archive);
    assert_eq!(Arc::strong_count(&owner), 1);

    let held = Arc::clone(&owner);
    let result = open_hooked(b"not an archive".repeat(4), move |_| {
        let _held = &held;
        None
    });
    assert!(result.is_err());
    assert_eq!(Arc::strong_count(&owner), 1);
}

#[test]
fn entry_limit_is_checked_on_open() {
    let blocks: [(&[u8], &[u8], u64); 2] = [(COPY, DATA, 18), (COPY, DATA, 18)];
    let data = blocks_archive(&blocks, &[]);

    let limits = ArchiveLimits::new().max_entries(2);
    assert!(Archive::open_with_limits(&data, limits).is_ok());
    let limits = ArchiveLimits::new().max_entries(1);
    assert_eq!(
        Archive::open_with_limits(&data, limits).err(),
        Some(Error::Mem)
    );
}

#[test]
fn block_size_limit_is_checked_on_read() {
    let data = stored_archive();
    let size = DATA.len() as u64;

    let limits = ArchiveLimits::new().max_block_size(size);
    let mut archive = Archive::open_with_limits(&data, limits).unwrap();
    assert_eq!(archive.read_file(0).unwrap(), DATA);

    let limits = ArchiveLimits::new().max_block_size(size - 1);
    let mut archive = Archive::open_with_limits(&data, limits).unwrap();
    assert_eq!(archive.read_file(0), Err(Error::Mem));
}

#[test]
fn block_size_limit_covers_bcj2_buffers() {
    let size = BCJ2_DATA.len() as u64;
    let limits = ArchiveLimits::new().max_block_size(size);
    let read = |unpacked_sizes, limits| {
        Archive::open_with_limits(&bcj2_archive(unpacked_sizes), limits)
            .unwrap()
            .read_file(0)
    };

    assert_eq!(read([0, 4, 9, size], limits).unwrap(), BCJ2_DATA);

    let too_large = [
        [4096, 4, 9, size],
        [size, size, 9, size],
        [0, 4, 9, size + 1],
    ];
    for unpacked_sizes in too_large {
        assert_eq!(read(unpacked_sizes, limits), Err(Error::Mem));
    }

    let limits = ArchiveLimits::new().max_block_size(u64::MAX);
    assert_eq!(read([0, u64::MAX, 9, size], limits), Err(Error::Mem));
}

#[test]
fn block_size_limit_covers_the_bcj2_range_coder_stream() {
    let size = BCJ2_DATA.len() as u64;
    let limits = ArchiveLimits::new().max_block_size(size);
    let read = |range_coder_size, limits| {
        let mut range_coder = BCJ2_RANGE_CODER.to_vec();
        range_coder.resize(range_coder_size, 0);
        let data = bcj2_archive_with_range_coder([0, 4, 9, size], &range_coder);
        Archive::open_with_limits(&data, limits)
            .unwrap()
            .read_file(0)
    };

    let largest = BCJ2_DATA.len() + 5;
    // The SDK reads the whole stream and then finds bytes that the block does not use.
    assert_eq!(read(largest, limits), Err(Error::Data));
    assert_eq!(read(largest + 1, limits), Err(Error::Mem));
    assert_eq!(read(largest + 1, ArchiveLimits::new()), Err(Error::Data));
}

#[test]
fn block_size_limit_uses_the_streams_of_the_bcj2_block() {
    let size = BCJ2_DATA.len() as u64;
    let stored = [7; BCJ2_DATA.len()];
    let read = |range_coder: &[u8]| {
        let data = folders_archive(
            &[&stored, BCJ2_MAIN, range_coder, BCJ2_CALL, &[]],
            &[COPY, BCJ2],
            &[size, 0, 4, 9, size],
            &[],
        );
        let limits = ArchiveLimits::new().max_block_size(size);
        let mut archive = Archive::open_with_limits(&data, limits).unwrap();
        assert_eq!(archive.read_file(0).unwrap(), stored);
        archive.read_file(1)
    };

    assert_eq!(read(&BCJ2_RANGE_CODER).unwrap(), BCJ2_DATA);
    assert_eq!(read(&[0; BCJ2_DATA.len() + 6]), Err(Error::Mem));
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
