//! Typed `XZ` encoder options and builder helpers.
//!
//! The wrapper combines nested `LZMA2` options with container-level integrity checks, optional
//! filters, and newer SDK threading controls when available.

use std::num::NonZeroU32;

#[cfg(any(test, not(feature = "sdk-26-00")))]
use crate::error::Error;
use crate::error::Result;
use crate::lzma2::{effective_dict_size, stream_decoder_memory};
use crate::{Filter, Lzma2Options, Preset};

use super::container::{check_size, MAX_CHECK_ID};
use super::encoder;

/// Integrity check used by the `XZ` container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Disable integrity checks.
    None,
    /// Use CRC32 integrity checks.
    Crc32,
    /// Use CRC64 integrity checks.
    Crc64,
    /// Use SHA-256 integrity checks.
    Sha256,
}

impl Check {
    /// Returns the check ID that the `.xz` format uses for this check.
    pub fn id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Crc32 => 1,
            Self::Crc64 => 4,
            Self::Sha256 => 10,
        }
    }

    /// Returns the check with this ID, or `None` for the reserved IDs, which the crate cannot verify.
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::None),
            1 => Some(Self::Crc32),
            4 => Some(Self::Crc64),
            10 => Some(Self::Sha256),
            _ => None,
        }
    }

    /// Returns the size in bytes of the check with this ID at the end of every block. The reserved IDs
    /// have a size, too. Returns `None` for an ID of more than 15.
    pub fn size_from_id(id: u8) -> Option<usize> {
        (id <= MAX_CHECK_ID).then(|| check_size(id))
    }
}

/// Encoder options with all automatic values filled in.
pub(crate) struct EncoderProps {
    pub(crate) lzma2: lzma_sdk_c_sys::CLzma2EncProps,
    pub(crate) check: Check,
    pub(crate) filters: Vec<Filter>,
    /// Number of input bytes in a block, or `u64::MAX` if the stream is one block.
    pub(crate) block_size: u64,
    pub(crate) has_sizes_in_header: bool,
}

/// Options for `Xz_Encode`.
#[cfg(all(test, feature = "sdk-16-04"))]
#[derive(Debug)]
pub(crate) struct RawProps {
    lzma2_props: lzma_sdk_c_sys::CLzma2EncProps,
    filter_props: Option<lzma_sdk_c_sys::CXzFilterProps>,
    check_id: u32,
}

#[cfg(all(test, feature = "sdk-16-04"))]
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

/// High-level `XZ` encoder options.
///
/// The default is [`Preset::DEFAULT`], the same as in `xz`, but with [`Check::Crc32`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    lzma2: Lzma2Options,
    check: Check,
    filters: Vec<Filter>,
    block_size: Option<u64>,
    num_thread_groups: Option<u32>,
    num_total_threads: Option<u32>,
    num_block_threads_reduced: Option<u32>,
    num_block_threads_max: Option<u32>,
    force_write_sizes_in_header: bool,
    reduce_size: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lzma2: Lzma2Options::default(),
            check: Check::Crc32,
            filters: Vec::new(),
            block_size: None,
            num_thread_groups: None,
            num_total_threads: None,
            num_block_threads_reduced: None,
            num_block_threads_max: None,
            force_write_sizes_in_header: false,
            reduce_size: None,
        }
    }
}

impl Options {
    /// Creates options with the values that `xz` uses for `preset`, see
    /// [`LzmaOptions::from_preset`](crate::LzmaOptions::from_preset).
    ///
    /// The check is not a part of the preset. It is [`Check::Crc32`] here, while `xz` uses
    /// [`Check::Crc64`].
    pub fn from_preset(preset: Preset) -> Self {
        Self::default().with_lzma2_options(Lzma2Options::from_preset(preset))
    }

    /// Creates a builder for `XZ` compression options.
    pub fn builder() -> OptionsBuilder {
        OptionsBuilder {
            options: Self::default(),
        }
    }

    /// Replaces the nested `LZMA2` options.
    pub fn with_lzma2_options(mut self, options: Lzma2Options) -> Self {
        self.lzma2 = options;
        self
    }

