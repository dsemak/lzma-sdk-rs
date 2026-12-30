//! Options of the `XZ` decoder.

/// Options of a [`Decoder`](super::Decoder).
///
/// By default the decoder has no memory limit, accepts several streams, verifies the integrity checks
/// and does not stop to tell about them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderOptions {
    pub(super) memory_limit: u64,
    pub(super) concatenated: bool,
    pub(super) ignore_check: bool,
    pub(super) tell_no_check: bool,
    pub(super) tell_unsupported_check: bool,
    pub(super) tell_any_check: bool,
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
    /// A block that needs more fails with [`Error::MemoryLimit`](crate::Error::MemoryLimit) before
    /// anything is allocated for it. See
    /// [`Decoder::set_memory_limit`](super::Decoder::set_memory_limit).
    pub fn with_memory_limit(mut self, limit: u64) -> Self {
        self.memory_limit = limit;
        self
    }

    /// Sets whether the input may hold several streams with stream padding after each of them.
    ///
    /// If not, the decoder is finished after the first stream and does not consume what follows.
    pub fn with_concatenated(mut self, concatenated: bool) -> Self {
        self.concatenated = concatenated;
        self
    }

    /// Sets whether to skip the integrity checks of the blocks. The CRC32 of headers and the index are
    /// still verified.
    pub fn with_ignore_check(mut self, ignore: bool) -> Self {
        self.ignore_check = ignore;
        self
    }

    /// Sets whether to stop after the header of a stream that has no integrity check.
    ///
    /// [`Decoder::check_notice`](super::Decoder::check_notice) then returns
    /// [`CheckNotice::NoCheck`](super::CheckNotice::NoCheck).
    pub fn with_tell_no_check(mut self, tell: bool) -> Self {
        self.tell_no_check = tell;
        self
    }

    /// Sets whether to stop after the header of a stream with a check that the crate cannot verify.
    ///
    /// [`Decoder::check_notice`](super::Decoder::check_notice) then returns
    /// [`CheckNotice::UnsupportedCheck`](super::CheckNotice::UnsupportedCheck).
    pub fn with_tell_unsupported_check(mut self, tell: bool) -> Self {
        self.tell_unsupported_check = tell;
        self
    }

    /// Sets whether to stop after the header of every stream.
    ///
    /// [`Decoder::check_notice`](super::Decoder::check_notice) then returns
    /// [`CheckNotice::Check`](super::CheckNotice::Check), or one of the other values if the options ask
    /// for it.
    pub fn with_tell_any_check(mut self, tell: bool) -> Self {
        self.tell_any_check = tell;
        self
    }
}
