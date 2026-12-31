//! Typed high-level and low-level raw `LZMA` encoder options and builder helpers.

use std::mem::MaybeUninit;
use std::num::NonZeroU32;

use crate::error::{invalid_option, Error};
use crate::lzma::decoder::stream_decoder_memory;
use crate::lzma::encoder::memory_usage;

mod fb;
mod lc;
mod lp;
mod pb;
mod preset;

pub use fb::FastBytes;
pub use lc::LiteralContextBits;
pub use lp::LiteralPosBits;
pub use pb::PosBits;
pub use preset::Preset;

/// Minimum dictionary size supported by the encoder.
pub const MIN_DICT_SIZE: u32 = 1 << 12;

/// Maximum dictionary size supported by the encoder.
#[cfg(feature = "sdk-9-20")]
const MAX_DICT_SIZE: u32 = 1 << 30;
/// Maximum dictionary size supported by the encoder.
#[cfg(any(feature = "sdk-16-04", feature = "sdk-19-00"))]
const MAX_DICT_SIZE: u32 = 3 << 29;
/// Maximum dictionary size supported by the encoder.
#[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
const MAX_DICT_SIZE: u32 = 15 << 28;

const MIN_HASH_OUT_BITS: u32 = 16;
const MAX_HASH_OUT_BITS: u32 = 32;

/// Encoder algorithm selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Algorithm {
    /// Favor encoding speed over ratio.
    Fast = 0,
    /// Favor compression ratio over speed.
    Normal = 1,
}

/// Match finder used by the encoder.
///
/// These are all match finders that every SDK version has. The SDK has no hash chain with fewer than
/// four hash bytes, so there is no counterpart to `hc3` of liblzma. Use [`Self::HashChain4`] for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchFinder {
    /// Hash chain with four hash bytes, `hc4` in liblzma.
    HashChain4,
    /// Binary tree with two hash bytes, `bt2` in liblzma.
    BinaryTree2,
    /// Binary tree with three hash bytes, `bt3` in liblzma.
    BinaryTree3,
    /// Binary tree with four hash bytes, `bt4` in liblzma.
    BinaryTree4,
}

impl MatchFinder {
    fn is_binary_tree(self) -> bool {
        self != Self::HashChain4
    }

    fn hash_bytes(self) -> i32 {
        match self {
            Self::BinaryTree2 => 2,
            Self::BinaryTree3 => 3,
            Self::HashChain4 | Self::BinaryTree4 => 4,
        }
    }
}

/// Controls whether an end marker is written into the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum EndMarkerMode {
    /// Omit the end marker from the encoded stream.
    Disabled = 0,
    /// Append an end marker to the encoded stream.
    Enabled = 1,
}

/// High-level raw `LZMA` compression options.
///
/// The default is [`Preset::DEFAULT`], the same as in `xz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    dict_size: u32,
    lc: LiteralContextBits,
    lp: LiteralPosBits,
    pb: PosBits,
    algorithm: Algorithm,
    fast_bytes: FastBytes,
    match_finder: MatchFinder,
    hash_out_bits: Option<u32>,
    match_cycles: Option<NonZeroU32>,
    end_marker: EndMarkerMode,
    num_threads: u32,
    reduce_size: Option<u64>,
    affinity_group: Option<i32>,
    affinity: Option<u64>,
    affinity_in_group: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self::from_preset(Preset::DEFAULT)
    }
}

impl Options {
    /// Smallest number of threads of the SDK. The number has no effect, see [`Self::with_num_threads`].
    pub const MIN_NUM_THREADS: u32 = 1;
    /// Largest number of threads of the SDK. The number has no effect, see [`Self::with_num_threads`].
    pub const MAX_NUM_THREADS: u32 = 2;
    /// Default number of threads of the SDK. The number has no effect, see [`Self::with_num_threads`].
    pub const DEFAULT_NUM_THREADS: u32 = 1;

    /// Smallest dictionary size in bytes.
    pub const MIN_DICT_SIZE: u32 = MIN_DICT_SIZE;
    /// Largest dictionary size in bytes of the selected SDK version.
    ///
    /// It is 1 GiB with SDK 9.20, 1.5 GiB with 16.04 and 19.00, and 3.75 GiB with newer versions. On
    /// 32-bit targets the SDK may accept only 128 MiB. The encoder then returns [`Error::Param`] for
    /// larger sizes.
    pub const MAX_DICT_SIZE: u32 = MAX_DICT_SIZE;

