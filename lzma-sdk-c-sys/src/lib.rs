//! Raw bindings to the C code of the `LZMA SDK`, in the version that the Cargo feature selects.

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

// The SDK defines these functions in `LzmaEnc.c`, but has no header for them. `Lzma2Enc.c` declares
// them itself.
unsafe extern "C" {
    /// Starts an LZMA2 block that reads its input from `inStream`.
    ///
    /// The encoder keeps at least `keepWindowSize` bytes before the current position, so that a chunk
    /// up to this size can be stored without compression.
    ///
    /// # Safety
    ///
    /// `p` must be a live encoder with its properties set. `inStream` must stay valid until the next
    /// call that starts a stream, or until the encoder is destroyed. Both allocators must be the ones
    /// used for every other call on `p`.
    pub fn LzmaEnc_PrepareForLzma2(
        p: CLzmaEncHandle,
        inStream: *mut ISeqInStream,
        keepWindowSize: u32,
        alloc: *mut ISzAlloc,
        allocBig: *mut ISzAlloc,
    ) -> SRes;

    /// Codes one LZMA2 chunk without its header to `dest`.
    ///
    /// `destLen` is the size of `dest`, and the call sets it to the number of bytes written. If `dest`
    /// is too small, the call returns `SZ_ERROR_OUTPUT_EOF` and the input counts as coded.
    ///
    /// The call codes at most `*unpackSize` bytes and sets it to the number of bytes coded. The limit
    /// holds only if it is at least `kNumOpts + 300`: 4396 is enough for all SDK versions.
    /// `desiredPackSize` is the output size at which the chunk should end. It must not be 0, which
    /// turns both limits off in some versions.
    ///
    /// If `reInit` is not 0, the call first resets the coding state and the probabilities, as the
    /// first compressed chunk of a block needs. The dictionary stays.
    ///
    /// # Safety
    ///
    /// `LzmaEnc_PrepareForLzma2` must have succeeded on `p`. `dest` must be valid for `*destLen`
    /// bytes, and `destLen` and `unpackSize` must be valid for reads and writes.
    pub fn LzmaEnc_CodeOneMemBlock(
        p: CLzmaEncHandle,
        reInit: ::core::ffi::c_int,
        dest: *mut u8,
        destLen: *mut usize,
        desiredPackSize: u32,
        unpackSize: *mut u32,
    ) -> SRes;

    /// Returns a pointer to the first byte that is not coded yet. The bytes coded before are in front
    /// of it, up to the window size. The pointer is valid until the next call that codes data.
    ///
    /// # Safety
    ///
    /// `LzmaEnc_CodeOneMemBlock` must have been called on `p`.
    pub fn LzmaEnc_GetCurBuf(p: CLzmaEncHandle) -> *const u8;

    /// Saves the coding state, so that a chunk can be dropped with [`LzmaEnc_RestoreState`].
    ///
    /// # Safety
    ///
    /// `LzmaEnc_PrepareForLzma2` must have succeeded on `p`.
    pub fn LzmaEnc_SaveState(p: CLzmaEncHandle);

    /// Restores the coding state saved by [`LzmaEnc_SaveState`]. The input position does not change.
    ///
    /// # Safety
    ///
    /// `LzmaEnc_SaveState` must have been called on `p` after `LzmaEnc_PrepareForLzma2`.
    pub fn LzmaEnc_RestoreState(p: CLzmaEncHandle);
}