    /// Sets the integrity check written into the container.
    pub fn with_check(mut self, check: Check) -> Self {
        self.check = check;
        self
    }

    /// Applies one filter before `LZMA2`. This replaces all filters set before.
    pub fn with_filter(self, filter: impl Into<Filter>) -> Self {
        self.with_filters(&[filter.into()])
    }

    /// Sets the filters before `LZMA2`, in the order in which they are applied.
    ///
    /// There may be up to three. The encoder checks them when it is created.
    pub fn with_filters(mut self, filters: &[Filter]) -> Self {
        self.filters = filters.to_vec();
        self
    }

    /// Starts a new block after this many input bytes.
    ///
    /// With 0, the default, the size is the block size of the `LZMA2` options, or the stream is one
    /// block if they have none. `u64::MAX` always gives one block. SDK 9.20 and 16.04 ignore the block
    /// size of the `LZMA2` options.
    ///
    /// The dictionary is not made larger than a block needs, except with SDK 9.20. Small blocks are
    /// slow there unless the dictionary size is set to a small value too.
    pub fn with_block_size(mut self, block_size: u64) -> Self {
        self.block_size = Some(block_size);
        self
    }

    /// Sets the number of thread groups of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 26.00 has this option.
    pub fn with_num_thread_groups(mut self, groups: u32) -> Self {
        self.num_thread_groups = Some(groups);
        self
    }

