//! Streaming `.lzma` encoder.

use std::fmt;

use crate::coder::fmt_coder;
use crate::error::{invalid_option, Result};
use crate::lzma::{round_dict_size, EndMarkerMode};
use crate::lzma2::MAX_LC_LP;
use crate::{LzmaAction, LzmaOptions, RawEncoder, LZMA_PROPS_SIZE};

use super::{LZMA_ALONE_HEADER_SIZE, UNKNOWN_UNCOMPRESSED_SIZE};

/// Streaming `.lzma` encoder built on top of the raw-LZMA encoder.
///
/// The header does not store the size of the data, so the stream always ends with an end marker.
///
/// The dictionary size in the header is rounded up to 2^n or 2^n + 2^(n-1), because `xz` refuses
/// files with other sizes.
pub struct Encoder {
    inner: RawEncoder,
}

impl Encoder {
    /// Creates a new `.lzma` encoder and allocates its memory.
    ///
    /// The end marker option is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOption`](crate::Error::InvalidOption) if `lc` and `lp` together are more
    /// than 4, because `xz` refuses such files,
    /// [`Error::UnsupportedFeature`](crate::Error::UnsupportedFeature) if the selected SDK version does
    /// not have an option, [`Error::Param`](crate::Error::Param) if the SDK does not accept the options,
    /// or [`Error::Mem`](crate::Error::Mem) if there is not enough memory.
    pub fn new(options: LzmaOptions) -> Result<Self> {
        if options.lc().get() + options.lp().get() > MAX_LC_LP {
            return Err(invalid_option(
                "lc".into(),
                format!("expected a sum of lc and lp of at most {MAX_LC_LP} for .lzma"),
            ));
        }
        let options = options.with_end_marker(EndMarkerMode::Enabled);
        Ok(Self {
            inner: RawEncoder::with_header(options, encode_header)?,
        })
    }

    /// Encodes the next chunk of input. The first bytes written are the header.
    ///
    /// The input, the output and the errors work as in [`RawEncoder::process`].
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: LzmaAction,
    ) -> Result<(usize, usize)> {
        self.inner.process(input, output, action)
    }

    /// Returns `true` once all output has been drained.
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Returns the total number of source bytes accepted by the encoder.
    pub fn total_in(&self) -> u64 {
        self.inner.total_in()
    }

    /// Returns the total number of encoded bytes written through [`Self::process`], with the header.
    pub fn total_out(&self) -> u64 {
        self.inner.total_out()
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = (self.total_in(), self.total_out());
        fmt_coder(formatter, "AloneEncoder", totals, self.is_finished())
    }
}

/// Returns the header of a stream of unknown size.
pub(super) fn encode_header(props: [u8; LZMA_PROPS_SIZE]) -> [u8; LZMA_ALONE_HEADER_SIZE] {
    let mut header = [0_u8; LZMA_ALONE_HEADER_SIZE];
    let (props_part, size_part) = header.split_at_mut(LZMA_PROPS_SIZE);
    let [lc_lp_pb, dict_size @ ..] = props;
    props_part[0] = lc_lp_pb;
    props_part[1..].copy_from_slice(&round_dict_size(u32::from_le_bytes(dict_size)).to_le_bytes());
    size_part.copy_from_slice(&UNKNOWN_UNCOMPRESSED_SIZE.to_le_bytes());
    header
}