// `build.rs` adds these functions to the SDK.
unsafe extern "C" {
    /// Starts an LZMA stream that is coded with [`LzmaEncStep_Code`].
    ///
    /// # Safety
    ///
    /// `p` must be a live encoder with its properties set. `outStream` and `inStream` must stay valid
    /// until the next call that starts a stream, or until the encoder is destroyed. Both allocators
    /// must be the ones used for every other call on `p`.
    pub fn LzmaEncStep_Prepare(
        p: CLzmaEncHandle,
        outStream: *mut ISeqOutStream,
        inStream: *mut ISeqInStream,
        alloc: *mut ISzAlloc,
        allocBig: *mut ISzAlloc,
    ) -> SRes;

    /// Codes the next part of an LZMA stream: about 128 KiB of input, or 32 KiB with SDK 9.20.
    ///
    /// Sets `finished` to 1 when the stream has ended, and `processed` to the number of input bytes
    /// coded since the start of the stream. Calling it until the end gives the same bytes as
    /// `LzmaEnc_Encode`.
    ///
    /// # Safety
    ///
    /// `LzmaEncStep_Prepare` must have succeeded on `p`. `finished` and `processed` must be valid for
    /// writes.
    pub fn LzmaEncStep_Code(
        p: CLzmaEncHandle,
        finished: *mut ::core::ffi::c_int,
        processed: *mut u64,
    ) -> SRes;

    /// Prepares the encoder for input that ends in a flush.
    ///
    /// Without this call the encoder cannot go on after it has read the end of the input. The calls of
    /// `LzmaEnc_CodeOneMemBlock` that follow find no matches at the last bytes of the input: up to the
    /// number of fast bytes with a binary tree, or a few bytes with a hash chain.
    ///
    /// # Safety
    ///
    /// `LzmaEnc_PrepareForLzma2` must have succeeded on `p`, and since then the encoder must not have
    /// read the end of the input. The function must not be called again before [`LzmaEncFlush_Resume`]
    /// is called with 0 or the next stream is started.
    pub fn LzmaEncFlush_Begin(p: CLzmaEncHandle);

    /// Lets the encoder read more input after a flush.
    ///
    /// `flushing` is not 0 if this input ends in a flush too. The function reads from the input stream,
    /// and `LzmaEnc_CodeOneMemBlock` returns the error if that fails.
    ///
    /// # Safety
    ///
    /// [`LzmaEncFlush_Begin`] must have been called on `p` for the current stream, and the encoder must
    /// have coded all input up to the flush. After a call with 0 the function must not be called again
    /// before the next [`LzmaEncFlush_Begin`].
    pub fn LzmaEncFlush_Resume(p: CLzmaEncHandle, flushing: ::core::ffi::c_int);

    /// Changes `lc`, `lp` and `pb` and resets the coding state. The dictionary stays.
    ///
    /// If there is not enough memory, the call returns `SZ_ERROR_MEM` and changes nothing.
    ///
    /// # Safety
    ///
    /// `LzmaEnc_PrepareForLzma2` must have succeeded on `p`, and the encoder must have coded all input
    /// that it has read. `lc` must be at most 8, and `lp` and `pb` at most 4. `alloc` must be the
    /// allocator used for every other call on `p`.
    pub fn LzmaEncFlush_SetLcLpPb(
        p: CLzmaEncHandle,
        lc: ::core::ffi::c_uint,
        lp: ::core::ffi::c_uint,
        pb: ::core::ffi::c_uint,
        alloc: *mut ISzAlloc,
    ) -> SRes;

    /// Sets a function that can stop the encoder in the middle of a chunk.
    ///
    /// The encoder calls `isStopped` with `data` at every position where it looks for matches. When the
    /// function returns a value other than 0, the running `LzmaEnc_CodeOneMemBlock` returns
    /// `SZ_ERROR_PROGRESS` soon, or `SZ_ERROR_OUTPUT_EOF` if `dest` was too small. After that the
    /// encoder can only be destroyed. `None` removes the function.
    ///
    /// # Safety
    ///
    /// `p` must be a live encoder. `isStopped` must be safe to call with `data`, and must not unwind,
    /// until it is replaced or the encoder is destroyed.
    pub fn LzmaEncStop_Set(
        p: CLzmaEncHandle,
        isStopped: Option<unsafe extern "C" fn(data: *const c_void) -> ::core::ffi::c_int>,
        data: *const c_void,
    );
}

// `c/PhysMem.c`, which does not depend on the SDK.
unsafe extern "C" {
    /// Returns the amount of RAM in bytes, or 0 if it is not known.
    ///
    /// # Safety
    ///
    /// The function has no requirements. It can be called from any thread.
    pub fn LzmaSdkRs_GetPhysicalMemory() -> u64;
}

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