    /// Creates options with the values that `xz` uses for `preset`.
    ///
    /// | Level | Dictionary | Algorithm | Match finder | Fast bytes | Match cycles |
    /// |-------|------------|-----------|--------------|------------|--------------|
    /// | 0     | 256 KiB    | fast      | hash chain   | 128        | 4            |
    /// | 1     | 1 MiB      | fast      | hash chain   | 128        | 8            |
    /// | 2     | 2 MiB      | fast      | hash chain   | 273        | 24           |
    /// | 3     | 4 MiB      | fast      | hash chain   | 273        | 48           |
    /// | 4     | 4 MiB      | normal    | binary tree  | 16         | automatic    |
    /// | 5     | 8 MiB      | normal    | binary tree  | 32         | automatic    |
    /// | 6     | 8 MiB      | normal    | binary tree  | 64         | automatic    |
    /// | 7     | 16 MiB     | normal    | binary tree  | 64         | automatic    |
    /// | 8     | 32 MiB     | normal    | binary tree  | 64         | automatic    |
    /// | 9     | 64 MiB     | normal    | binary tree  | 64         | automatic    |
    ///
    /// An extreme preset has the dictionary of its level, the normal algorithm and a binary tree. Levels
    /// 3 and 5 then use 192 fast bytes and automatic match cycles, all others 273 and 512.
    ///
    /// The match finders have four hash bytes, and `lc`, `lp` and `pb` are 3, 0 and 2. The only
    /// difference to `xz` is level 0, for which `xz` uses `hc3`. See [`MatchFinder`].
    pub fn from_preset(preset: Preset) -> Self {
        let level = preset.level();
        let (algorithm, match_finder, fast_bytes, match_cycles) = match (level, preset.is_extreme())
        {
            (3 | 5, true) => (Algorithm::Normal, MatchFinder::BinaryTree4, 192, 0),
            (_, true) => (Algorithm::Normal, MatchFinder::BinaryTree4, 273, 512),
            (0, false) => (Algorithm::Fast, MatchFinder::HashChain4, 128, 4),
            (1, false) => (Algorithm::Fast, MatchFinder::HashChain4, 128, 8),
            (2, false) => (Algorithm::Fast, MatchFinder::HashChain4, 273, 24),
            (3, false) => (Algorithm::Fast, MatchFinder::HashChain4, 273, 48),
            (4, false) => (Algorithm::Normal, MatchFinder::BinaryTree4, 16, 0),
            (5, false) => (Algorithm::Normal, MatchFinder::BinaryTree4, 32, 0),
            (_, false) => (Algorithm::Normal, MatchFinder::BinaryTree4, 64, 0),
        };
        let dict_size_log = match level {
            0 => 18,
            1 => 20,
            2 => 21,
            3 | 4 => 22,
            5 | 6 => 23,
            _ => level + 17,
        };

        Self {
            dict_size: 1 << dict_size_log,
            lc: LiteralContextBits::DEFAULT,
            lp: LiteralPosBits::DEFAULT,
            pb: PosBits::DEFAULT,
            algorithm,
            fast_bytes: FastBytes(fast_bytes),
            match_finder,
            hash_out_bits: None,
            match_cycles: NonZeroU32::new(match_cycles),
            end_marker: EndMarkerMode::Disabled,
            num_threads: Self::DEFAULT_NUM_THREADS,
            reduce_size: None,
            affinity_group: None,
            affinity: None,
            affinity_in_group: None,
        }
    }

    /// Creates a builder for raw `LZMA` encoder options.
    pub fn builder() -> OptionsBuilder {
        OptionsBuilder {
            options: Self::default(),
        }
    }

    /// Sets the dictionary size in bytes.
    ///
    /// Returns an error when `dict_size` is outside
    /// [`Self::MIN_DICT_SIZE`]..=[`Self::MAX_DICT_SIZE`].
    pub fn with_dict_size(mut self, dict_size: u32) -> Result<Self, Error> {
        if !(MIN_DICT_SIZE..=MAX_DICT_SIZE).contains(&dict_size) {
            return Err(invalid_option(
                "dict_size".into(),
                format!("expected a value in {MIN_DICT_SIZE}..={MAX_DICT_SIZE}"),
            ));
        }
        self.dict_size = dict_size;
        Ok(self)
    }