    /// Sets the total number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn with_num_total_threads(mut self, threads: NonZeroU32) -> Self {
        self.num_total_threads = Some(threads.get());
        self
    }

    /// Sets the reduced number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn with_num_block_threads_reduced(mut self, threads: u32) -> Self {
        self.num_block_threads_reduced = Some(threads);
        self
    }

    /// Sets the maximum number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn with_num_block_threads_max(mut self, threads: u32) -> Self {
        self.num_block_threads_max = Some(threads);
        self
    }

    /// Controls whether every block header has the compressed and the uncompressed size of the block.
    ///
    /// The encoder then keeps each compressed block in memory until it is complete, so its memory use
    /// also depends on the block size. Without a block size this option has no effect. A block size from
    /// the `LZMA2` options counts too, except with SDK 9.20 and 16.04.
    pub fn with_force_write_sizes_in_header(mut self, enabled: bool) -> Self {
        self.force_write_sizes_in_header = enabled;
        self
    }

    /// Hints the source size, so that the encoder does not use a larger dictionary than it needs.
    ///
    /// If the `LZMA` options have a hint too, the smaller one counts. SDK 9.20 and 16.04 do not have this
    /// option, but with 16.04 the one of the `LZMA` options works.
    pub fn with_reduce_size(mut self, reduce_size: u64) -> Self {
        self.reduce_size = Some(reduce_size);
        self
    }

    /// Returns the most memory in bytes that [`Encoder`](crate::Encoder) requests with these options.
    ///
    /// With sizes in the block headers this counts a whole compressed block, so with large blocks it is
    /// much more than small input needs. The index, which has a few bytes for every block, and the
    /// overhead of the system allocator are not included. While
    /// [`Encoder::update_filters`](crate::Encoder::update_filters) replaces the encoder, the old and the
    /// new one are both in memory. For several threads see
    /// [`ThreadedOptions::memory_usage`](crate::ThreadedOptions::memory_usage).
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version
    /// does not have an option.
    pub fn memory_usage(&self) -> Result<u64> {
        encoder::memory_usage(self)
    }

    /// Returns the memory limit in bytes that a [`Decoder`](crate::Decoder) needs for a stream made with
    /// these options.
    ///
    /// It is the same as [`BlockHeader::memory_usage`](super::BlockHeader::memory_usage) of the blocks
    /// from [`Encoder`](crate::Encoder) and [`ThreadedEncoder`](crate::ThreadedEncoder). For several
    /// threads a [`ThreadedDecoder`](crate::ThreadedDecoder) needs more.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version
    /// does not have an option.
    pub fn decoder_memory_usage(&self) -> Result<u64> {
        let dict_size = effective_dict_size(self.to_encoder_props()?.lzma2);
        Ok(stream_decoder_memory(dict_size, self.filters.len()))
    }

    /// Returns the nested `LZMA2` options.
    pub(crate) fn lzma2(&self) -> &Lzma2Options {
        &self.lzma2
    }

    pub(crate) fn check(&self) -> Check {
        self.check
    }

    /// Returns the block size of the options, or `None` if it is automatic.
    pub(crate) fn block_size(&self) -> Option<u64> {
        #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
        let lzma2_block_size = None;
        #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
        let lzma2_block_size = self.lzma2.block_size();
        [self.block_size, lzma2_block_size]
            .into_iter()
            .flatten()
            .find(|block_size| *block_size != 0)
    }

    /// Returns the filters before `LZMA2`.
    pub(crate) fn filters(&self) -> &[Filter] {
        &self.filters
    }

    /// Checks the options and fills in the automatic values.
    #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
    pub(crate) fn to_encoder_props(&self) -> Result<EncoderProps> {
        if self.num_thread_groups.is_some()
            || self.num_total_threads.is_some()
            || self.num_block_threads_reduced.is_some()
            || self.num_block_threads_max.is_some()
            || self.reduce_size.is_some()
        {
            return Err(Error::UnsupportedFeature(
                "XZ thread options and the size hint require sdk-19-00 or newer".into(),
            ));
        }

        let block_size = match self.block_size {
            None | Some(0) => u64::MAX,
            Some(block_size) => block_size,
        };
        #[cfg_attr(feature = "sdk-9-20", allow(unused_mut))]
        let mut lzma2 = self.lzma2.to_raw_props()?;
        #[cfg(feature = "sdk-16-04")]
        {
            lzma2.lzmaProps.reduceSize = lzma2.lzmaProps.reduceSize.min(block_size);
        }
        Ok(EncoderProps {
            lzma2,
            check: self.check,
            filters: self.filters.clone(),
            block_size,
            has_sizes_in_header: self.force_write_sizes_in_header && block_size != u64::MAX,
        })
    }

    /// Checks the options and fills in the automatic values like `XzProps_Normalize` in `XzEnc.c`.
    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    pub(crate) fn to_encoder_props(&self) -> Result<EncoderProps> {
        // Both block sizes use 0 for automatic and `u64::MAX` for one block.
        let props = self.to_raw_props_without_filters()?;
        let mut lzma2 = props.lzma2Props;
        let block_size = match (props.blockSize, lzma2.blockSize) {
            (0, 0) => u64::MAX,
            (0, lzma2_block_size) => lzma2_block_size,
            (block_size, _) => block_size,
        };
        lzma2.lzmaProps.reduceSize = props.reduceSize.min(block_size);

        Ok(EncoderProps {
            lzma2,
            check: self.check,
            filters: self.filters.clone(),
            block_size,
            has_sizes_in_header: self.force_write_sizes_in_header && block_size != u64::MAX,
        })
    }

    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// Fails if `Xz_Encode` of this SDK version does not have an option, even if
    /// [`Encoder`](crate::Encoder) supports it.
    #[cfg(all(test, feature = "sdk-9-20"))]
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
    #[cfg(all(test, feature = "sdk-16-04"))]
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
    #[cfg(all(
        test,
        any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00")
    ))]
    pub(crate) fn to_raw_props(&self) -> Result<lzma_sdk_c_sys::CXzProps> {
        let mut props = self.to_raw_props_without_filters()?;
        if let Some(filter_props) = self.to_filter_props()? {
            props.filterProps = filter_props;
        }
        Ok(props)
    }

    #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
    fn to_raw_props_without_filters(&self) -> Result<lzma_sdk_c_sys::CXzProps> {
        let mut props = std::mem::MaybeUninit::<lzma_sdk_c_sys::CXzProps>::zeroed();

        // SAFETY: `props` is valid storage for the SDK to initialize with defaults.
        unsafe {
            lzma_sdk_c_sys::XzProps_Init(props.as_mut_ptr());
        }

        // SAFETY: `XzProps_Init` populated the struct with valid defaults.
        let mut props = unsafe { props.assume_init() };

        props.lzma2Props = self.lzma2.to_raw_props()?;
        props.checkId = self.check.id().into();

        if let Some(block_size) = self.block_size {
            props.blockSize = block_size;
        }

        #[cfg(feature = "sdk-26-00")]
        if let Some(groups) = self.num_thread_groups {
            props.numThreadGroups = groups;
        }

        #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01"))]
        if self.num_thread_groups.is_some() {
            return Err(Error::UnsupportedFeature(
                "XZ thread groups require sdk-26-00 or newer".into(),
            ));
        }

        if let Some(threads) = self.num_total_threads {
            props.numTotalThreads = threads as i32;
        }

        if let Some(threads) = self.num_block_threads_reduced {
            props.numBlockThreads_Reduced = threads as i32;
        }

        if let Some(threads) = self.num_block_threads_max {
            props.numBlockThreads_Max = threads as i32;
        }

        if self.force_write_sizes_in_header {
            props.forceWriteSizesInHeader = 1;
        }

        // `Xz_Encode` ignores the hint in the LZMA options.
        let reduce_sizes = [self.reduce_size, self.lzma2.lzma().reduce_size()];
        if let Some(reduce_size) = reduce_sizes.into_iter().flatten().min() {
            props.reduceSize = reduce_size;
        }

        Ok(props)
    }

    /// Returns the filter for `Xz_Encode`, which takes only one.
    #[cfg(all(test, not(feature = "sdk-9-20")))]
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
            id: filter.id().into(),
            delta,
            ip,
            ipDefined: (ip != 0).into(),
        }))
    }
}

