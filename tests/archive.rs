//! Opens a `.7z` archive in a process that has not used the SDK before.
//!
//! Tests in this file must not call the encoder, `crc32`, `Crc64` or the `.xz` decoder. They fill
//! the CRC tables for the whole process and would hide an archive reader that does not do it
//! itself.

use lzma_sdk::{Archive, Error};

/// An archive without files: only the 32-byte signature header.
const EMPTY_ARCHIVE: [u8; 32] = [
    b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, // signature
    0x00, 0x04, // format version
    0x8d, 0x9b, 0xd5, 0x0f, // CRC32 of the 20 bytes below
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // next header offset
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // next header size
    0x00, 0x00, 0x00, 0x00, // next header CRC32
];

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn empty_archive_opens() {
    let archive = Archive::open(&EMPTY_ARCHIVE).unwrap();

    assert!(archive.entries().is_empty());
}

#[cfg(not(feature = "sdk-9-20"))]
#[test]
fn wrong_header_crc_is_reported() {
    let mut data = EMPTY_ARCHIVE;
    data[8] ^= 1;

    assert_eq!(Archive::open(&data).err(), Some(Error::Crc));
}

#[cfg(feature = "sdk-9-20")]
#[test]
fn archives_are_unsupported() {
    assert!(matches!(
        Archive::open(&EMPTY_ARCHIVE),
        Err(Error::UnsupportedFeature(_))
    ));
}