    /// Sets the number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Returns an error when `num_threads` is outside
    /// [`Self::MIN_NUM_THREADS`]..=[`Self::MAX_NUM_THREADS`].
    pub fn with_num_threads(mut self, num_threads: u32) -> Result<Self, Error> {
        if !(Self::MIN_NUM_THREADS..=Self::MAX_NUM_THREADS).contains(&num_threads) {
            return Err(invalid_option(
                "num_threads".into(),
                format!(
                    "expected a value in {}..={}",
                    Self::MIN_NUM_THREADS,
                    Self::MAX_NUM_THREADS,
                ),
            ));
        }

        self.num_threads = num_threads;
        Ok(self)
    }

    /// Hints the source size, so that the encoder does not use a larger dictionary than it needs.
    ///
    /// The dictionary size in the properties is the reduced one. SDK 16.04 and 19.00 round it up to 2^n
    /// or 2^n + 2^(n-1), which can be more than the dictionary size of the options. The input may
    /// be larger than the hint, but then it compresses worse. SDK 9.20 does not have this option.
    pub fn with_reduce_size(mut self, reduce_size: u64) -> Self {
        self.reduce_size = Some(reduce_size);
        self
    }

    /// Sets whether the encoded stream should include an end marker.
    ///
    /// Only [`RawEncoder`](crate::RawEncoder) uses this option. `LZMA2` and `XZ` have their own end of the
    /// data, and a `.lzma` stream always has the marker.
    pub fn with_end_marker(mut self, end_marker: EndMarkerMode) -> Self {
        self.end_marker = end_marker;
        self
    }

    /// Sets how many earlier positions the match finder tries at most for each byte.
    ///
    /// This is `depth` in liblzma, where 0 means automatic, so `NonZeroU32::new(depth)` converts it. With
    /// `None` the limit is 16 + `fast_bytes` / 2 for a binary tree and 4 + `fast_bytes` / 4 for a hash
    /// chain, as in liblzma. Large values can be very slow.
    pub fn with_match_cycles(mut self, match_cycles: Option<NonZeroU32>) -> Self {
        self.match_cycles = match_cycles;
        self
    }

    /// Sets the number of bits in a hash of the match finder.
    ///
    /// The encoder uses no more bits than the dictionary size needs, at most 24 with
    /// [`MatchFinder::BinaryTree3`], and always 16 with [`MatchFinder::BinaryTree2`]. Only SDK 23.01 and
    /// newer have this option.
    ///
    /// Returns an error when `hash_out_bits` is outside 16..=32.
    pub fn with_hash_out_bits(mut self, hash_out_bits: u32) -> Result<Self, Error> {
        if !(MIN_HASH_OUT_BITS..=MAX_HASH_OUT_BITS).contains(&hash_out_bits) {
            return Err(invalid_option(
                "hash_out_bits".into(),
                format!("expected a value in {MIN_HASH_OUT_BITS}..={MAX_HASH_OUT_BITS}"),
            ));
        }
        self.hash_out_bits = Some(hash_out_bits);
        Ok(self)
    }