/// Builder for [`Options`].
#[derive(Debug, Clone)]
pub struct OptionsBuilder {
    options: Options,
}

impl OptionsBuilder {
    /// Replaces the nested `LZMA2` options.
    pub fn lzma2_options(mut self, options: Lzma2Options) -> Self {
        self.options.lzma2 = options;
        self
    }

    /// Sets the integrity check written into the container.
    pub fn check(mut self, check: Check) -> Self {
        self.options.check = check;
        self
    }

    /// Applies one filter before `LZMA2`. This replaces all filters set before.
    pub fn filter(self, filter: impl Into<Filter>) -> Self {
        self.filters(&[filter.into()])
    }

    /// Sets the filters before `LZMA2`, in the order in which they are applied.
    ///
    /// There may be up to three. The encoder checks them when it is created.
    pub fn filters(mut self, filters: &[Filter]) -> Self {
        self.options = self.options.with_filters(filters);
        self
    }

    /// Starts a new block after this many input bytes.
    ///
    /// With 0, the default, the size is the block size of the `LZMA2` options, or the stream is one
    /// block if they have none. `u64::MAX` always gives one block. SDK 9.20 and 16.04 ignore the block
    /// size of the `LZMA2` options.
    ///
    /// The dictionary is not made larger than a block needs, except with SDK 9.20. Small blocks are
    /// slow there unless the dictionary size is set to a small value too.
    pub fn block_size(mut self, block_size: u64) -> Self {
        self.options.block_size = Some(block_size);
        self
    }

    /// Sets the number of thread groups of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 26.00 has this option.
    pub fn num_thread_groups(mut self, groups: u32) -> Self {
        self.options.num_thread_groups = Some(groups);
        self
    }

