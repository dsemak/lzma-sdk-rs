//! Readers of header fields that may arrive in pieces.

/// Moves one byte from `input`, or returns `None` if it is empty.
pub(crate) fn take_byte(input: &mut &[u8]) -> Option<u8> {
    let (byte, rest) = input.split_first()?;
    *input = rest;
    Some(*byte)
}

/// Collects a field that may arrive in pieces.
pub(crate) struct FieldBuffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FieldBuffer<N> {
    pub(crate) fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Moves bytes from `input` until there are `size` of them, which must be at most `N`. Returns them
    /// if they are complete, and starts a new field with the next call.
    pub(crate) fn fill(&mut self, input: &mut &[u8], size: usize) -> Option<&[u8]> {
        let count = size.saturating_sub(self.len).min(input.len());
        let (taken, rest) = input.split_at(count);
        for (slot, byte) in self.bytes.iter_mut().skip(self.len).zip(taken) {
            *slot = *byte;
        }
        *input = rest;
        self.len += count;
        if self.len < size {
            return None;
        }
        self.len = 0;
        self.bytes.get(..size)
    }
}

#[cfg(test)]
mod tests {
    use super::{take_byte, FieldBuffer};

    #[test]
    fn take_byte_moves_the_input_by_one_byte() {
        let mut input = &b"ab"[..];
        assert_eq!(take_byte(&mut input), Some(b'a'));
        assert_eq!(input, b"b");
        assert_eq!(take_byte(&mut input), Some(b'b'));
        assert_eq!(take_byte(&mut input), None);
        assert_eq!(input, b"");
    }

    #[test]
    fn fields_are_collected_from_pieces() {
        let bytes: Vec<u8> = (0..12).collect();
        for piece_len in 1..=12 {
            let mut buffer = FieldBuffer::<12>::new();
            for _ in 0..2 {
                let mut taken = 0;
                loop {
                    let mut input = &bytes[taken..bytes.len().min(taken + piece_len)];
                    let len = input.len();
                    let field = buffer.fill(&mut input, 10).map(<[u8]>::to_vec);
                    taken += len - input.len();
                    if let Some(field) = field {
                        assert_eq!(field, bytes[..10]);
                        break;
                    }
                }
                assert_eq!(taken, 10);
            }
        }
    }
}
