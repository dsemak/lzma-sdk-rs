//! Sizes, variable-length integers and padding of the `.xz` format.

use std::mem;

use crate::error::{Error, Result};

/// Size of a stream header, and also of a stream footer.
pub const STREAM_HEADER_SIZE: usize = 12;

/// Largest size of a block header.
pub const MAX_BLOCK_HEADER_SIZE: usize = 1024;

/// Largest value of a variable-length integer. The format has the same limit for the size of a stream
/// and for the uncompressed size of its data.
pub(super) const MAX_SIZE: u64 = (1 << 63) - 1;

/// Largest size of a block without its padding, so that the padded size is still a valid integer.
pub(super) const MAX_UNPADDED_SIZE: u64 = MAX_SIZE & !3;

/// Returns the size of a variable-length integer.
pub(super) fn integer_len(value: u64) -> u64 {
    u64::from((value | 1).ilog2() / 7 + 1)
}

/// Appends a variable-length integer.
pub(super) fn push_integer(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

/// A variable-length integer that is read byte by byte.
#[derive(Default)]
pub(super) struct IntegerReader {
    value: u64,
    /// Number of bits in `value`.
    len: u32,
}

impl IntegerReader {
    /// Adds a byte and returns the integer if this was the last one. The reader is empty again then.
    pub(super) fn push(&mut self, byte: u8) -> Result<Option<u64>> {
        self.value |= u64::from(byte & 0x7f) << self.len;
        self.len += 7;
        if byte & 0x80 != 0 {
            // A tenth byte would not fit in 63 bits.
            return if self.len < 63 {
                Ok(None)
            } else {
                Err(Error::Data)
            };
        }
        if byte == 0 && self.len > 7 {
            // The integer would be shorter without this byte.
            return Err(Error::Data);
        }
        Ok(Some(mem::take(self).value))
    }
}

/// Returns the number of zero bytes after `size` bytes of data.
pub(super) fn padding_size(size: u64) -> usize {
    (size.wrapping_neg() % 4) as usize
}

/// Takes up to `left` bytes of padding from `input` and returns their number. A wrong byte is taken
/// too, so that the position of the error does not depend on the size of the input.
pub(super) fn take_padding(input: &mut &[u8], left: usize) -> Result<usize> {
    let (padding, rest) = input.split_at(input.len().min(left));
    if let Some(wrong) = padding.iter().position(|byte| *byte != 0) {
        *input = &input[wrong + 1..];
        return Err(Error::Data);
    }
    *input = rest;
    Ok(padding.len())
}

#[cfg(test)]
mod tests {
    use super::{integer_len, push_integer, MAX_SIZE};

    #[test]
    fn integers_are_encoded_as_in_the_specification() {
        for (value, expected) in [
            (0, &[0][..]),
            (0x7f, &[0x7f]),
            (0x80, &[0x80, 1]),
            (0x1234, &[0xb4, 0x24]),
            (
                MAX_SIZE,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            ),
        ] {
            let mut bytes = Vec::new();
            push_integer(&mut bytes, value);
            assert_eq!(bytes, expected);
            assert_eq!(integer_len(value), expected.len() as u64);
        }
    }
}
