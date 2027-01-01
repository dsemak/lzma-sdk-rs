//! Safe, idiomatic wrappers for raw `LZMA` streams.
//!
//! It has the options, the properties and the streaming encoder and decoder. The properties are not a
//! part of the stream, so a decoder needs them from somewhere else.

mod decoder;
mod encoder;
mod options;
mod props;

pub use options::Options as LzmaOptions;
pub use options::OptionsBuilder as LzmaOptionsBuilder;
pub use options::{Algorithm, EndMarkerMode, MatchFinder};
pub use options::{FastBytes, LiteralContextBits, LiteralPosBits, PosBits, Preset};

pub(crate) use decoder::{decoder_memory, stream_decoder_memory, SdkDecoder, StreamEnd};

pub use decoder::Decoder as RawDecoder;

pub use encoder::Encoder as RawEncoder;

pub(crate) use props::round_dict_size;
pub use props::Props as LzmaProps;
pub use props::LZMA_PROPS_SIZE;

pub use crate::action::Action;
pub use crate::action::Action as LzmaAction;

/// Finish mode used by decode operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishMode {
    /// Decode as much as possible without requiring the stream to end.
    Any,
    /// Require the current call to finish the stream.
    End,
}

impl FinishMode {
    pub(crate) fn as_raw(self) -> lzma_sdk_c_sys::ELzmaFinishMode {
        match self {
            Self::Any => lzma_sdk_c_sys::ELzmaFinishMode_LZMA_FINISH_ANY,
            Self::End => lzma_sdk_c_sys::ELzmaFinishMode_LZMA_FINISH_END,
        }
    }
}
