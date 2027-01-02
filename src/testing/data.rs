//! Generators of test data.
//!
//! They use nothing else from the crate, so that the tests in `tests/` can include this file.

/// Returns bytes that do not compress.
pub(crate) fn noise(len: usize) -> Vec<u8> {
    noise_from(0x2545_f491, len)
}

fn noise_from(mut state: u32, len: usize) -> Vec<u8> {
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[1]
        })
        .collect()
}

/// Returns lines that compress well, but are not all the same.
pub(crate) fn text(len: usize) -> Vec<u8> {
    (0_u32..)
        .flat_map(|line| {
            let value = line.wrapping_mul(2_654_435_761) >> 12;
            format!("line {line} has the value {value}\n").into_bytes()
        })
        .take(len)
        .collect()
}

/// Returns `len` bytes of text, zeros and noise in turn.
pub(crate) fn mixed(len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(len + 170_000);
    while data.len() < len {
        data.extend(text(90_000));
        data.resize(data.len() + 50_000, 0);
        data.extend(noise(30_000));
    }
    data.truncate(len);
    data
}

/// Returns bytes in which every filter finds instructions to convert.
pub(crate) fn branch_heavy_data(len: usize) -> Vec<u8> {
    const INSTRUCTIONS: [[u8; 4]; 6] = [
        [0x10, 0x20, 0x00, 0xEB], // ARM BL
        [0x01, 0xF0, 0x02, 0xF8], // ARM Thumb BL
        [0x10, 0x20, 0x00, 0x94], // ARM64 BL
        [0x48, 0x00, 0x20, 0x01], // PowerPC BL
        [0x40, 0x00, 0x10, 0x20], // SPARC CALL
        [0xEF, 0x00, 0x20, 0x01], // RISC-V JAL
    ];
    let mut state = 1_u32;
    let mut data = Vec::new();
    while data.len() < len {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        data.extend_from_slice(&INSTRUCTIONS[(state >> 16) as usize % INSTRUCTIONS.len()]);
        // Bundles with template 0x10 have a branch in the last slot.
        data.extend_from_slice(&[0x10, (state >> 24) as u8, 0, (state >> 8) as u8]);
    }
    data.truncate(len);
    data
}

/// Returns data that keeps the match finder of the fast mode one byte ahead of the encoder for
/// `len` bytes from about `start`.
///
/// Every position there has a match of the same length that is nearer than the one before, so the
/// encoder always writes a literal and tries the next position.
pub(crate) fn better_matches(start: usize, len: usize) -> Vec<u8> {
    // A repeated match that is up to 3 bytes shorter also ends the run. With this length it needs 3
    // bytes, which random data hardly ever has at the few distances that count.
    const MATCH_LEN: usize = 6;

    let run = noise_from(1, len + MATCH_LEN + 1);
    let mut data = Vec::new();
    for position in 0..len {
        data.extend_from_slice(&run[position..position + MATCH_LEN]);
        // A longer match here would end the run.
        let separator =
            (0..=u8::MAX).find(|byte| *byte != run[position] && *byte != run[position + MATCH_LEN]);
        data.extend(separator);
    }
    assert!(data.len() < start);
    data.resize(start, 0);
    data.extend_from_slice(&run);
    data.resize(data.len() + 300_000, 0);
    data
}

/// Returns bytes with instructions of every filter, also of x86, which needs unaligned ones.
pub(crate) fn code(len: usize) -> Vec<u8> {
    let mut data = branch_heavy_data(len);
    for (index, part) in data.chunks_exact_mut(11).enumerate() {
        part[..5].copy_from_slice(&[0xe8, index as u8, 0x20, 0, 0]);
    }
    data
}
