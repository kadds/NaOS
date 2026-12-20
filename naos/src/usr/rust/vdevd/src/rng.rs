//! ChaCha20 based user-space CSPRNG for `/dev/urandom`.
//!
//! The daemon seeds this generator from hardware/kernel entropy and refills
//! through it in fixed-size blocks. No deterministic fallback seed is built
//! into the type: callers must provide 32 bytes of entropy or explicitly opt
//! into an unavailable-source error path.

pub const SEED_BYTES: usize = 32;
pub const NONCE_BYTES: usize = 12;
pub const BLOCK_BYTES: usize = 64;
pub const RESEED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct ChaCha20 {
    key: [u8; SEED_BYTES],
    nonce: [u8; NONCE_BYTES],
    counter: u32,
    block: [u8; BLOCK_BYTES],
    offset: usize,
}

impl ChaCha20 {
    pub fn from_seed(seed: [u8; SEED_BYTES]) -> Self {
        let mut nonce = [0_u8; NONCE_BYTES];
        nonce.copy_from_slice(&seed[..NONCE_BYTES]);
        // Use a nonce derived from the second half so a single seed still
        // gives distinct key/nonce material while never reusing the key as
        // a nonce.
        for index in 0..NONCE_BYTES {
            nonce[index] ^= seed[SEED_BYTES - 1 - index];
        }
        Self {
            key: seed,
            nonce,
            counter: 0,
            block: [0; BLOCK_BYTES],
            offset: BLOCK_BYTES,
        }
    }

    /// Mix additional entropy into the key and change nonce material so a
    /// reseed cannot merely continue the previous stream.
    pub fn reseed(&mut self, entropy: &[u8; SEED_BYTES]) {
        for index in 0..SEED_BYTES {
            self.key[index] ^= entropy[index];
        }
        const MIX: [u8; NONCE_BYTES] = *b"naos-vdevd!!";
        for index in 0..NONCE_BYTES {
            self.nonce[index] ^= entropy[index % SEED_BYTES] ^ MIX[index];
        }
        self.counter = self.counter.wrapping_add(1);
        self.offset = BLOCK_BYTES;
    }

    pub fn fill(&mut self, destination: &mut [u8]) {
        let mut written = 0;
        while written < destination.len() {
            if self.offset == BLOCK_BYTES {
                self.block = chacha20_block(&self.key, self.counter, &self.nonce);
                self.counter = self.counter.wrapping_add(1);
                self.offset = 0;
            }
            let available = BLOCK_BYTES - self.offset;
            let take = available.min(destination.len() - written);
            destination[written..written + take]
                .copy_from_slice(&self.block[self.offset..self.offset + take]);
            self.offset += take;
            written += take;
        }
    }

    pub fn fill_vec(&mut self, length: usize) -> Vec<u8> {
        let mut output = vec![0_u8; length];
        self.fill(&mut output);
        output
    }
}

pub fn chacha20_block(
    key: &[u8; SEED_BYTES],
    counter: u32,
    nonce: &[u8; NONCE_BYTES],
) -> [u8; BLOCK_BYTES] {
    let mut state = [0_u32; 16];
    state[0] = 0x61707865;
    state[1] = 0x3320646e;
    state[2] = 0x79622d32;
    state[3] = 0x6b206574;
    for index in 0..8 {
        state[4 + index] = u32::from_le_bytes([
            key[index * 4],
            key[index * 4 + 1],
            key[index * 4 + 2],
            key[index * 4 + 3],
        ]);
    }
    state[12] = counter;
    for index in 0..3 {
        state[13 + index] = u32::from_le_bytes([
            nonce[index * 4],
            nonce[index * 4 + 1],
            nonce[index * 4 + 2],
            nonce[index * 4 + 3],
        ]);
    }

    let initial = state;
    for _ in 0..10 {
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }
    let mut output = [0_u8; BLOCK_BYTES];
    for index in 0..16 {
        let value = state[index].wrapping_add(initial[index]).to_le_bytes();
        output[index * 4..index * 4 + 4].copy_from_slice(&value);
    }
    output
}

fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(12);
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(7);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_key_nonce_counter_matches_rfc_block() {
        let key = [0_u8; 32];
        let nonce = [0_u8; 12];
        let block = chacha20_block(&key, 0, &nonce);
        let expected = [
            0x76, 0xb8, 0xe0, 0xad, 0xa0, 0xf1, 0x3d, 0x90, 0x40, 0x5d, 0x6a, 0xe5, 0x53, 0x86, 0xbd, 0x28,
            0xbd, 0xd2, 0x19, 0xb8, 0xa0, 0x8d, 0xed, 0x1a, 0xa8, 0x36, 0xef, 0xcc, 0x8b, 0x77, 0x0d, 0xc7,
            0xda, 0x41, 0x59, 0x7c, 0x51, 0x57, 0x48, 0x8d, 0x77, 0x24, 0xe0, 0x3f, 0xb8, 0xd8, 0x4a, 0x37,
            0x6a, 0x43, 0xb8, 0xf4, 0x15, 0x18, 0xa1, 0x1c, 0xc3, 0x87, 0xb6, 0x69, 0xb2, 0xee, 0x65, 0x86,
        ];
        assert_eq!(block, expected);
    }

    #[test]
    fn fill_is_deterministic_for_a_seed_and_changes_after_reseed() {
        let seed = [7_u8; 32];
        let mut first = ChaCha20::from_seed(seed);
        let mut second = ChaCha20::from_seed(seed);
        let mut a = [0_u8; 128];
        let mut b = [0_u8; 128];
        first.fill(&mut a);
        second.fill(&mut b);
        assert_eq!(a, b);
        assert_ne!(a, [0_u8; 128]);
        first.reseed(&[9_u8; 32]);
        let mut c = [0_u8; 128];
        first.fill(&mut c);
        assert_ne!(a, c);
    }

    #[test]
    fn block_boundary_does_not_repeat_bytes() {
        let mut rng = ChaCha20::from_seed([3_u8; 32]);
        let mut output = [0_u8; 130];
        rng.fill(&mut output);
        assert_ne!(output[..64], output[64..128]);
        assert_ne!(output[128..130], output[62..64]);
    }
}
