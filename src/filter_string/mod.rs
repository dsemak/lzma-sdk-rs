//! Filter chains as text, in the syntax of `xz --filters`.
//!
//! [`Chain::parse`] reads strings like `x86 lzma2:preset=9e,dict=32MiB` or `6e`, [`Chain::print`] writes
//! them, and [`list_filters`] tells which filters and options there are. The accepted strings, the
//! texts and the error messages are the same as in liblzma. Filters that the selected SDK version does
//! not have are unknown names.
//!
//! ```
//! use lzma_sdk::filter_string::{Chain, FilterSet, ShownOptions, Style};
//!
//! let chain = Chain::parse("x86 lzma2:preset=1,dict=3MiB", FilterSet::Xz)?;
//! assert_eq!(chain.filters().len(), 1);
//!
//! let style = Style::new(ShownOptions::Decoder).with_long_options(true);
//! assert_eq!(chain.print(style), "--x86 --lzma2=dict=3MiB");
//!
//! let error = Chain::parse("x86 lzma2:dict=1TiB", FilterSet::Xz).unwrap_err();
//! assert_eq!(error.position(), 16);
//! assert_eq!(error.to_string(), "Invalid multiplier suffix (KiB, MiB, or GiB)");
//! # Ok::<(), lzma_sdk::filter_string::ParseError>(())
//! ```

use std::num::NonZeroU32;

use crate::coder::check_count;
use crate::error::{invalid_option, Result};
use crate::lzma::{self, Algorithm, FastBytes, LiteralContextBits, LiteralPosBits, PosBits};
use crate::xz::BlockHeader;
use crate::{lzma2, BranchFilter, Filter, Lzma2Options, LzmaOptions, Preset, XzOptions};

mod parse;
mod print;
mod table;

pub use parse::ParseError;
pub use print::{list_filter, list_filters};

/// Match finder of [`LzmaFilterOptions`].
///
/// Unlike [`lzma::MatchFinder`], it has `hc3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchFinder {
    /// Hash chain with three hash bytes, `hc3`.
    HashChain3,
    /// Hash chain with four hash bytes, `hc4`.
    HashChain4,
    /// Binary tree with two hash bytes, `bt2`.
    BinaryTree2,
    /// Binary tree with three hash bytes, `bt3`.
    BinaryTree3,
    /// Binary tree with four hash bytes, `bt4`.
    BinaryTree4,
}

/// The options of `lzma1` and `lzma2`, exactly as they are in a string.
///
/// The syntax allows more than the SDK. [`Self::to_lzma_options`] returns the options for an encoder. The
/// fields can have any value, but [`Chain::parse`] accepts only the ranges that are given here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LzmaFilterOptions {
    /// Dictionary size in bytes, `dict`. From 4 KiB to 1536 MiB, or to
    /// [`LzmaOptions::MAX_DICT_SIZE`] if that is less.
    pub dict_size: u32,
    /// Literal context bits, `lc`. From 0 to 4, and the sum with `lp` is at most 4.
    pub lc: u32,
    /// Literal position bits, `lp`. From 0 to 4.
    pub lp: u32,
    /// Position bits, `pb`. From 0 to 4.
    pub pb: u32,
    /// Algorithm, `mode`.
    pub algorithm: Algorithm,
    /// Nice length, `nice`. From 2 to 273.
    pub nice_len: u32,
    /// Match finder, `mf`.
    pub match_finder: MatchFinder,
    /// Largest search depth of the match finder, `depth`. 0 means automatic.
    pub depth: u32,
}

impl LzmaFilterOptions {
    /// Returns the values of liblzma for `preset`. They differ from [`LzmaOptions::from_preset`] only
    /// for level 0, which has `hc3` here.
    pub fn from_preset(preset: Preset) -> Self {
        let mut options = Self::from(&LzmaOptions::from_preset(preset));
        if preset.level() == 0 && !preset.is_extreme() {
            options.match_finder = MatchFinder::HashChain3;
        }
        options
    }

    /// Converts the options for an encoder.
    ///
    /// The SDK does not have all values. `hc3` becomes `hc4`, a nice length of less than 5 becomes 5, and
    /// a depth of 0 becomes `None`. liblzma also raises a nice length that is less than the number of hash
    /// bytes of the match finder.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`](crate::Error::InvalidOption) if a value is too large, or if the
    /// dictionary size is not in [`LzmaOptions::MIN_DICT_SIZE`]..=[`LzmaOptions::MAX_DICT_SIZE`].
    pub fn to_lzma_options(&self) -> Result<LzmaOptions> {
        let match_finder = match self.match_finder {
            MatchFinder::HashChain3 | MatchFinder::HashChain4 => lzma::MatchFinder::HashChain4,
            MatchFinder::BinaryTree2 => lzma::MatchFinder::BinaryTree2,
            MatchFinder::BinaryTree3 => lzma::MatchFinder::BinaryTree3,
            MatchFinder::BinaryTree4 => lzma::MatchFinder::BinaryTree4,
        };
        Ok(LzmaOptions::builder()
            .dict_size(self.dict_size)?
            .literal_context_bits(LiteralContextBits::new(self.lc)?)
            .literal_pos_bits(LiteralPosBits::new(self.lp)?)
            .pos_bits(PosBits::new(self.pb)?)
            .algorithm(self.algorithm)
            .fast_bytes(FastBytes::new(self.nice_len.max(FastBytes::MIN.get()))?)
            .match_finder(match_finder)
            .match_cycles(NonZeroU32::new(self.depth))
            .build())
    }
}

