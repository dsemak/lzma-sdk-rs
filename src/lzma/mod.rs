//! Safe, idiomatic wrappers for raw `LZMA` streams.
//!
//! It has the options, the properties and the streaming encoder and decoder. The properties are not a
//! part of the stream, so a decoder needs them from somewhere else.

mod decoder;
mod encoder;
mod options;
mod props;
mod sdk_decoder;

pub use options::Options as LzmaOptions;
pub use options::OptionsBuilder as LzmaOptionsBuilder;
pub use options::{Algorithm, EndMarkerMode, MatchFinder};
pub use options::{FastBytes, LiteralContextBits, LiteralPosBits, PosBits, Preset};

pub use decoder::Decoder as RawDecoder;

pub use encoder::Encoder as RawEncoder;

pub(crate) use props::round_dict_size;
pub use props::Props as LzmaProps;
pub use props::LZMA_PROPS_SIZE;

pub(crate) use sdk_decoder::{
    decoder_memory, stream_decoder_memory, FinishMode, SdkDecoder, StreamEnd,
};

pub use crate::action::Action;
pub use crate::action::Action as LzmaAction;
