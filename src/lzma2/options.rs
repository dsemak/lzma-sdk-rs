//! Typed `LZMA2` encoder options and builder helpers.
//!
//! The wrapper embeds raw `LZMA` options and extends them with `LZMA2`-specific thread and block
//! controls exposed by the SDK. The SDK is built in single-thread mode, so the thread options do not
//! change the output.

use std::mem::MaybeUninit;
use std::num::NonZeroU32;

use crate::error::Error;
use crate::lzma2::encoder::memory_usage;
use crate::lzma2::sdk_decoder::stream_decoder_memory;
use crate::lzma2::sdk_encoder::effective_dict_size;
use crate::{LzmaOptions, Preset};

/// High-level `LZMA2` compression options.
///
/// The default is [`Preset::DEFAULT`], the same as in `xz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    lzma: LzmaOptions,
    block_size: Option<u64>,
    num_block_threads_reduced: Option<u32>,
    num_block_threads_max: Option<u32>,
    num_total_threads: NonZeroU32,
    num_thread_groups: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lzma: LzmaOptions::default(),
            block_size: None,
            num_block_threads_reduced: None,
            num_block_threads_max: None,
            num_total_threads: Self::DEFAULT_NUM_TOTAL_THREADS,
            num_thread_groups: None,
        }
    }
}

impl Options {
    /// Default total number of threads of the SDK. The number has no effect, see
    /// [`Self::with_num_total_threads`].
    pub const DEFAULT_NUM_TOTAL_THREADS: NonZeroU32 = NonZeroU32::MIN;

    /// Creates options with the values that `xz` uses for `preset`, see [`LzmaOptions::from_preset`].
    pub fn from_preset(preset: Preset) -> Self {
        Self::default().with_lzma_options(LzmaOptions::from_preset(preset))
    }

    /// Creates a builder for `LZMA2` compression options.
    pub fn builder() -> OptionsBuilder {
        OptionsBuilder {
            options: Self::default(),
        }
    }

    /// Replaces the nested raw `LZMA` options.
    pub fn with_lzma_options(mut self, lzma: LzmaOptions) -> Self {
        self.lzma = lzma;
        self
    }

    /// Sets the optional block size in bytes.
    ///
    /// Every block starts with a new dictionary, so it does not depend on the blocks before it.
    /// Without this option the stream is one block. SDK 9.20 and 16.04 use the block size only with
    /// several threads, so here it has no effect with them.
    pub fn with_block_size(mut self, block_size: u64) -> Self {
        self.block_size = Some(block_size);
        self
    }

