//! Props for `Xz_Encode`, whose output the tests compare with that of the encoder.

use crate::error::{Error, Result};
#[cfg(not(feature = "sdk-9-20"))]
use crate::xz::header::filter_id;
#[cfg(feature = "sdk-9-20")]
use crate::xz::Check;
#[cfg(not(feature = "sdk-9-20"))]
use crate::Filter;

use super::Options;

/// Options for `Xz_Encode`.
#[cfg(feature = "sdk-16-04")]
#[derive(Debug)]
pub(crate) struct RawProps {
    lzma2_props: lzma_sdk_c_sys::CLzma2EncProps,
    filter_props: Option<lzma_sdk_c_sys::CXzFilterProps>,
    check_id: u32,
}

#[cfg(feature = "sdk-16-04")]
impl RawProps {
    /// Calls `f` with the SDK structure, which is valid only during the call.
    pub(crate) fn with_raw<R>(&self, f: impl FnOnce(*const lzma_sdk_c_sys::CXzProps) -> R) -> R {
        let mut props = std::mem::MaybeUninit::<lzma_sdk_c_sys::CXzProps>::zeroed();

        // SAFETY: `props` is valid storage for the SDK to initialize with defaults.
        unsafe {
            lzma_sdk_c_sys::XzProps_Init(props.as_mut_ptr());
        }

        // SAFETY: `XzProps_Init` populated the struct with valid defaults.
        let mut props = unsafe { props.assume_init() };
        props.lzma2Props = &self.lzma2_props;
        props.filterProps = match &self.filter_props {
            Some(filter_props) => filter_props,
            None => std::ptr::null(),
        };
        props.checkId = self.check_id;

        f(&props)
    }
}

impl Options {
    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// Fails if `Xz_Encode` of this SDK version does not have an option, even if
    /// [`Encoder`](crate::Encoder) supports it.
    #[cfg(feature = "sdk-9-20")]
    pub(crate) fn to_raw_props(&self) -> Result<lzma_sdk_c_sys::CLzma2EncProps> {
        if self.check != Check::Crc32 {
            return Err(Error::UnsupportedFeature(
                "custom XZ checks require sdk-16-04 or newer".into(),
            ));
        }

        if !self.filters.is_empty() {
            return Err(Error::UnsupportedFeature(
                "custom XZ filters require sdk-16-04 or newer".into(),
            ));
        }

        if self.block_size.is_some()
            || self.num_thread_groups.is_some()
            || self.num_total_threads.is_some()
            || self.num_block_threads_reduced.is_some()
            || self.num_block_threads_max.is_some()
            || self.force_write_sizes_in_header
            || self.reduce_size.is_some()
        {
            return Err(Error::UnsupportedFeature(
                "advanced XZ props require sdk-19-00 or newer".into(),
            ));
        }

        self.lzma2.to_raw_props()
    }

    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// Fails if `Xz_Encode` of this SDK version does not have an option, even if
    /// [`Encoder`](crate::Encoder) supports it.
    #[cfg(feature = "sdk-16-04")]
    pub(crate) fn to_raw_props(&self) -> Result<RawProps> {
        if self.block_size.is_some()
            || self.num_thread_groups.is_some()
            || self.num_total_threads.is_some()
            || self.num_block_threads_reduced.is_some()
            || self.num_block_threads_max.is_some()
            || self.force_write_sizes_in_header
            || self.reduce_size.is_some()
        {
            return Err(Error::UnsupportedFeature(
                "advanced XZ props require sdk-19-00 or newer".into(),
            ));
        }

        Ok(RawProps {
            lzma2_props: self.lzma2.to_raw_props()?,
            filter_props: self.to_filter_props()?,
            check_id: self.check.id().into(),
        })
    }

    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// Fails if there is more than one filter, even though [`Encoder`](crate::Encoder) supports it.
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    pub(crate) fn to_raw_props(&self) -> Result<lzma_sdk_c_sys::CXzProps> {
        let mut props = self.to_raw_props_without_filters()?;
        if let Some(filter_props) = self.to_filter_props()? {
            props.filterProps = filter_props;
        }
        Ok(props)
    }

    /// Returns the filter for `Xz_Encode`, which takes only one.
    #[cfg(not(feature = "sdk-9-20"))]
    fn to_filter_props(&self) -> Result<Option<lzma_sdk_c_sys::CXzFilterProps>> {
        let filter = match self.filters.as_slice() {
            [] => return Ok(None),
            [filter] => *filter,
            _ => {
                return Err(Error::UnsupportedFeature(
                    "the raw XZ props have room for only one filter".into(),
                ));
            }
        };
        filter.check()?;

        let (delta, ip) = match filter {
            Filter::Delta { distance } => (distance, 0),
            Filter::Branch { start_offset, .. } => (0, start_offset),
        };
        Ok(Some(lzma_sdk_c_sys::CXzFilterProps {
            id: filter_id(filter).into(),
            delta,
            ip,
            ipDefined: (ip != 0).into(),
        }))
    }
}