    /// Sets the total number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn num_total_threads(mut self, threads: NonZeroU32) -> Self {
        self.options.num_total_threads = Some(threads.get());
        self
    }

    /// Sets the reduced number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn num_block_threads_reduced(mut self, threads: u32) -> Self {
        self.options.num_block_threads_reduced = Some(threads);
        self
    }

    /// Sets the maximum number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 19.00 and newer have this option.
    pub fn num_block_threads_max(mut self, threads: u32) -> Self {
        self.options.num_block_threads_max = Some(threads);
        self
    }

    /// Controls whether every block header has the compressed and the uncompressed size of the block.
    ///
    /// The encoder then keeps each compressed block in memory until it is complete, so its memory use
    /// also depends on the block size. Without a block size this option has no effect. A block size from
    /// the `LZMA2` options counts too, except with SDK 9.20 and 16.04.
    pub fn force_write_sizes_in_header(mut self, enabled: bool) -> Self {
        self.options.force_write_sizes_in_header = enabled;
        self
    }

    /// Hints the source size, so that the encoder does not use a larger dictionary than it needs.
    ///
    /// If the `LZMA` options have a hint too, the smaller one counts. SDK 9.20 and 16.04 do not have this
    /// option, but with 16.04 the one of the `LZMA` options works.
    pub fn reduce_size(mut self, reduce_size: u64) -> Self {
        self.options.reduce_size = Some(reduce_size);
        self
    }

    /// Returns the fully configured `XZ` options value.
    pub fn build(self) -> Options {
        self.options
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
    use std::num::NonZeroU32;

    use super::{Check, Options};
    use crate::{BranchFilter, Error, Filter};

    #[test]
    fn default_options_match_documented_defaults() {
        let options = Options::default();

        assert_eq!(options.lzma2, crate::Lzma2Options::default());
        assert_eq!(options.check, Check::Crc32);
        assert!(options.filters.is_empty());
        assert_eq!(options.block_size, None);
        assert_eq!(options.num_thread_groups, None);
        assert_eq!(options.num_total_threads, None);
        assert_eq!(options.num_block_threads_reduced, None);
        assert_eq!(options.num_block_threads_max, None);
        assert!(!options.force_write_sizes_in_header);
        assert_eq!(options.reduce_size, None);
    }

    #[cfg(not(feature = "sdk-9-20"))]
    #[test]
    fn raw_props_hold_one_valid_filter() {
        let delta = Filter::Delta { distance: 1 };
        let result = Options::default().with_filters(&[delta; 2]).to_raw_props();
        assert!(matches!(result.err(), Some(Error::UnsupportedFeature(_))));

        let filter = Filter::Branch {
            filter: BranchFilter::Arm,
            start_offset: 2,
        };
        let result = Options::default().with_filter(filter).to_raw_props();
        assert!(matches!(result.err(), Some(Error::InvalidOption { .. })));
    }

    #[test]
    fn a_single_filter_replaces_the_chain() {
        let delta = Filter::Delta { distance: 2 };
        let options = Options::builder()
            .filters(&[delta; 3])
            .filter(BranchFilter::X86)
            .build();
        assert_eq!(options.filters, [BranchFilter::X86.into()]);
    }

    #[cfg(feature = "sdk-9-20")]
    #[test]
    fn sdk_9_20_rejects_newer_xz_features() {
        let unsupported_check = Options::default().with_check(Check::Sha256).to_raw_props();
        assert_eq!(
            unsupported_check.unwrap_err(),
            Error::UnsupportedFeature("custom XZ checks require sdk-16-04 or newer".into())
        );

        let unsupported_filter = Options::default()
            .with_filter(Filter::Delta { distance: 4 })
            .to_raw_props();
        assert_eq!(
            unsupported_filter.unwrap_err(),
            Error::UnsupportedFeature("custom XZ filters require sdk-16-04 or newer".into())
        );

        let unsupported_advanced = Options::default().with_block_size(1 << 20).to_raw_props();
        assert_eq!(
            unsupported_advanced.unwrap_err(),
            Error::UnsupportedFeature("advanced XZ props require sdk-19-00 or newer".into())
        );
    }

    #[cfg(feature = "sdk-16-04")]
    #[test]
    fn sdk_16_04_rejects_newer_xz_features() {
        let unsupported_advanced = Options::default().with_block_size(1 << 20).to_raw_props();
        assert_eq!(
            unsupported_advanced.unwrap_err(),
            Error::UnsupportedFeature("advanced XZ props require sdk-19-00 or newer".into())
        );

        let unsupported_arm64 = Options::default()
            .with_filter(BranchFilter::Arm64)
            .to_raw_props();
        assert_eq!(
            unsupported_arm64.unwrap_err(),
            Error::UnsupportedFeature("ARM64 branch filters require sdk-23-01 or newer".into())
        );

        let unsupported_riscv = Options::default()
            .with_filter(BranchFilter::RiscV)
            .to_raw_props();
        assert_eq!(
            unsupported_riscv.unwrap_err(),
            Error::UnsupportedFeature("RISC-V branch filters require sdk-26-00 or newer".into())
        );
    }

    #[cfg(feature = "sdk-19-00")]
    #[test]
    fn sdk_19_00_rejects_newer_xz_features() {
        let unsupported_arm64 = Options::default()
            .with_filter(BranchFilter::Arm64)
            .to_raw_props();
        assert_eq!(
            unsupported_arm64.unwrap_err(),
            Error::UnsupportedFeature("ARM64 branch filters require sdk-23-01 or newer".into())
        );

        let unsupported_riscv = Options::default()
            .with_filter(BranchFilter::RiscV)
            .to_raw_props();
        assert_eq!(
            unsupported_riscv.unwrap_err(),
            Error::UnsupportedFeature("RISC-V branch filters require sdk-26-00 or newer".into())
        );

        let unsupported_thread_groups = Options::default().with_num_thread_groups(2).to_raw_props();
        assert_eq!(
            unsupported_thread_groups.unwrap_err(),
            Error::UnsupportedFeature("XZ thread groups require sdk-26-00 or newer".into())
        );
    }

    #[cfg(feature = "sdk-23-01")]
    #[test]
    fn sdk_23_01_maps_xz_properties_without_thread_groups() {
        let options = Options::builder()
            .check(Check::Sha256)
            .filter(Filter::Delta { distance: 8 })
            .block_size(1 << 20)
            .num_total_threads(NonZeroU32::new(3).unwrap())
            .num_block_threads_reduced(4)
            .num_block_threads_max(5)
            .force_write_sizes_in_header(true)
            .reduce_size(1234)
            .build();

        let props = options.to_raw_props().unwrap();

        assert_eq!(props.checkId, lzma_sdk_c_sys::XZ_CHECK_SHA256);
        assert_eq!(props.blockSize, 1 << 20);
        assert_eq!(props.numTotalThreads, 3);
        assert_eq!(props.numBlockThreads_Reduced, 4);
        assert_eq!(props.numBlockThreads_Max, 5);
        assert_eq!(props.forceWriteSizesInHeader, 1);
        assert_eq!(props.reduceSize, 1234);
        assert_eq!(props.filterProps.id, lzma_sdk_c_sys::XZ_ID_Delta);
        assert_eq!(props.filterProps.delta, 8);

        let unsupported_thread_groups = Options::default().with_num_thread_groups(2).to_raw_props();
        assert_eq!(
            unsupported_thread_groups.unwrap_err(),
            Error::UnsupportedFeature("XZ thread groups require sdk-26-00 or newer".into())
        );
    }

    #[cfg(feature = "sdk-26-00")]
    #[test]
    fn sdk_26_00_maps_xz_properties() {
        let options = Options::builder()
            .check(Check::Sha256)
            .filter(Filter::Delta { distance: 8 })
            .block_size(1 << 20)
            .num_thread_groups(2)
            .num_total_threads(NonZeroU32::new(3).unwrap())
            .num_block_threads_reduced(4)
            .num_block_threads_max(5)
            .force_write_sizes_in_header(true)
            .reduce_size(1234)
            .build();

        let props = options.to_raw_props().unwrap();

        assert_eq!(props.checkId, lzma_sdk_c_sys::XZ_CHECK_SHA256);
        assert_eq!(props.blockSize, 1 << 20);
        assert_eq!(props.numThreadGroups, 2);
        assert_eq!(props.numTotalThreads, 3);
        assert_eq!(props.numBlockThreads_Reduced, 4);
        assert_eq!(props.numBlockThreads_Max, 5);
        assert_eq!(props.forceWriteSizesInHeader, 1);
        assert_eq!(props.reduceSize, 1234);
        assert_eq!(props.filterProps.id, lzma_sdk_c_sys::XZ_ID_Delta);
        assert_eq!(props.filterProps.delta, 8);
    }
}
