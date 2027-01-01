//! Memory limit of the decoders.

use crate::error::{Error, Result};

/// Memory that a decoder uses without the memory for the data. It is enough for the decoder itself, if it
/// is on the heap, and for the list of filters in a block header of an `.xz` file.
pub(crate) const BASE_MEMORY: u64 = 1 << 12;

/// Returns an error if `required` is over the limit. `u64::MAX` means no limit.
pub(crate) fn check_memory_limit(required: u64, limit: u64) -> Result<()> {
    if required > limit {
        return Err(Error::MemoryLimit { required, limit });
    }
    Ok(())
}
