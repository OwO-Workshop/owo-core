//! Pure-Rust standard BLAKE3, FIPS 180-4 SHA-256, IEEE 802.3 CRC-32, and RGB565 helpers.
//!
//! Zero external dependencies — keeps Zone B1 crates minimal and eliminates copy-pasted
//! cryptographic/checksum/pixel implementations across workspace daemons.

// ---------------------------------------------------------------------------
// Standard BLAKE3 (official specification, 32-byte digest)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// FIPS 180-4 SHA-256 (streaming + one-shot)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
    0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
    0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
    0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
    0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
    0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
    0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
    0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher.
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bits: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Creates a new SHA-256 hasher initialized to the standard IV.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bits: 0,
        }
    }

    /// Feeds `data` into the hasher.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self
            .total_bits
            .wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.block_len > 0 {
            let need = 64 - self.block_len;
            let take = need.min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let blk = self.block;
                sha256_compress(&mut self.state, &blk);
                self.block_len = 0;
            }
        }
        let (full_blocks, rem) = data.as_chunks::<64>();
        for blk in full_blocks {
            sha256_compress(&mut self.state, blk);
        }
        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    /// Finalizes and returns the 32-byte SHA-256 digest.
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let mut tail = [0u8; 128];
        tail[..self.block_len].copy_from_slice(&self.block[..self.block_len]);
        tail[self.block_len] = 0x80;
        let total_tail_len = if self.block_len < 56 { 64 } else { 128 };
        tail[total_tail_len - 8..total_tail_len].copy_from_slice(&self.total_bits.to_be_bytes());

        let (tail_blocks, _) = tail[..total_tail_len].as_chunks::<64>();
        for blk in tail_blocks {
            sha256_compress(&mut self.state, blk);
        }

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    /// Finalizes and returns the 64-character lowercase hex SHA-256 digest.
    #[must_use]
    pub fn finalize_hex(self) -> String {
        bytes_to_lower_hex(&self.finalize())
    }
}

/// Computes the FIPS 180-4 32-byte SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Computes the 64-character lowercase hexadecimal SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    bytes_to_lower_hex(&sha256_hash(data))
}

// ---------------------------------------------------------------------------
// IEEE 802.3 CRC-32 & RGB565 & Hex
// ---------------------------------------------------------------------------

/// Computes the standard IEEE 802.3 CRC-32 checksum of `bytes`.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Converts 8-bit RGB to little-endian RGB565 (`RRRRRGGG_GGGBBBBB`) for hardware OLED assets.
#[must_use]
pub const fn rgb8_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    let r5 = ((r as u16) >> 3) & 0x1F;
    let g6 = ((g as u16) >> 2) & 0x3F;
    let b5 = ((b as u16) >> 3) & 0x1F;
    (r5 << 11) | (g6 << 5) | b5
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
        // Official BLAKE3 test vector for input_len = 1025 (0..251 repeating), crossing chunk tree.
        let mut v1025 = Vec::with_capacity(1025);
        for i in 0..1025usize {
            v1025.push((i % 251) as u8);
        }
        assert_eq!(
            blake3_hex(&v1025),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
        assert_eq!(blake3_hash(b"").len(), 32);
    }

    #[test]
    fn sha256_matches_nist_vectors_and_streaming_equivalence() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let expected = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
        assert_eq!(sha256_hex(msg), expected);

        let mut streaming = Sha256::new();
        for chunk in msg.chunks(7) {
            streaming.update(chunk);
        }
        assert_eq!(streaming.finalize_hex(), expected);
        assert_eq!(sha256_hash(msg).len(), 32);
    }

    #[test]
    fn crc32_and_rgb8_to_rgb565_match_reference_values() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        assert_eq!(rgb8_to_rgb565(0, 0, 0), 0x0000);
        assert_eq!(rgb8_to_rgb565(255, 255, 255), 0xFFFF);
        assert_eq!(rgb8_to_rgb565(255, 0, 0), 0xF800);
        assert_eq!(rgb8_to_rgb565(0, 255, 0), 0x07E0);
        assert_eq!(rgb8_to_rgb565(0, 0, 255), 0x001F);
    }
}
