#![deny(unsafe_op_in_unsafe_fn)]
#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

include!(concat!("bindings/", env!("LZMA_SDK_C_SYS_BINDINGS")));

use std::ffi::c_void;
use std::ptr;
use std::sync::Once;

pub const SDK_VERSION: &str = env!("LZMA_SDK_C_SYS_VERSION");

#[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
type AllocCallbackPtr = *mut c_void;
#[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
type AllocCallbackPtr = *const ISzAlloc;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

unsafe extern "C" fn default_sz_alloc(_p: AllocCallbackPtr, size: usize) -> *mut c_void {
    if size == 0 {
        return ptr::null_mut();
    }

    // SAFETY: `malloc` allocates `size` bytes and returns a pointer owned by the caller.
    unsafe { malloc(size) }
}

unsafe extern "C" fn default_sz_free(_p: AllocCallbackPtr, address: *mut c_void) {
    if address.is_null() {
        return;
    }

    // SAFETY: `address` came from `default_sz_alloc`, which delegates to `malloc`.
    unsafe { free(address) }
}

static DEFAULT_ALLOC: ISzAlloc = ISzAlloc {
    Alloc: Some(default_sz_alloc),
    Free: Some(default_sz_free),
};

pub fn default_alloc() -> *mut ISzAlloc {
    (&raw const DEFAULT_ALLOC).cast_mut()
}

pub fn initialize_xz_crc_tables() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: The SDK documents these initializers as one-time global table setup.
        unsafe {
            CrcGenerateTable();
            Crc64GenerateTable();
        }
    });
}

#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
pub fn initialize_sha256() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        unsafe {
            // SAFETY: The SDK documents this initializer as process-wide setup for SHA-256 dispatch.
            Sha256Prepare();
        }
    });
}

/// Frees memory allocated by the SDK default allocator.
///
/// # Safety
///
/// `address` must either be null or point to memory that was allocated by the
/// SDK through [`default_alloc`]. Passing any other pointer is undefined behavior.
pub unsafe fn free_with_default_alloc(address: *mut c_void) {
    if address.is_null() {
        return;
    }

    // SAFETY: `address` must have been allocated by the SDK through `default_alloc`.
    unsafe {
        default_sz_free(ptr::null_mut(), address);
    }
}

#[cfg(all(
    test,
    any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00")
))]
mod tests {
    use std::mem::MaybeUninit;

    use super::{CLzma2DecMtProps, CXzDecMtProps, Lzma2DecMtProps_Init, XzDecMtProps_Init};

    // The patterns have no `..`, so the test does not compile if the bindings have fields that the
    // compiled C structs do not.
    #[test]
    fn decoder_props_have_only_single_thread_fields() {
        let mut props = MaybeUninit::<CXzDecMtProps>::zeroed();
        // SAFETY: `props` is valid storage, and zero is valid for every field.
        let props = unsafe {
            XzDecMtProps_Init(props.as_mut_ptr());
            props.assume_init()
        };
        let CXzDecMtProps {
            inBufSize_ST,
            outStep_ST,
            ignoreErrors,
        } = props;
        assert_ne!(inBufSize_ST, 0);
        assert_ne!(outStep_ST, 0);
        assert_eq!(ignoreErrors, 0);

        let mut props = MaybeUninit::<CLzma2DecMtProps>::zeroed();
        // SAFETY: `props` is valid storage, and zero is valid for every field.
        let props = unsafe {
            Lzma2DecMtProps_Init(props.as_mut_ptr());
            props.assume_init()
        };
        let CLzma2DecMtProps {
            inBufSize_ST,
            outStep_ST,
        } = props;
        assert_ne!(inBufSize_ST, 0);
        assert_ne!(outStep_ST, 0);
    }
}

#[cfg(test)]
mod binding_tests {
    use super::{
        CrcCalc, ELzmaStatus, LzmaCompress, LzmaUncompress, SizeT, LZMA_PROPS_SIZE, SZ_OK,
    };

    #[test]
    fn enums_are_signed_only_with_msvc() {
        assert_eq!(ELzmaStatus::MIN != 0, cfg!(target_env = "msvc"));
    }

    // With 32-bit x86 MSVC the tests below do not link if the calling conventions are wrong.
    #[test]
    fn one_call_functions_restore_the_input() {
        let input = b"one call functions ".repeat(50);
        let mut compressed = [0_u8; 2048];
        let mut compressed_len: SizeT = compressed.len();
        let mut props = [0_u8; LZMA_PROPS_SIZE as usize];
        let mut props_len: SizeT = props.len();
        // SAFETY: Every pointer refers to a live buffer of the length passed with it.
        let result = unsafe {
            LzmaCompress(
                compressed.as_mut_ptr(),
                &mut compressed_len,
                input.as_ptr(),
                input.len(),
                props.as_mut_ptr(),
                &mut props_len,
                5,
                1 << 16,
                3,
                0,
                2,
                32,
                1,
            )
        };
        assert_eq!(result, SZ_OK as i32);

        let mut output = vec![0_u8; input.len()];
        let mut output_len: SizeT = output.len();
        // SAFETY: Every pointer refers to a live buffer of the length passed with it.
        let result = unsafe {
            LzmaUncompress(
                output.as_mut_ptr(),
                &mut output_len,
                compressed.as_ptr(),
                &mut compressed_len,
                props.as_ptr(),
                props_len,
            )
        };
        assert_eq!(result, SZ_OK as i32);
        assert_eq!(output_len, input.len());
        assert_eq!(output, input);
    }

    #[test]
    fn crc_calc_returns_the_known_value() {
        super::initialize_xz_crc_tables();
        // SAFETY: The pointer and length describe a live string, and the CRC table is ready.
        let crc = unsafe { CrcCalc(b"123456789".as_ptr().cast(), 9) };
        assert_eq!(crc, 0xCBF4_3926);
    }
}
