//! The `LZMA2` encoder of the SDK, which compresses in one call and checks the properties.

use crate::coder::{FilterCoder, LzmaEnc};
use crate::error::{map_status, Error, Result};
use crate::sdk::alloc;
use crate::Lzma2Property;

/// Wrapper for the `LZMA2` encoder handle.
pub(super) struct EncoderHandle {
    handle: lzma_sdk_c_sys::CLzma2EncHandle,
}

impl EncoderHandle {
    /// Creates a new `LZMA2` encoder handle with the given options.
    ///
    /// # Errors
    ///
    /// Returns an error if there is not enough memory or the SDK does not accept the options.
    pub(super) fn new(props: &lzma_sdk_c_sys::CLzma2EncProps) -> Result<Self> {
        // SAFETY: The allocator pointers come from the SDK and remain valid for the process lifetime.
        let handle = unsafe { lzma_sdk_c_sys::Lzma2Enc_Create(alloc(), alloc()) };

        if handle.is_null() {
            return Err(Error::Mem);
        }

        let encoder = Self { handle };
        // SAFETY: `handle` is a live SDK encoder and `props` points to a valid props struct.
        let code = unsafe { lzma_sdk_c_sys::Lzma2Enc_SetProps(handle, props) };
        if code != lzma_sdk_c_sys::SZ_OK as i32 {
            return Err(map_status(code));
        }

        Ok(encoder)
    }

    /// Returns the SDK encoder, which lives as long as `self`.
    pub(super) fn handle(&self) -> lzma_sdk_c_sys::CLzma2EncHandle {
        self.handle
    }

    /// Returns the property byte for the options of the encoder.
    pub(super) fn property(&self) -> Lzma2Property {
        // SAFETY: `self.handle` is a live SDK encoder that has its properties.
        Lzma2Property::new(unsafe { lzma_sdk_c_sys::Lzma2Enc_WriteProperties(self.handle) })
    }
}

impl Drop for EncoderHandle {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was created by `Lzma2Enc_Create` and is owned by this wrapper.
        unsafe {
            lzma_sdk_c_sys::Lzma2Enc_Destroy(self.handle);
        }
    }
}

/// Fills in the automatic values.
pub(super) fn normalize(props: &mut lzma_sdk_c_sys::CLzma2EncProps) {
    // SAFETY: `props` is a valid props struct.
    unsafe { lzma_sdk_c_sys::Lzma2EncProps_Normalize(props) };
}

/// Checks that the SDK accepts `props`. This needs much less memory than an encoder.
pub(crate) fn check_props(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> Result<()> {
    EncoderHandle::new(&props)?;
    normalize(&mut props);
    LzmaEnc::new(&props.lzmaProps, FilterCoder::encoder(&[])?)?;
    Ok(())
}

/// Returns the dictionary size that the encoder uses with `props`. A size hint can change it.
pub(crate) fn effective_dict_size(mut props: lzma_sdk_c_sys::CLzma2EncProps) -> u32 {
    normalize(&mut props);
    // SAFETY: `props` is a valid props struct.
    unsafe { lzma_sdk_c_sys::LzmaEncProps_GetDictSize(&props.lzmaProps) }
}

#[cfg(test)]
mod tests {
    use super::EncoderHandle;
    use crate::lzma2::testing::normal_options;
    use crate::{Lzma2Options, LzmaOptions, Preset};

    /// Returns the dictionary size of a property byte, as the format defines it.
    fn dict_size_of(property: u8) -> u32 {
        match property {
            40 => u32::MAX,
            _ => (2 | u32::from(property & 1)) << (property / 2 + 11),
        }
    }

    #[test]
    fn the_property_has_the_dictionary_of_the_preset() {
        for level in 0..=Preset::MAX_LEVEL {
            for is_extreme in [false, true] {
                let preset = Preset::new(level).unwrap().with_extreme(is_extreme);
                let props = Lzma2Options::from_preset(preset).to_raw_props().unwrap();
                // Unlike `Encoder` this does not allocate the dictionary.
                let property = EncoderHandle::new(&props).unwrap().property();
                assert_eq!(
                    dict_size_of(property.raw()),
                    LzmaOptions::from_preset(preset).dict_size(),
                    "{preset:?}"
                );
            }
        }
    }

    #[test]
    fn the_property_has_room_for_every_dictionary() {
        for size in [4096, 4097, 6145, (1 << 23) + 1, LzmaOptions::MAX_DICT_SIZE] {
            let props = normal_options(size).to_raw_props().unwrap();
            let property = EncoderHandle::new(&props).unwrap().property().raw();
            assert!(dict_size_of(property) >= size, "{size}");
            assert!(property == 0 || dict_size_of(property - 1) < size, "{size}");
        }
    }
}
