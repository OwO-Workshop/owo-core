//! Pure-Rust standard BLAKE3 (32-byte digest / 64-char lowercase hex).
//!
//! Zero external crate dependencies — keeps `owo-buddyd` Zone B1 minimal and self-contained.

const BLAKE3_BLOCK_LEN: usize = 64;
const BLAKE3_CHUNK_LEN: usize = 1024;
const BLAKE3_FLAG_CHUNK_START: u32 = 1 << 0;
const BLAKE3_FLAG_CHUNK_END: u32 = 1 << 1;
const BLAKE3_FLAG_PARENT: u32 = 1 << 2;
const BLAKE3_FLAG_ROOT: u32 = 1 << 3;

const BLAKE3_IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const BLAKE3_MSG_PERMUTATION: [usize; 16] = [
    2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8,
];

#[inline]
fn blake3_g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

#[inline]
fn blake3_round(state: &mut [u32; 16], m: &[u32; 16]) {
    blake3_g(state, 0, 4, 8, 12, m[0], m[1]);
    blake3_g(state, 1, 5, 9, 13, m[2], m[3]);
    blake3_g(state, 2, 6, 10, 14, m[4], m[5]);
    blake3_g(state, 3, 7, 11, 15, m[6], m[7]);
    blake3_g(state, 0, 5, 10, 15, m[8], m[9]);
    blake3_g(state, 1, 6, 11, 12, m[10], m[11]);
    blake3_g(state, 2, 7, 8, 13, m[12], m[13]);
    blake3_g(state, 3, 4, 9, 14, m[14], m[15]);
}

#[inline]
fn blake3_permute(m: &mut [u32; 16]) {
    let mut permuted = [0u32; 16];
    for i in 0..16 {
        permuted[i] = m[BLAKE3_MSG_PERMUTATION[i]];
    }
    *m = permuted;
}

fn blake3_compress(
    chaining_value: &[u32; 8],
    block_words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut state = [
        chaining_value[0],
        chaining_value[1],
        chaining_value[2],
        chaining_value[3],
        chaining_value[4],
        chaining_value[5],
        chaining_value[6],
        chaining_value[7],
        BLAKE3_IV[0],
        BLAKE3_IV[1],
        BLAKE3_IV[2],
        BLAKE3_IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut block = *block_words;
    for round_idx in 0..7 {
        blake3_round(&mut state, &block);
        if round_idx < 6 {
            blake3_permute(&mut block);
        }
    }
    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= chaining_value[i];
    }
    state
}

#[inline]
fn first_8_words(state: [u32; 16]) -> [u32; 8] {
    [
        state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
    ]
}

fn words_from_le_bytes(block: &[u8; 64]) -> [u32; 16] {
    let mut out = [0u32; 16];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        out[i] = u32::from_le_bytes(*chunk);
    }
    out
}