/// Takes the options that the syntax has. The end marker, the size hint, the number of hash bits and the
/// thread options are left out.
impl From<&LzmaOptions> for LzmaFilterOptions {
    fn from(options: &LzmaOptions) -> Self {
        Self {
            dict_size: options.dict_size(),
            lc: options.lc().get(),
            lp: options.lp().get(),
            pb: options.pb().get(),
            algorithm: options.algorithm(),
            nice_len: options.fast_bytes().get(),
            match_finder: match options.match_finder() {
                lzma::MatchFinder::HashChain4 => MatchFinder::HashChain4,
                lzma::MatchFinder::BinaryTree2 => MatchFinder::BinaryTree2,
                lzma::MatchFinder::BinaryTree3 => MatchFinder::BinaryTree3,
                lzma::MatchFinder::BinaryTree4 => MatchFinder::BinaryTree4,
            },
            depth: options.match_cycles().unwrap_or(0),
        }
    }
}

/// The filter at the end of a [`Chain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastFilter {
    /// Raw `LZMA`, `lzma1`. It cannot be used in `.xz` files.
    Lzma1(LzmaFilterOptions),
    /// `LZMA2`, `lzma2`.
    Lzma2(LzmaFilterOptions),
}

impl LastFilter {
    /// Returns the options of the filter.
    pub fn options(&self) -> &LzmaFilterOptions {
        match self {
            Self::Lzma1(options) | Self::Lzma2(options) => options,
        }
    }
}

/// Up to three filters and then `LZMA` or `LZMA2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    filters: Vec<Filter>,
    last: LastFilter,
}

impl Chain {
    /// Creates a chain. `filters` are in the order in which an encoder applies them.
    ///
    /// The start offsets of branch filters are not checked here and by [`Self::parse`], as in liblzma. The
    /// encoders and decoders refuse an offset that is not aligned.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`](crate::Error::InvalidOption) if there are more than three filters
    /// or a delta distance is not valid, or
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version does
    /// not have a filter.
    pub fn new(filters: &[Filter], last: LastFilter) -> Result<Self> {
        check_count(filters)?;
        for filter in filters {
            filter.check_except_offset()?;
        }
        Ok(Self {
            filters: filters.to_vec(),
            last,
        })
    }

    /// Parses a chain or a preset in the syntax of `xz --filters`.
    ///
    /// A preset like `6` or `9e` gives a chain with only `LZMA2`. An option that is not in the string has
    /// the value of preset 6, a start offset of 0 or a distance of 1.
    ///
    /// # Errors
    ///
    /// Returns the message of liblzma and its position in `input`.
    pub fn parse(input: &str, set: FilterSet) -> std::result::Result<Self, ParseError> {
        parse::parse_chain(input, set)
    }

    /// Returns the chain as text.
    ///
    /// If all options are in the ranges of the syntax, [`Self::parse`] returns the same chain for a text
    /// with [`ShownOptions::Encoder`].
    pub fn print(&self, style: Style) -> String {
        print::print_chain(self, style)
    }

    /// Returns the filters before `LZMA` or `LZMA2`, in the order in which an encoder applies them.
    pub fn filters(&self) -> &[Filter] {
        &self.filters
    }

    /// Returns `LZMA` or `LZMA2` with its options.
    pub fn last(&self) -> &LastFilter {
        &self.last
    }

    /// Returns the `LZMA2` options for an encoder, see [`LzmaFilterOptions::to_lzma_options`]. The filters
    /// are not a part of them. The sum of `lc` and `lp` is not checked here. The encoders refuse a sum of
    /// more than 4.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`](crate::Error::InvalidOption) if the chain ends with
    /// [`LastFilter::Lzma1`] or a value is not valid.
    pub fn to_lzma2_options(&self) -> Result<Lzma2Options> {
        match &self.last {
            LastFilter::Lzma2(options) => {
                Ok(Lzma2Options::default().with_lzma_options(options.to_lzma_options()?))
            }
            LastFilter::Lzma1(_) => Err(invalid_option(
                "filters".into(),
                "expected LZMA2 at the end of the chain".into(),
            )),
        }
    }