    /// Sets the affinity group for SDK worker threads.
    ///
    /// Only SDK 26.00 has this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn with_affinity_group(mut self, affinity_group: i32) -> Self {
        self.affinity_group = Some(affinity_group);
        self
    }

    /// Sets the CPU affinity mask for SDK worker threads.
    ///
    /// Only SDK 23.01 and newer have this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn with_affinity(mut self, affinity: u64) -> Self {
        self.affinity = Some(affinity);
        self
    }

    /// Sets the affinity mask within the selected SDK thread group.
    ///
    /// Only SDK 26.00 has this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn with_affinity_in_group(mut self, affinity: u64) -> Self {
        self.affinity_in_group = Some(affinity);
        self
    }

    /// Returns the dictionary size in bytes.
    ///
    /// With a size hint the encoder can use another size, see [`Self::with_reduce_size`].
    pub fn dict_size(&self) -> u32 {
        self.dict_size
    }

    /// Returns the literal context bits (`lc`) used by the encoder.
    pub fn lc(&self) -> LiteralContextBits {
        self.lc
    }

    /// Returns the literal position bits (`lp`) used by the encoder.
    pub fn lp(&self) -> LiteralPosBits {
        self.lp
    }

    /// Returns the position bits (`pb`) used by the encoder.
    pub fn pb(&self) -> PosBits {
        self.pb
    }

    /// Returns the encoder algorithm used by the encoder.
    pub fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    /// Returns the number of fast bytes used by the encoder.
    pub fn fast_bytes(&self) -> FastBytes {
        self.fast_bytes
    }

    /// Returns the match finder used by the encoder.
    pub fn match_finder(&self) -> MatchFinder {
        self.match_finder
    }

    /// Returns the number of bits in a hash of the match finder, or `None` if it is automatic.
    pub fn hash_out_bits(&self) -> Option<u32> {
        self.hash_out_bits
    }

    /// Returns the match-cycle limit used by the match finder, or `None` if it is automatic.
    pub fn match_cycles(&self) -> Option<u32> {
        self.match_cycles.map(NonZeroU32::get)
    }

    /// Returns the automatic match-cycle limit of liblzma. The SDK has another one for hash chains.
    fn automatic_match_cycles(&self) -> u32 {
        let fast_bytes = self.fast_bytes.get();
        if self.match_finder.is_binary_tree() {
            16 + fast_bytes / 2
        } else {
            4 + fast_bytes / 4
        }
    }

    /// Returns whether the encoded stream should include an end marker.
    pub fn end_marker(&self) -> EndMarkerMode {
        self.end_marker
    }

    /// Returns the number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn num_threads(&self) -> u32 {
        self.num_threads
    }

    /// Returns the source size hint used by the encoder.
    pub fn reduce_size(&self) -> Option<u64> {
        self.reduce_size
    }

    /// Returns the affinity group used by the encoder.
    pub fn affinity_group(&self) -> Option<i32> {
        self.affinity_group
    }

    /// Returns the CPU affinity mask used by the encoder.
    pub fn affinity(&self) -> Option<u64> {
        self.affinity
    }

    /// Returns the affinity mask within the selected SDK thread group used by the encoder.
    pub fn affinity_in_group(&self) -> Option<u64> {
        self.affinity_in_group
    }

    /// Returns the most memory in bytes that [`RawEncoder`](crate::RawEncoder) or
    /// [`AloneEncoder`](crate::AloneEncoder) requests with these options and any filters.
    ///
    /// The overhead of the system allocator is not included.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option.
    pub fn memory_usage(&self) -> Result<u64, Error> {
        Ok(memory_usage(self.to_raw_encoder_props()?))
    }

    /// Returns the most memory in bytes that a decoder needs for data made with these options.
    ///
    /// This is for [`AloneDecoder`](crate::AloneDecoder) and [`AutoDecoder`](crate::AutoDecoder), which
    /// read a file from [`AloneEncoder`](crate::AloneEncoder) with this memory limit, and for a
    /// [`RawDecoder`](crate::RawDecoder) without filters. With filters use
    /// [`Chain::decoder_memory_usage`](crate::filter_string::Chain::decoder_memory_usage).
    ///
    /// The overhead of the system allocator is not included.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedFeature`] if the selected SDK version does not have an option.
    pub fn decoder_memory_usage(&self) -> Result<u64, Error> {
        let props = self.to_raw_encoder_props()?;
        // The size hint can change the dictionary size.
        // SAFETY: `props` is a valid props struct.
        let dict_size = unsafe { lzma_sdk_c_sys::LzmaEncProps_GetDictSize(&props) };
        let lc_lp = self.lc.get() + self.lp.get();
        Ok(stream_decoder_memory(lc_lp, dict_size, 0))
    }

    /// Whether the options are the same except for `lc`, `lp` and `pb`.
    pub(crate) fn differs_only_in_lc_lp_pb(&self, other: &Self) -> bool {
        let with_same_bits = Self {
            lc: other.lc,
            lp: other.lp,
            pb: other.pb,
            ..self.clone()
        };
        with_same_bits == *other
    }

    /// Checks that the selected SDK version has all options that are set.
    fn check_supported(&self) -> Result<(), Error> {
        #[cfg(feature = "sdk-9-20")]
        if self.reduce_size.is_some() {
            return Err(Error::UnsupportedFeature(
                "the LZMA size hint requires sdk-16-04 or newer".into(),
            ));
        }

        #[cfg(not(any(feature = "sdk-23-01", feature = "sdk-26-00")))]
        if self.hash_out_bits.is_some() || self.affinity.is_some() {
            return Err(Error::UnsupportedFeature(
                "LZMA hash bits and thread affinity require sdk-23-01 or newer".into(),
            ));
        }

        #[cfg(not(feature = "sdk-26-00"))]
        if self.affinity_group.is_some() || self.affinity_in_group.is_some() {
            return Err(Error::UnsupportedFeature(
                "LZMA thread groups require sdk-26-00 or newer".into(),
            ));
        }

        Ok(())
    }

    /// Converts these options into the raw SDK encoder properties structure.
    ///
    /// Fails if the selected SDK version does not have an option.
    pub(crate) fn to_raw_encoder_props(&self) -> Result<lzma_sdk_c_sys::CLzmaEncProps, Error> {
        self.check_supported()?;

        let mut props = MaybeUninit::<lzma_sdk_c_sys::CLzmaEncProps>::zeroed();

        // SAFETY: `props` points to valid storage for the SDK to initialize with defaults.
        unsafe {
            lzma_sdk_c_sys::LzmaEncProps_Init(props.as_mut_ptr());
        }

        // SAFETY: `LzmaEncProps_Init` initialized all fields in the structure.
        let mut props = unsafe { props.assume_init() };

        // `level` only decides about options that are not set, and all of them are set here.
        props.dictSize = self.dict_size;
        props.lc = i32::from(self.lc);
        props.lp = i32::from(self.lp);
        props.pb = i32::from(self.pb);
        props.algo = self.algorithm as i32;
        props.fb = i32::from(self.fast_bytes);
        props.btMode = self.match_finder.is_binary_tree().into();
        props.numHashBytes = self.match_finder.hash_bytes();
        props.mc = match self.match_cycles {
            Some(match_cycles) => match_cycles.get(),
            None => self.automatic_match_cycles(),
        };

        #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
        if let Some(hash_out_bits) = self.hash_out_bits {
            props.numHashOutBits = hash_out_bits;
        }

        props.writeEndMark = self.end_marker as u32;
        props.numThreads = self.num_threads as i32;

        #[cfg(feature = "sdk-26-00")]
        if let Some(affinity_group) = self.affinity_group {
            props.affinityGroup = affinity_group;
        }

        #[cfg(not(feature = "sdk-9-20"))]
        if let Some(reduce_size) = self.reduce_size {
            props.reduceSize = reduce_size;
        }

        #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
        if let Some(affinity) = self.affinity {
            props.affinity = affinity;
        }

        #[cfg(feature = "sdk-26-00")]
        if let Some(affinity) = self.affinity_in_group {
            props.affinityInGroup = affinity;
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
    /// Sets the values of an `xz` preset, see [`Options::from_preset`].
    ///
    /// This replaces the dictionary size, `lc`, `lp`, `pb`, the algorithm, the match finder, the fast
    /// bytes and the match cycles, so call it before the setters for single values.
    pub fn preset(mut self, preset: Preset) -> Self {
        let Options {
            hash_out_bits,
            end_marker,
            num_threads,
            reduce_size,
            affinity_group,
            affinity,
            affinity_in_group,
            ..
        } = self.options;
        self.options = Options {
            hash_out_bits,
            end_marker,
            num_threads,
            reduce_size,
            affinity_group,
            affinity,
            affinity_in_group,
            ..Options::from_preset(preset)
        };
        self
    }

    /// Sets the dictionary size in bytes.
    ///
    /// Returns an error when `dict_size` is outside
    /// [`Options::MIN_DICT_SIZE`]..=[`Options::MAX_DICT_SIZE`].
    pub fn dict_size(mut self, dict_size: u32) -> Result<Self, Error> {
        self.options = self.options.with_dict_size(dict_size)?;
        Ok(self)
    }

    /// Sets the literal context bits (`lc`).
    pub fn literal_context_bits(mut self, lc: LiteralContextBits) -> Self {
        self.options.lc = lc;
        self
    }

    /// Sets the literal position bits (`lp`).
    pub fn literal_pos_bits(mut self, lp: LiteralPosBits) -> Self {
        self.options.lp = lp;
        self
    }

    /// Sets the position bits (`pb`).
    pub fn pos_bits(mut self, pb: PosBits) -> Self {
        self.options.pb = pb;
        self
    }

    /// Sets the encoder algorithm.
    pub fn algorithm(mut self, algorithm: Algorithm) -> Self {
        self.options.algorithm = algorithm;
        self
    }

    /// Sets the number of fast bytes.
    pub fn fast_bytes(mut self, fast_bytes: FastBytes) -> Self {
        self.options.fast_bytes = fast_bytes;
        self
    }

    /// Sets the match finder.
    pub fn match_finder(mut self, match_finder: MatchFinder) -> Self {
        self.options.match_finder = match_finder;
        self
    }

    /// Sets the number of bits in a hash of the match finder.
    ///
    /// The encoder uses no more bits than the dictionary size needs, at most 24 with
    /// [`MatchFinder::BinaryTree3`], and always 16 with [`MatchFinder::BinaryTree2`]. Only SDK 23.01 and
    /// newer have this option.
    ///
    /// Returns an error when `hash_out_bits` is outside 16..=32.
    pub fn hash_out_bits(mut self, hash_out_bits: u32) -> Result<Self, Error> {
        self.options = self.options.with_hash_out_bits(hash_out_bits)?;
        Ok(self)
    }

    /// Sets how many earlier positions the match finder tries at most for each byte.
    ///
    /// This is `depth` in liblzma, where 0 means automatic, so `NonZeroU32::new(depth)` converts it. With
    /// `None` the limit is 16 + `fast_bytes` / 2 for a binary tree and 4 + `fast_bytes` / 4 for a hash
    /// chain, as in liblzma. Large values can be very slow.
    pub fn match_cycles(mut self, match_cycles: Option<NonZeroU32>) -> Self {
        self.options.match_cycles = match_cycles;
        self
    }

    /// Sets whether the encoder should write an end marker.
    ///
    /// Only [`RawEncoder`](crate::RawEncoder) uses this option, see [`Options::with_end_marker`].
    pub fn end_marker(mut self, end_marker: EndMarkerMode) -> Self {
        self.options.end_marker = end_marker;
        self
    }

    /// Sets the number of threads of the SDK. It has no effect, because the SDK is built in
    /// single-thread mode. Use [`ThreadedEncoder`](crate::ThreadedEncoder) for several threads.
    ///
    /// Returns an error when `num_threads` is outside
    /// [`Options::MIN_NUM_THREADS`]..=[`Options::MAX_NUM_THREADS`].
    pub fn num_threads(mut self, num_threads: u32) -> Result<Self, Error> {
        self.options = self.options.with_num_threads(num_threads)?;
        Ok(self)
    }

    /// Hints the source size, so that the encoder does not use a larger dictionary than it needs.
    ///
    /// The dictionary size in the properties is the reduced one. SDK 16.04 and 19.00 round it up to 2^n
    /// or 2^n + 2^(n-1), which can be more than the dictionary size of the options. The input may
    /// be larger than the hint, but then it compresses worse. SDK 9.20 does not have this option.
    pub fn reduce_size(mut self, reduce_size: u64) -> Self {
        self.options.reduce_size = Some(reduce_size);
        self
    }

    /// Sets the affinity group for SDK worker threads.
    ///
    /// Only SDK 26.00 has this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn affinity_group(mut self, affinity_group: i32) -> Self {
        self.options.affinity_group = Some(affinity_group);
        self
    }

    /// Sets the CPU affinity mask for SDK worker threads.
    ///
    /// Only SDK 23.01 and newer have this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn affinity(mut self, affinity: u64) -> Self {
        self.options.affinity = Some(affinity);
        self
    }

    /// Sets the affinity mask within the selected SDK thread group.
    ///
    /// Only SDK 26.00 has this option. It has no effect, because the SDK is built in
    /// single-thread mode.
    pub fn affinity_in_group(mut self, affinity: u64) -> Self {
        self.options.affinity_in_group = Some(affinity);
        self
    }

    /// Builds the configured raw `LZMA` options value.
    pub fn build(self) -> Options {
        self.options
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::{
        Algorithm, EndMarkerMode, FastBytes, LiteralContextBits, LiteralPosBits, MatchFinder,
        Options, PosBits, Preset,
    };
    use crate::Error;

    fn preset(level: u32, is_extreme: bool) -> Preset {
        Preset::new(level).unwrap().with_extreme(is_extreme)
    }

    #[test]
    fn presets_have_the_values_of_xz() {
        use Algorithm::{Fast, Normal};
        use MatchFinder::{BinaryTree4, HashChain4};

        const KIB: u32 = 1 << 10;
        const MIB: u32 = 1 << 20;
        // The last value is the match-cycle limit that the SDK gets, 0 in the column before it means
        // automatic.
        let table = [
            (0, false, 256 * KIB, Fast, HashChain4, 128, 4, 4),
            (1, false, MIB, Fast, HashChain4, 128, 8, 8),
            (2, false, 2 * MIB, Fast, HashChain4, 273, 24, 24),
            (3, false, 4 * MIB, Fast, HashChain4, 273, 48, 48),
            (4, false, 4 * MIB, Normal, BinaryTree4, 16, 0, 24),
            (5, false, 8 * MIB, Normal, BinaryTree4, 32, 0, 32),
            (6, false, 8 * MIB, Normal, BinaryTree4, 64, 0, 48),
            (7, false, 16 * MIB, Normal, BinaryTree4, 64, 0, 48),
            (8, false, 32 * MIB, Normal, BinaryTree4, 64, 0, 48),
            (9, false, 64 * MIB, Normal, BinaryTree4, 64, 0, 48),
            (0, true, 256 * KIB, Normal, BinaryTree4, 273, 512, 512),
            (1, true, MIB, Normal, BinaryTree4, 273, 512, 512),
            (2, true, 2 * MIB, Normal, BinaryTree4, 273, 512, 512),
            (3, true, 4 * MIB, Normal, BinaryTree4, 192, 0, 112),
            (4, true, 4 * MIB, Normal, BinaryTree4, 273, 512, 512),
            (5, true, 8 * MIB, Normal, BinaryTree4, 192, 0, 112),
            (6, true, 8 * MIB, Normal, BinaryTree4, 273, 512, 512),
            (7, true, 16 * MIB, Normal, BinaryTree4, 273, 512, 512),
            (8, true, 32 * MIB, Normal, BinaryTree4, 273, 512, 512),
            (9, true, 64 * MIB, Normal, BinaryTree4, 273, 512, 512),
        ];
        for (level, is_extreme, dict_size, algorithm, finder, fast_bytes, cycles, raw_cycles) in
            table
        {
            let options = Options::from_preset(preset(level, is_extreme));
            let context = format!("level {level}, extreme {is_extreme}");
            assert_eq!(options.dict_size(), dict_size, "{context}");
            assert_eq!(options.algorithm(), algorithm, "{context}");
            assert_eq!(options.match_finder(), finder, "{context}");
            assert_eq!(options.fast_bytes().get(), fast_bytes, "{context}");
            assert_eq!(options.match_cycles().unwrap_or(0), cycles, "{context}");
            assert_eq!(options.lc().get(), 3, "{context}");
            assert_eq!(options.lp().get(), 0, "{context}");
            assert_eq!(options.pb().get(), 2, "{context}");

            let props = options.to_raw_encoder_props().unwrap();
            assert_eq!(props.dictSize, dict_size, "{context}");
            assert_eq!(props.algo, algorithm as i32, "{context}");
            assert_eq!(props.btMode, i32::from(finder == BinaryTree4), "{context}");
            assert_eq!(props.numHashBytes, 4, "{context}");
            assert_eq!(props.fb, fast_bytes as i32, "{context}");
            assert_eq!(props.mc, raw_cycles, "{context}");
            assert_eq!((props.lc, props.lp, props.pb), (3, 0, 2), "{context}");
        }
    }

    #[test]
    fn the_default_is_preset_6() {
        let options = Options::default();
        assert_eq!(options, Options::from_preset(preset(6, false)));
        assert_eq!(options, Options::builder().build());
        assert_eq!(options.fast_bytes(), FastBytes::DEFAULT);
        assert_eq!(options.lc(), LiteralContextBits::DEFAULT);
        assert_eq!(options.lp(), LiteralPosBits::DEFAULT);
        assert_eq!(options.pb(), PosBits::DEFAULT);
        assert_eq!(options.end_marker(), EndMarkerMode::Disabled);
        assert_eq!(options.num_threads(), Options::DEFAULT_NUM_THREADS);
    }

    #[test]
    fn setters_after_a_preset_replace_single_values() {
        let options = Options::builder()
            .end_marker(EndMarkerMode::Enabled)
            .reduce_size(5000)
            .fast_bytes(FastBytes::MIN)
            .preset(preset(1, false))
            .match_cycles(None)
            .literal_context_bits(LiteralContextBits::MIN)
            .build();
        let expected = Options {
            end_marker: EndMarkerMode::Enabled,
            reduce_size: Some(5000),
            match_cycles: None,
            lc: LiteralContextBits::MIN,
            ..Options::from_preset(preset(1, false))
        };
        assert_eq!(options, expected);
    }

    #[test]
    fn single_options_reach_the_sdk() {
        let options = Options::builder()
            .dict_size(123_456)
            .unwrap()
            .literal_context_bits(LiteralContextBits::new(1).unwrap())
            .literal_pos_bits(LiteralPosBits::new(4).unwrap())
            .pos_bits(PosBits::new(3).unwrap())
            .algorithm(Algorithm::Fast)
            .fast_bytes(FastBytes::new(77).unwrap())
            .match_cycles(NonZeroU32::new(u32::MAX))
            .end_marker(EndMarkerMode::Enabled)
            .num_threads(2)
            .unwrap()
            .build();
        let props = options.to_raw_encoder_props().unwrap();
        assert_eq!(props.dictSize, 123_456);
        assert_eq!((props.lc, props.lp, props.pb), (1, 4, 3));
        assert_eq!((props.algo, props.fb, props.mc), (0, 77, u32::MAX));
        assert_eq!((props.writeEndMark, props.numThreads), (1, 2));

        for (finder, bt_mode, hash_bytes, match_cycles) in [
            (MatchFinder::HashChain4, 0, 4, 4 + 77 / 4),
            (MatchFinder::BinaryTree2, 1, 2, 16 + 77 / 2),
            (MatchFinder::BinaryTree3, 1, 3, 16 + 77 / 2),
            (MatchFinder::BinaryTree4, 1, 4, 16 + 77 / 2),
        ] {
            let options = Options::builder()
                .match_finder(finder)
                .fast_bytes(FastBytes::new(77).unwrap())
                .build();
            let props = options.to_raw_encoder_props().unwrap();
            assert_eq!(props.btMode, bt_mode, "{finder:?}");
            assert_eq!(props.numHashBytes, hash_bytes, "{finder:?}");
            assert_eq!(props.mc, match_cycles, "{finder:?}");
        }
    }

    #[test]
    fn the_dictionary_size_has_limits() {
        for size in [Options::MIN_DICT_SIZE, Options::MAX_DICT_SIZE] {
            let options = Options::default().with_dict_size(size).unwrap();
            assert_eq!(options.dict_size(), size);
        }
        for size in [0, 4095, Options::MAX_DICT_SIZE + 1, u32::MAX] {
            let result = Options::default().with_dict_size(size);
            assert!(matches!(result, Err(Error::InvalidOption { .. })), "{size}");
            assert!(Options::builder().dict_size(size).is_err(), "{size}");
        }
    }

    #[test]
    fn hash_bits_that_the_sdk_would_replace_are_refused() {
        for bits in [0, 15, 33, 256] {
            assert!(Options::default().with_hash_out_bits(bits).is_err());
            assert!(Options::builder().hash_out_bits(bits).is_err());
        }
    }

    /// Checks that `options` works exactly if `is_supported` is true.
    fn assert_supported(options: Options, is_supported: bool) {
        let error = options.to_raw_encoder_props().err();
        if is_supported {
            assert_eq!(error, None, "{options:?}");
        } else {
            assert!(
                matches!(error, Some(Error::UnsupportedFeature(_))),
                "{options:?}"
            );
        }
    }

    #[test]
    fn options_that_the_sdk_does_not_have_are_refused() {
        let is_since_23 = cfg!(any(feature = "sdk-23-01", feature = "sdk-26-00"));
        let is_26 = cfg!(feature = "sdk-26-00");
        let options = Options::default;
        assert_supported(options().with_reduce_size(1), !cfg!(feature = "sdk-9-20"));
        assert_supported(options().with_hash_out_bits(16).unwrap(), is_since_23);
        assert_supported(options().with_affinity(1), is_since_23);
        assert_supported(options().with_affinity_group(1), is_26);
        assert_supported(options().with_affinity_in_group(1), is_26);
    }

    #[cfg(not(feature = "sdk-9-20"))]
    #[test]
    fn the_size_hint_reaches_the_sdk() {
        let props = Options::default()
            .with_reduce_size(5000)
            .to_raw_encoder_props()
            .unwrap();
        assert_eq!(props.reduceSize, 5000);
    }

    #[cfg(any(feature = "sdk-23-01", feature = "sdk-26-00"))]
    #[test]
    fn newer_options_reach_the_sdk() {
        let options = Options::default()
            .with_hash_out_bits(20)
            .unwrap()
            .with_affinity(5);
        let props = options.to_raw_encoder_props().unwrap();
        assert_eq!((props.numHashOutBits, props.affinity), (20, 5));

        #[cfg(feature = "sdk-26-00")]
        {
            let options = options.with_affinity_group(6).with_affinity_in_group(7);
            let props = options.to_raw_encoder_props().unwrap();
            assert_eq!((props.affinityGroup, props.affinityInGroup), (6, 7));
        }
    }
}