#[derive(Clone, Copy)]
struct Blake3Output {
    input_cv: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Blake3Output {
    fn chaining_value(self) -> [u32; 8] {
        first_8_words(blake3_compress(
            &self.input_cv,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags,
        ))
    }

    fn root_hash_bytes(self) -> [u8; 32] {
        let words = first_8_words(blake3_compress(
            &self.input_cv,
            &self.block_words,
            0,
            self.block_len,
            self.flags | BLAKE3_FLAG_ROOT,
        ));
        let mut out = [0u8; 32];
        for (i, word) in words.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

fn parent_output(left_cv: [u32; 8], right_cv: [u32; 8]) -> Blake3Output {
    let mut block_words = [0u32; 16];
    block_words[..8].copy_from_slice(&left_cv);
    block_words[8..].copy_from_slice(&right_cv);
    Blake3Output {
        input_cv: BLAKE3_IV,
        block_words,
        counter: 0,
        block_len: BLAKE3_BLOCK_LEN as u32,
        flags: BLAKE3_FLAG_PARENT,
    }
}

fn chunk_output(chunk_bytes: &[u8], chunk_counter: u64) -> Blake3Output {
    let mut cv = BLAKE3_IV;
    if chunk_bytes.is_empty() {
        return Blake3Output {
            input_cv: cv,
            block_words: [0u32; 16],
            counter: chunk_counter,
            block_len: 0,
            flags: BLAKE3_FLAG_CHUNK_START | BLAKE3_FLAG_CHUNK_END,
        };
    }

    let mut offset = 0usize;
    let mut blocks_compressed = 0u8;
    while chunk_bytes.len().saturating_sub(offset) > BLAKE3_BLOCK_LEN {
        let mut block = [0u8; BLAKE3_BLOCK_LEN];
        block.copy_from_slice(&chunk_bytes[offset..offset + BLAKE3_BLOCK_LEN]);
        let start_flag = if blocks_compressed == 0 {
            BLAKE3_FLAG_CHUNK_START
        } else {
            0
        };
        let words = words_from_le_bytes(&block);
        cv = first_8_words(blake3_compress(
            &cv,
            &words,
            chunk_counter,
            BLAKE3_BLOCK_LEN as u32,
            start_flag,
        ));
        blocks_compressed = blocks_compressed.saturating_add(1);
        offset += BLAKE3_BLOCK_LEN;
    }

    let rem = &chunk_bytes[offset..];
    let mut last_block = [0u8; BLAKE3_BLOCK_LEN];
    last_block[..rem.len()].copy_from_slice(rem);
    let start_flag = if blocks_compressed == 0 {
        BLAKE3_FLAG_CHUNK_START
    } else {
        0
    };
    Blake3Output {
        input_cv: cv,
        block_words: words_from_le_bytes(&last_block),
        counter: chunk_counter,
        block_len: rem.len() as u32,
        flags: start_flag | BLAKE3_FLAG_CHUNK_END,
    }
}

/// Computes the standard 32-byte BLAKE3 digest of `data`.
#[must_use]
pub fn blake3_hash(data: &[u8]) -> [u8; 32] {
    if data.len() <= BLAKE3_CHUNK_LEN {
        return chunk_output(data, 0).root_hash_bytes();
    }

    let mut cv_stack: [[u32; 8]; 54] = [[0u32; 8]; 54];
    let mut stack_len = 0usize;
    let mut chunk_counter = 0u64;
    let mut offset = 0usize;

    while data.len().saturating_sub(offset) > BLAKE3_CHUNK_LEN {
        let chunk = &data[offset..offset + BLAKE3_CHUNK_LEN];
        let mut new_cv = chunk_output(chunk, chunk_counter).chaining_value();
        chunk_counter = chunk_counter.saturating_add(1);

        let mut total_chunks = chunk_counter;
        while (total_chunks & 1) == 0 && stack_len > 0 {
            stack_len -= 1;
            new_cv = parent_output(cv_stack[stack_len], new_cv).chaining_value();
            total_chunks >>= 1;
        }
        if stack_len < cv_stack.len() {
            cv_stack[stack_len] = new_cv;
            stack_len += 1;
        }
        offset += BLAKE3_CHUNK_LEN;
    }

    let mut output = chunk_output(&data[offset..], chunk_counter);
    while stack_len > 0 {
        stack_len -= 1;
        output = parent_output(cv_stack[stack_len], output.chaining_value());
    }
    output.root_hash_bytes()
}

/// Computes the standard 64-character lowercase hexadecimal BLAKE3 digest of `data`.
#[must_use]
pub fn blake3_hex(data: &[u8]) -> String {
    bytes_to_lower_hex(&blake3_hash(data))
}

/// Formats bytes as lowercase hexadecimal.
#[must_use]
pub fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0F)]));
    }
    out
}

/// Converts 8-bit RGB to little-endian RGB565 (`RRRRRGGG_GGGBBBBB`) for hardware OLED assets.
#[must_use]
pub const fn rgb8_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    let r5 = ((r as u16) >> 3) & 0x1F;
    let g6 = ((g as u16) >> 2) & 0x3F;
    let b5 = ((b as u16) >> 3) & 0x1F;
    (r5 << 11) | (g6 << 5) | b5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_matches_official_vectors() {
        assert_eq!(
            blake3_hex(b""),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            blake3_hex(b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        let input: Vec<u8> = (0..1025usize).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            blake3_hex(&input),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
    }
}
