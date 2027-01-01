//! Parts of the streaming encoders and decoders that do not depend on a format.

mod action_rules;
mod chunk;
mod field;
mod filter_chain;
mod lzma_enc;
mod memory;
mod progress;

use std::fmt;

use crate::error::{Error, Result};

pub(crate) use action_rules::{Call, CallState};
pub(crate) use chunk::{Chunk, ChunkCoder, ChunkEncoder, Taken};
pub(crate) use field::{take_byte, FieldBuffer};
pub(crate) use filter_chain::{check_count, FilterCoder, FilterDecoder};
pub(crate) use lzma_enc::{encoder_memory, max_queued_input, LzmaEnc, LOOKAHEAD};
pub(crate) use memory::{check_memory_limit, BASE_MEMORY};
pub(crate) use progress::{Progress, Step, StepState};

/// Makes room in `buffer` for exactly `additional` more items, or returns [`Error::Mem`].
pub(crate) fn reserve_exact<T>(buffer: &mut Vec<T>, additional: usize) -> Result<()> {
    let is_reserved = buffer.try_reserve_exact(additional).is_ok();
    #[cfg(test)]
    let is_reserved = is_reserved && crate::testing::alloc::take_allocation();
    if !is_reserved {
        return Err(Error::Mem);
    }
    Ok(())
}

/// Writes the state of an encoder or a decoder for `Debug`, without its buffers.
pub(crate) fn fmt_coder(
    formatter: &mut fmt::Formatter<'_>,
    name: &str,
    (total_in, total_out): (u64, u64),
    is_finished: bool,
) -> fmt::Result {
    formatter
        .debug_struct(name)
        .field("total_in", &total_in)
        .field("total_out", &total_out)
        .field("is_finished", &is_finished)
        .finish_non_exhaustive()
}

#[cfg(test)]
mod tests {
    use super::{reserve_exact, Error};
    use crate::testing::alloc::with_allocations;

    #[test]
    fn reserve_exact_makes_room_or_returns_an_error() {
        let mut buffer = vec![1_u16; 100];
        with_allocations(1, || {
            assert_eq!(reserve_exact(&mut buffer, 1), Ok(()));
            // Amortized growth would double the capacity.
            assert!((101..200).contains(&buffer.capacity()));
            assert_eq!(reserve_exact(&mut buffer, 2000), Err(Error::Mem));
        });
        assert_eq!(reserve_exact(&mut buffer, usize::MAX), Err(Error::Mem));
        assert_eq!(buffer, [1; 100]);
    }
}