    /// Returns the options of an `XZ` encoder with this chain, filters included. Everything else has its
    /// default.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::to_lzma2_options`].
    pub fn to_xz_options(&self) -> Result<XzOptions> {
        Ok(XzOptions::default()
            .with_lzma2_options(self.to_lzma2_options()?)
            .with_filters(&self.filters))
    }

    /// Returns the most memory in bytes that an encoder with this chain requests.
    ///
    /// With `LZMA` this is for [`RawEncoder`](crate::RawEncoder) and
    /// [`AloneEncoder`](crate::AloneEncoder), and with `LZMA2` for [`Lzma2Encoder`](crate::Lzma2Encoder)
    /// and an [`Encoder`](crate::Encoder) without a block size. The index of the `XZ` stream and the
    /// overhead of the system allocator are not included.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`LzmaFilterOptions::to_lzma_options`].
    pub fn encoder_memory_usage(&self) -> Result<u64> {
        match &self.last {
            LastFilter::Lzma1(options) => options.to_lzma_options()?.memory_usage(),
            LastFilter::Lzma2(_) => self.to_lzma2_options()?.memory_usage(),
        }
    }

    /// Returns the most memory in bytes that a decoder needs for data made with this chain.
    ///
    /// With `LZMA` this is for [`RawDecoder`](crate::RawDecoder) and
    /// [`AloneDecoder`](crate::AloneDecoder), and with `LZMA2` for [`Lzma2Decoder`](crate::Lzma2Decoder)
    /// and [`Decoder`](crate::Decoder). For a chain from a [`BlockHeader`] it is the same as
    /// [`BlockHeader::memory_usage`]. The overhead of the system allocator is not included.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`](crate::Error::InvalidOption) if `lc` or `lp` of `LZMA` is too large.
    pub fn decoder_memory_usage(&self) -> Result<u64> {
        let count = self.filters.len();
        Ok(match &self.last {
            LastFilter::Lzma1(options) => {
                let lc = LiteralContextBits::new(options.lc)?;
                let lp = LiteralPosBits::new(options.lp)?;
                lzma::stream_decoder_memory(lc.get() + lp.get(), options.dict_size, count)
            }
            LastFilter::Lzma2(options) => lzma2::stream_decoder_memory(options.dict_size, count),
        })
    }
}

/// Returns a chain with only `LZMA2`.
impl From<Preset> for Chain {
    fn from(preset: Preset) -> Self {
        Self {
            filters: Vec::new(),
            last: LastFilter::Lzma2(LzmaFilterOptions::from_preset(preset)),
        }
    }
}

/// Takes the filters and the dictionary size of a block. The header does not have the other options, so
/// they have the values of preset 6. Print such a chain with [`ShownOptions::Decoder`], which leaves them
/// out.
impl From<&BlockHeader> for Chain {
    fn from(header: &BlockHeader) -> Self {
        Self {
            filters: header.filters().to_vec(),
            last: LastFilter::Lzma2(LzmaFilterOptions {
                dict_size: header.dict_size(),
                ..LzmaFilterOptions::from_preset(Preset::DEFAULT)
            }),
        }
    }
}

/// Which filters [`Chain::parse`] accepts and [`list_filters`] lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterSet {
    /// The filters of `.xz` files, which are all but `lzma1`.
    Xz,
    /// All filters.
    All,
}

/// A filter without its options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    /// Raw `LZMA`.
    Lzma1,
    /// `LZMA2`.
    Lzma2,
    /// A branch filter, [`Filter::Branch`].
    Branch(BranchFilter),
    /// The delta filter, [`Filter::Delta`].
    Delta,
}

/// Which options [`Style`] shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownOptions {
    /// Only the names of the filters.
    None,
    /// All options of the encoders.
    Encoder,
    /// Only the options that a decoder needs.
    Decoder,
}

/// How chains and lists of filters are printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    options: ShownOptions,
    is_long: bool,
    has_spaces: bool,
}

impl Style {
    /// Creates the style of `x86 lzma2:dict=8MiB`, with these options.
    pub fn new(options: ShownOptions) -> Self {
        Self {
            options,
            is_long: false,
            has_spaces: true,
        }
    }

    /// Sets whether to print filters like the long options of `xz`: `--x86 --lzma2=dict=8MiB`.
    pub fn with_long_options(mut self, is_long: bool) -> Self {
        self.is_long = is_long;
        self
    }

    /// Sets whether there are spaces between filters. Without them `--` separates the filters.
    pub fn with_spaces(mut self, has_spaces: bool) -> Self {
        self.has_spaces = has_spaces;
        self
    }
}

#[cfg(test)]
mod tests;
