//! CRC32, CRC64 and SHA-256, calculated by the SDK.

use std::fmt;
use std::mem::MaybeUninit;

/// Sets up SHA-256 in the SDK.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
fn initialize_sha256() {
    lzma_sdk_c_sys::initialize_sha256();
}

/// Sets up SHA-256 in the SDK.
#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04", feature = "sdk-19-00"))]
fn initialize_sha256() {
    // Older versions need no setup.
}

/// Returns the CRC64 of `data`, see [`Crc64`].
pub fn crc64(data: &[u8]) -> u64 {
    let mut hasher = Crc64::new();
    hasher.update(data);
    hasher.finish()
}

/// Returns the SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finish()
}

/// CRC32 of data that arrives in pieces.
pub(crate) struct Crc32 {
    value: u32,
}

impl Crc32 {
    pub fn new() -> Self {
        crate::sdk::initialize_xz_crc_tables();
        Self { value: u32::MAX }
    }

    pub fn update(&mut self, data: &[u8]) {
        // SAFETY: `new` has set up the CRC tables, and `data` is valid for `data.len()` bytes.
        self.value =
            unsafe { lzma_sdk_c_sys::CrcUpdate(self.value, data.as_ptr().cast(), data.len()) };
    }

    pub fn finish(self) -> u32 {
        self.value ^ u32::MAX
    }
}

/// CRC64 of data that arrives in pieces. It is the same checksum as in `.xz` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crc64 {
    value: u64,
}

impl Crc64 {
    /// Creates a hasher for new data.
    pub fn new() -> Self {
        crate::sdk::initialize_xz_crc_tables();
        Self { value: u64::MAX }
    }

    /// Adds `data` to the checksum.
    pub fn update(&mut self, data: &[u8]) {
        // SAFETY: `data` is a valid, live slice for the duration of the FFI call.
        self.value =
            unsafe { lzma_sdk_c_sys::Crc64Update(self.value, data.as_ptr().cast(), data.len()) };
    }

    /// Returns the checksum of all data so far.
    pub fn finish(self) -> u64 {
        self.value ^ u64::MAX
    }
}

impl Default for Crc64 {
    fn default() -> Self {
        Self::new()
    }
}

/// SHA-256 of data that arrives in pieces.
pub struct Sha256 {
    state: lzma_sdk_c_sys::CSha256,
}

// SAFETY: The state holds no pointers to data. In SDK 26.00 a union member that only sets the
// alignment has a pointer type, and the function pointer refers to a static function.
#[cfg(feature = "sdk-26-00")]
unsafe impl Send for Sha256 {}

impl fmt::Debug for Sha256 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Sha256").finish_non_exhaustive()
    }
}

impl Sha256 {
    /// Creates a hasher for new data.
    pub fn new() -> Self {
        initialize_sha256();

        // SAFETY: We allocate zeroed state storage which is required by the SDK's init routine.
        let mut state = unsafe { MaybeUninit::<lzma_sdk_c_sys::CSha256>::zeroed().assume_init() };

        // SAFETY: `state` points to valid storage for the SDK hasher state and will be initialized by the SDK.
        unsafe {
            lzma_sdk_c_sys::Sha256_Init(&mut state);
        }
        Self { state }
    }

    /// Adds `data` to the digest. It is not buffered as a whole.
    pub fn update(&mut self, data: &[u8]) {
        // SAFETY: `self.state` is fully initialized and `data` is a valid slice for FFI duration.
        unsafe {
            lzma_sdk_c_sys::Sha256_Update(&mut self.state, data.as_ptr(), data.len());
        }
    }

    /// Returns the digest of all data so far.
    pub fn finish(mut self) -> [u8; 32] {
        let mut digest = [0_u8; 32];
        // SAFETY: `self.state` is initialized and `digest` points to 32 writable bytes.
        unsafe {
            lzma_sdk_c_sys::Sha256_Final(&mut self.state, digest.as_mut_ptr());
        }
        digest
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{crc64, sha256, Crc32, Crc64, Sha256};

    #[test]
    fn crc32_matches_known_vector() {
        let mut hasher = Crc32::new();
        hasher.update(b"1234");
        hasher.update(b"56789");
        assert_eq!(hasher.finish(), 0xcbf4_3926);
    }

    #[test]
    fn crc64_matches_incremental_digest() {
        let payload = b"checksum payload";
        let mut hasher = Crc64::new();
        hasher.update(&payload[..8]);
        hasher.update(&payload[8..]);
        assert_eq!(hasher.finish(), crc64(payload));
    }

    #[test]
    fn sha256_matches_known_vector() {
        let digest = sha256(b"abc");
        assert_eq!(
            digest,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[test]
    fn sha256_incremental_matches_one_shot() {
        let payload = b"split digest payload";
        let mut hasher = Sha256::new();
        hasher.update(&payload[..5]);
        hasher.update(&payload[5..]);
        assert_eq!(hasher.finish(), sha256(payload));
    }
}
