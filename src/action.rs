//! The action that the caller passes to an encoder or a decoder with every call.

/// High-level action used by the owned encoder and decoder wrappers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Continue encoding or decoding input without finalizing the stream.
    Run,
    /// No more input follows after this call's input. Finalize the current stream and flush all
    /// remaining output.
    ///
    /// The output does not have to fit in one call. Repeat the call with the input that is left
    /// until the encoder or decoder is finished.
    Finish,
    /// Write everything that is needed to decode the input so far, and keep the dictionary.
    ///
    /// This and the other flushing actions work as in `lzma_code` of liblzma. The output does not
    /// have to fit in one call: repeat the call with the same action and the input that is left
    /// until `is_flushed()` of the encoder returns `true`. After that any action may follow.
    ///
    /// Each flush makes the output larger. With a binary tree match finder no matches start in the
    /// last bytes before the flush, up to the number of fast bytes. Later input can still refer to
    /// these bytes.
    ///
    /// The `LZMA2` and the `XZ` encoder support this action, but not with branch filters or with sizes in
    /// the block headers. [`ThreadedEncoder`](crate::ThreadedEncoder) does not support it. Decoders
    /// refuse this and the other flushing actions.
    SyncFlush,
    /// End the current block of an `XZ` encoder. The next input starts a new block.
    ///
    /// Call it like [`Self::SyncFlush`]. Only [`Encoder`](crate::Encoder) and
    /// [`ThreadedEncoder`](crate::ThreadedEncoder) support it.
    FullFlush,
    /// End the current block like [`Self::FullFlush`], but do not wait for its output.
    ///
    /// With [`ThreadedEncoder`](crate::ThreadedEncoder) this is complete when the threads have all
    /// input, and the output follows in later calls. [`Encoder`](crate::Encoder) has no threads, so
    /// there it is the same as [`Self::FullFlush`].
    FullBarrier,
}

impl Action {
    pub(crate) fn is_finish(self) -> bool {
        matches!(self, Self::Finish)
    }

    pub(crate) fn is_flush(self) -> bool {
        matches!(self, Self::SyncFlush | Self::FullFlush | Self::FullBarrier)
    }
}
