//! Options of the decoders that read the headers of a file.

use crate::check::Check;

/// Why a decoder has stopped after the start of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckNotice {
    /// The stream has no integrity check.
    NoCheck,
    /// The stream has a check with this reserved ID. The data is decoded, but not verified.
    UnsupportedCheck(u8),
    /// The stream has a check with this ID.
    Check(u8),
}

/// Options of [`Decoder`](crate::Decoder), [`LzipDecoder`](crate::LzipDecoder) and
/// [`AutoDecoder`](crate::AutoDecoder). [`ThreadedDecoder`](crate::ThreadedDecoder) has them as a part
/// of its own options.
///
/// By default a decoder has no memory limit, accepts several streams, verifies the integrity checks
/// and does not stop to tell about them. The members of an `.lz` file count as streams here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderOptions {
    pub(crate) memory_limit: u64,
    pub(crate) concatenated: bool,
    pub(crate) ignore_check: bool,
    tell_no_check: bool,
    tell_unsupported_check: bool,
    tell_any_check: bool,
}

impl Default for DecoderOptions {
    fn default() -> Self {
        Self {
            memory_limit: u64::MAX,
            concatenated: true,
            ignore_check: false,
            tell_no_check: false,
            tell_unsupported_check: false,
            tell_any_check: false,
        }
    }
}

impl DecoderOptions {
    /// Creates the default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the largest number of bytes that the decoder may request. `u64::MAX` means no limit.
    ///
    /// Data that needs more fails with [`Error::MemoryLimit`](crate::Error::MemoryLimit) before
    /// anything is allocated for it. See
    /// [`Decoder::set_memory_limit`](crate::Decoder::set_memory_limit).
    pub fn with_memory_limit(mut self, limit: u64) -> Self {
        self.memory_limit = limit;
        self
    }

    /// Sets whether the input may hold several streams.
    ///
    /// If not, the decoder is finished after the first stream and does not consume what follows. If so,
    /// it depends on the format what may follow after a stream:
    ///
    /// - `.xz`: stream padding and other streams, and nothing else
    /// - `.lz`: other members, and then any data that does not start like a member. See
    ///   [`LzipDecoder`](crate::LzipDecoder)
    /// - `.lzma`: nothing, because such a file has only one stream
    pub fn with_concatenated(mut self, concatenated: bool) -> Self {
        self.concatenated = concatenated;
        self
    }

    /// Sets whether to skip the integrity checks of the data. The CRC32 of headers and the index of an
    /// `.xz` file and the sizes in an `.lz` file are still verified.
    pub fn with_ignore_check(mut self, ignore: bool) -> Self {
        self.ignore_check = ignore;
        self
    }

    /// Sets whether to stop at the start of a stream that has no integrity check.
    ///
    /// [`Decoder::check_notice`](crate::Decoder::check_notice) then returns [`CheckNotice::NoCheck`].
    pub fn with_tell_no_check(mut self, tell: bool) -> Self {
        self.tell_no_check = tell;
        self
    }

    /// Sets whether to stop at the start of a stream with a check that the crate cannot verify.
    ///
    /// [`Decoder::check_notice`](crate::Decoder::check_notice) then returns
    /// [`CheckNotice::UnsupportedCheck`].
    pub fn with_tell_unsupported_check(mut self, tell: bool) -> Self {
        self.tell_unsupported_check = tell;
        self
    }

    /// Sets whether to stop at the start of every stream.
    ///
    /// [`Decoder::check_notice`](crate::Decoder::check_notice) then returns [`CheckNotice::Check`], or
    /// one of the other values if the options ask for it.
    pub fn with_tell_any_check(mut self, tell: bool) -> Self {
        self.tell_any_check = tell;
        self
    }

    /// Returns the notice for a stream with this check, if the caller wants to know about it.
    pub(crate) fn check_notice(&self, check_id: u8) -> Option<CheckNotice> {
        match Check::from_id(check_id) {
            Some(Check::None) if self.tell_no_check => Some(CheckNotice::NoCheck),
            None if self.tell_unsupported_check => Some(CheckNotice::UnsupportedCheck(check_id)),
            _ => self.tell_any_check.then_some(CheckNotice::Check(check_id)),
        }
    }
}