    /// Sets the reduced number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn with_num_block_threads_reduced(mut self, value: u32) -> Self {
        self.num_block_threads_reduced = Some(value);
        self
    }

    /// Sets the maximum number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn with_num_block_threads_max(mut self, value: u32) -> Self {
        self.num_block_threads_max = Some(value);
        self
    }

    /// Sets the total number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn with_num_total_threads(mut self, threads: NonZeroU32) -> Self {
        self.num_total_threads = threads;
        self
    }

    /// Sets the number of thread groups of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 26.00 has this option.
    pub fn with_num_thread_groups(mut self, value: u32) -> Self {
        self.num_thread_groups = Some(value);
        self
    }

    /// Returns the most memory in bytes that [`Lzma2Encoder`](crate::Lzma2Encoder) requests with these
    /// options and any filters.
    ///
    /// The overhead of the system allocator is not included.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option.
    pub fn memory_usage(&self) -> Result<u64, Error> {
        Ok(memory_usage(self.to_raw_props()?))
    }

    /// Returns the most memory in bytes that a decoder needs for data made with these options.
    ///
    /// This is for a [`Lzma2Decoder`](crate::Lzma2Decoder) without filters. With filters use
    /// [`Chain::decoder_memory_usage`](crate::filter_string::Chain::decoder_memory_usage), and for `.xz`
    /// files [`XzOptions::decoder_memory_usage`](crate::XzOptions::decoder_memory_usage).
    ///
    /// The overhead of the system allocator is not included.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option.
    pub fn decoder_memory_usage(&self) -> Result<u64, Error> {
        let dict_size = effective_dict_size(self.to_raw_props()?);
        Ok(stream_decoder_memory(dict_size, 0))
    }

    /// Returns the nested raw `LZMA` options.
    pub(crate) fn lzma(&self) -> &LzmaOptions {
        &self.lzma
    }

    /// Returns the block size, if one is set.
    #[cfg(not(any(feature = "sdk-9-20", feature = "sdk-16-04")))]
    pub(crate) fn block_size(&self) -> Option<u64> {
        self.block_size
    }

    /// Whether the options are the same except for `lc`, `lp` and `pb`.
    pub(crate) fn differs_only_in_lc_lp_pb(&self, other: &Self) -> bool {
        self.lzma.differs_only_in_lc_lp_pb(&other.lzma)
            && self.clone().with_lzma_options(other.lzma.clone()) == *other
    }

    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option.
    pub fn to_raw_props(&self) -> Result<lzma_sdk_c_sys::CLzma2EncProps, Error> {
        #[cfg(not(feature = "sdk-26-00"))]
        if self.num_thread_groups.is_some() {
            return Err(Error::UnsupportedFeature(
                "LZMA2 thread groups require sdk-26-00 or newer".into(),
            ));
        }

        let mut props = MaybeUninit::<lzma_sdk_c_sys::CLzma2EncProps>::zeroed();

        // SAFETY: `props` points to valid storage for the SDK to initialize with defaults.
        unsafe {
            lzma_sdk_c_sys::Lzma2EncProps_Init(props.as_mut_ptr());
        }

        // SAFETY: `Lzma2EncProps_Init` initialized all fields in the structure.
        let mut props = unsafe { props.assume_init() };

        props.lzmaProps = self.lzma.to_raw_encoder_props()?;

        if let Some(block_size) = self.block_size {
            #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
            let block_size = match usize::try_from(block_size) {
                Ok(value) => value,
                Err(_) => usize::MAX,
            };
            props.blockSize = block_size;
        }

        #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
        if let Some(num_block_threads_reduced) = self.num_block_threads_reduced {
            props.numBlockThreads_Reduced = num_block_threads_reduced as i32;
        }

        #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
        if let Some(num_block_threads_max) = self.num_block_threads_max {
            props.numBlockThreads_Max = num_block_threads_max as i32;
        }

        #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
        if let Some(num_block_threads) = self
            .num_block_threads_max
            .or(self.num_block_threads_reduced)
        {
            props.numBlockThreads = num_block_threads as i32;
        }

        props.numTotalThreads = self.num_total_threads.get() as i32;

        #[cfg(feature = "sdk-26-00")]
        if let Some(num_thread_groups) = self.num_thread_groups {
            props.numThreadGroups = num_thread_groups;
        }

        Ok(props)
    }
}

/// Builder for [`Options`].
#[derive(Debug, Clone)]
pub struct OptionsBuilder {
    options: Options,
}

impl OptionsBuilder {
    /// Replaces the nested raw `LZMA` options.
    pub fn lzma_options(mut self, options: LzmaOptions) -> Self {
        self.options.lzma = options;
        self
    }

    /// Sets the optional block size in bytes.
    ///
    /// Every block starts with a new dictionary, so it does not depend on the blocks before it.
    /// Without this option the stream is one block. SDK 9.20 and 16.04 use the block size only with
    /// several threads, so here it has no effect with them.
    pub fn block_size(mut self, block_size: u64) -> Self {
        self.options.block_size = Some(block_size);
        self
    }

