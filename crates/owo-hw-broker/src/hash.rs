//! Pure-Rust BLAKE3, SHA-256, IEEE CRC-32, `libz` PNG encoder, and RGB565 conversion.
//!
//! Zero external crate dependencies — keeps `owo-hw-broker` Zone B1 minimal and self-contained.

use std::ffi::{c_int, c_ulong};

use crate::error::HwError;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[link(name = "z")]
unsafe extern "C" {
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
}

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

/// Decodes a 64-character hexadecimal BLAKE3 digest into 32 raw bytes.
pub fn parse_blake3_hex(hex: &str) -> Result<[u8; 32], HwError> {
    if hex.len() != 64 {
        return Err(HwError::InvalidParams(format!(
            "BLAKE3 hex length must be 64, got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, HwError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(HwError::InvalidParams(
            "BLAKE3 digest contains non-hexadecimal byte".into(),
        )),
    }
}

/// Formats a byte slice as lowercase hexadecimal.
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

// ---------------------------------------------------------------------------
// FIPS 180-4 SHA-256 (for `CaptureResult.sha256`)
// ---------------------------------------------------------------------------

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut w = [0u32; 64];
    for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// Computes the FIPS 180-4 SHA-256 digest returned as lowercase 64-character hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let (full_blocks, rem) = data.as_chunks::<64>();
    for block in full_blocks {
        sha256_compress(&mut h, block);
    }

    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail_len = if rem.len() < 56 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[total_tail_len - 8..total_tail_len].copy_from_slice(&bit_len.to_be_bytes());

    let (tail_blocks, _) = tail[..total_tail_len].as_chunks::<64>();
    for block in tail_blocks {
        sha256_compress(&mut h, block);
    }

    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    bytes_to_lower_hex(&digest)
}

// ---------------------------------------------------------------------------
// RGB565 <-> RGBA8 & PNG encoding via system `libz`
// ---------------------------------------------------------------------------

/// Converts an 8-bit RGB triple into little-endian RGB565 (`RRRRRGGG_GGGBBBBB`).
#[must_use]
pub const fn rgb8_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    let r5 = ((r as u16) >> 3) & 0x1F;
    let g6 = ((g as u16) >> 2) & 0x3F;
    let b5 = ((b as u16) >> 3) & 0x1F;
    (r5 << 11) | (g6 << 5) | b5
}

/// Converts an RGB565 pixel into full-range opaque RGBA8 (`[r, g, b, 255]`).
#[must_use]
pub const fn rgb565_to_rgba8(px: u16) -> [u8; 4] {
    let r5 = ((px >> 11) & 0x1F) as u8;
    let g6 = ((px >> 5) & 0x3F) as u8;
    let b5 = (px & 0x1F) as u8;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    [r, g, b, 255]
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), HwError> {
    let len_i32 = i32::try_from(data.len())
        .map_err(|_| HwError::PngEncoding("PNG chunk exceeds ISO 2^31-1 length limit".into()))?;
    let len = len_i32 as u32;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[crc_start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Encodes an RGBA8 buffer (`width * height * 4` bytes) into a compressed PNG.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, HwError> {
    if width == 0
        || height == 0
        || i32::try_from(width).is_err()
        || i32::try_from(height).is_err()
    {
        return Err(HwError::PngEncoding(
            "PNG dimensions must be in 1..=2147483647".into(),
        ));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| HwError::PngEncoding("row size overflow".into()))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| HwError::PngEncoding("framebuffer size overflow".into()))?;
    if rgba.len() != expected {
        return Err(HwError::PngEncoding(format!(
            "RGBA length {} does not match {}x{}x4 ({expected})",
            rgba.len(),
            width,
            height
        )));
    }

    let raw_len = row_bytes
        .checked_add(1)
        .and_then(|r| r.checked_mul(height as usize))
        .ok_or_else(|| HwError::PngEncoding("scanline size overflow".into()))?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }

    let src_len = c_ulong::try_from(raw.len())
        .map_err(|_| HwError::PngEncoding("scanline length exceeds zlib limit".into()))?;
    // SAFETY: `compressBound` is a pure calculation taking only `src_len`.
    let bound = unsafe { compressBound(src_len) };
    let bound_usize = usize::try_from(bound)
        .map_err(|_| HwError::PngEncoding("zlib bound exceeds usize".into()))?;
    let mut compressed = vec![0u8; bound_usize];
    let mut dest_len = bound;

    // SAFETY: `compressed` is writable for `dest_len` bytes; `raw` is readable for `src_len` bytes.
    let rc = unsafe {
        compress2(
            compressed.as_mut_ptr(),
            &raw mut dest_len,
            raw.as_ptr(),
            src_len,
            1,
        )
    };
    if rc != 0 {
        return Err(HwError::PngEncoding(format!(
            "zlib compress2 failed with code {rc}"
        )));
    }
    let final_len = usize::try_from(dest_len)
        .map_err(|_| HwError::PngEncoding("zlib output length exceeds usize".into()))?;
    if final_len > compressed.len() {
        return Err(HwError::PngEncoding(
            "zlib output exceeded destination buffer".into(),
        ));
    }
    compressed.truncate(final_len);

    let mut png = Vec::with_capacity(PNG_SIGNATURE.len() + 64 + compressed.len());
    png.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit channels
    ihdr[9] = 6; // RGBA
    ihdr[10] = 0; // deflate
    ihdr[11] = 0; // filter method 0
    ihdr[12] = 0; // non-interlaced
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &compressed)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    Ok(png)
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
        // Official BLAKE3 test vector for 1025 sequential bytes (i % 251):
        let input: Vec<u8> = (0..1025usize).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            blake3_hex(&input),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn rgb565_round_trip_extremes() {
        assert_eq!(rgb565_to_rgba8(rgb8_to_rgb565(0, 0, 0)), [0, 0, 0, 255]);
        assert_eq!(
            rgb565_to_rgba8(rgb8_to_rgb565(255, 255, 255)),
            [255, 255, 255, 255]
        );
        assert_eq!(
            rgb565_to_rgba8(rgb8_to_rgb565(255, 0, 0)),
            [255, 0, 0, 255]
        );
        assert_eq!(
            rgb565_to_rgba8(rgb8_to_rgb565(0, 255, 0)),
            [0, 255, 0, 255]
        );
        assert_eq!(
            rgb565_to_rgba8(rgb8_to_rgb565(0, 0, 255)),
            [0, 0, 255, 255]
        );
    }
}