    /// Sets the reduced number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn num_block_threads_reduced(mut self, value: u32) -> Self {
        self.options.num_block_threads_reduced = Some(value);
        self
    }

    /// Sets the maximum number of block threads of the SDK. It has no effect, because the SDK is built
    /// in single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn num_block_threads_max(mut self, value: u32) -> Self {
        self.options.num_block_threads_max = Some(value);
        self
    }

    /// Sets the total number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    pub fn num_total_threads(mut self, threads: NonZeroU32) -> Self {
        self.options.num_total_threads = threads;
        self
    }

    /// Sets the number of thread groups of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Only SDK 26.00 has this option.
    pub fn num_thread_groups(mut self, value: u32) -> Self {
        self.options.num_thread_groups = Some(value);
        self
    }

    /// Builds the configured `LZMA2` options value.
    pub fn build(self) -> Options {
        self.options
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use crate::lzma::EndMarkerMode;
    use crate::lzma2::stream_decoder_memory;
    use crate::LzmaOptions;

    use super::Options;

    #[test]
    fn default_options_match_documented_defaults() {
        let options = Options::default();

        assert_eq!(options.lzma, LzmaOptions::default());
        assert_eq!(options.block_size, None);
        assert_eq!(options.num_block_threads_reduced, None);
        assert_eq!(options.num_block_threads_max, None);
        assert_eq!(
            options.num_total_threads,
            Options::DEFAULT_NUM_TOTAL_THREADS
        );
        assert_eq!(options.num_thread_groups, None);
    }

    #[test]
    fn builder_populates_raw_props() {
        let lzma = LzmaOptions::default().with_end_marker(EndMarkerMode::Enabled);
        let options = Options::builder()
            .lzma_options(lzma)
            .block_size(1 << 20)
            .num_block_threads_reduced(2)
            .num_block_threads_max(4)
            .num_total_threads(NonZeroU32::new(3).unwrap())
            .build();

        let props = options.to_raw_props().unwrap();

        assert_eq!(props.blockSize, 1 << 20);
        #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
        assert_eq!(props.numBlockThreads_Reduced, 2);
        #[cfg(any(feature = "sdk-19-00", feature = "sdk-23-01", feature = "sdk-26-00"))]
        assert_eq!(props.numBlockThreads_Max, 4);
        #[cfg(any(feature = "sdk-9-20", feature = "sdk-16-04"))]
        assert_eq!(props.numBlockThreads, 4);
        assert_eq!(props.numTotalThreads, 3);
        assert_eq!(props.lzmaProps.writeEndMark, EndMarkerMode::Enabled as u32);
    }

    #[test]
    fn the_decoder_estimate_matches_the_property_of_the_encoder() {
        let lzma = LzmaOptions::from_preset(crate::Preset::new(3).unwrap());
        let mut all_options = vec![lzma.clone(), lzma.clone().with_dict_size(70_000).unwrap()];
        if cfg!(not(feature = "sdk-9-20")) {
            all_options
                .extend([1, 70_000, 1 << 30].map(|size| lzma.clone().with_reduce_size(size)));
        }
        for lzma in all_options {
            for block_size in [0, 1 << 16, u64::MAX] {
                let options = Options::default()
                    .with_lzma_options(lzma.clone())
                    .with_block_size(block_size);
                let property = crate::Lzma2Encoder::new(options.clone())
                    .unwrap()
                    .property();
                let dict_size = property.dict_size().unwrap();
                assert_eq!(
                    options.decoder_memory_usage(),
                    Ok(stream_decoder_memory(dict_size, 0)),
                    "{options:?}"
                );
            }
        }
    }

    #[test]
    fn thread_groups_need_sdk_26_00() {
        let result = Options::default().with_num_thread_groups(5).to_raw_props();
        #[cfg(feature = "sdk-26-00")]
        assert_eq!(result.unwrap().numThreadGroups, 5);
        #[cfg(not(feature = "sdk-26-00"))]
        assert!(matches!(
            result.err(),
            Some(crate::Error::UnsupportedFeature(_))
        ));
    }
}
