//! Canonical 28-byte little-endian `OWOR` RGBA8 shared-memory frame codec (`owo-printd` ->
//! `owo-mux` and other RGBA8 SHM video/camera streams).
//!
//! **Distinct from PTY replay framing:** `owo-ptyd`'s `pty-framed.<session_id>` stream uses a
//! separate **16-byte big-endian** `OWOR` replay-boundary header (`magic` + `version: u32 BE` +
//! `replay_bytes: u64 BE`). This module implements ONLY the **28-byte little-endian** RGBA8 SHM
//! frame format.

use crate::error::CtlError;
use crate::stream::{MAX_SHM_BYTES, SHM_HEADER_BYTES};

/// Canonical `OWOR` raw RGBA8 SHM frame magic header (`4` bytes).
pub const OWOR_MAGIC: &[u8; 4] = b"OWOR";

/// `OWOR` RGBA8 SHM format version (`1`).
pub const OWOR_VERSION: u32 = 1;

/// `OWOR` pixel format code for RGBA8 (`1`; `0` is also accepted on decode for legacy parity).
pub const OWOR_FORMAT_RGBA8: u32 = 1;

/// Fixed 28-byte little-endian `OWOR` RGBA8 SHM frame header size in bytes.
///
/// Layout (little-endian):
/// - `0..4`:   magic (`b"OWOR"`)
/// - `4..8`:   version (`u32`, must be `1`)
/// - `8..12`:  width (`u32`, `1..=MAX_OWOR_DIM`)
/// - `12..16`: height (`u32`, `1..=MAX_OWOR_DIM`)
/// - `16..20`: format (`u32`, `1` = RGBA8; `0` also accepted on decode)
/// - `20..28`: timestamp_ms / seq (`u64`)
pub const OWOR_HEADER_BYTES: usize = 28;

/// Maximum supported RGBA8 frame dimension (`8192` px).
pub const MAX_OWOR_DIM: u32 = 8_192;

/// Maximum RGBA8 pixel payload size (`32 MiB`), guaranteed to fit inside [`MAX_SHM_BYTES`].
pub const MAX_OWOR_FRAMEBUFFER_BYTES: usize = 32 * 1024 * 1024;

const _: () = assert!(
    SHM_HEADER_BYTES + OWOR_HEADER_BYTES + MAX_OWOR_FRAMEBUFFER_BYTES <= MAX_SHM_BYTES
);

/// Zero-copy view of a validated 28-byte little-endian `OWOR` RGBA8 frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OworRgba8Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
    pub rgba: &'a [u8],
}

fn validated_pixel_bytes(width: u32, height: u32) -> Result<usize, CtlError> {
    if width == 0 || height == 0 || width > MAX_OWOR_DIM || height > MAX_OWOR_DIM {
        return Err(CtlError::InvalidFrame(format!(
            "invalid OWOR RGBA8 dimensions {width}x{height} (allowed: 1..={MAX_OWOR_DIM})"
        )));
    }
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| CtlError::InvalidFrame("OWOR RGBA8 byte length overflow".into()))?;
    if pixel_bytes > MAX_OWOR_FRAMEBUFFER_BYTES {
        return Err(CtlError::FrameTooLarge {
            len: pixel_bytes,
            max: MAX_OWOR_FRAMEBUFFER_BYTES,
        });
    }
    Ok(pixel_bytes)
}

/// Validates RGBA8 frame metadata and encodes the canonical 28-byte little-endian `OWOR` header.
///
/// Designed to pair directly with [`crate::ShmRegion::write_slot_vectored`] (`&[&header, rgba]`)
/// for zero-copy shared-memory publication.
pub fn encode_owor_header(
    width: u32,
    height: u32,
    timestamp_ms: u64,
    rgba_len: usize,
) -> Result<[u8; OWOR_HEADER_BYTES], CtlError> {
    let expected_bytes = validated_pixel_bytes(width, height)?;
    if rgba_len != expected_bytes {
        return Err(CtlError::InvalidFrame(format!(
            "OWOR RGBA8 payload length {rgba_len} does not match {width}x{height}x4 ({expected_bytes})"
        )));
    }

    let mut header = [0u8; OWOR_HEADER_BYTES];
    header[0..4].copy_from_slice(OWOR_MAGIC);
    header[4..8].copy_from_slice(&OWOR_VERSION.to_le_bytes());
    header[8..12].copy_from_slice(&width.to_le_bytes());
    header[12..16].copy_from_slice(&height.to_le_bytes());
    header[16..20].copy_from_slice(&OWOR_FORMAT_RGBA8.to_le_bytes());
    header[20..28].copy_from_slice(&timestamp_ms.to_le_bytes());
    Ok(header)
}

/// Encodes a complete 28-byte little-endian `OWOR` RGBA8 frame (`header || rgba`).
pub fn encode_owor_rgba8_frame(
    width: u32,
    height: u32,
    timestamp_ms: u64,
    rgba: &[u8],
) -> Result<Vec<u8>, CtlError> {
    let header = encode_owor_header(width, height, timestamp_ms, rgba.len())?;
    let mut out = Vec::with_capacity(OWOR_HEADER_BYTES + rgba.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(rgba);
    Ok(out)
}

/// Validates and decodes a 28-byte little-endian `OWOR` RGBA8 frame without copying pixel bytes.
///
/// Accepts pixel format `1` (`OWOR_FORMAT_RGBA8`) and legacy `0`; fails closed on bad magic,
/// unsupported version, invalid format, zero/oversized dimensions, integer overflow, or payload
/// length mismatch (including 16-byte big-endian PTY replay `OWOR` headers).
pub fn decode_owor_rgba8_frame(bytes: &[u8]) -> Result<OworRgba8Frame<'_>, CtlError> {
    let Some((hdr, payload)) = bytes.split_at_checked(OWOR_HEADER_BYTES) else {
        return Err(CtlError::InvalidFrame(format!(
            "OWOR RGBA8 frame shorter than {OWOR_HEADER_BYTES}-byte header ({} B)",
            bytes.len()
        )));
    };
    if &hdr[0..4] != OWOR_MAGIC {
        return Err(CtlError::InvalidFrame("invalid OWOR RGBA8 magic".into()));
    }
    let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if version != OWOR_VERSION {
        return Err(CtlError::InvalidFrame(format!(
            "unsupported OWOR RGBA8 version {version} (expected {OWOR_VERSION})"
        )));
    }
    let width = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let height = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let format = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    if format > OWOR_FORMAT_RGBA8 {
        return Err(CtlError::InvalidFrame(format!(
            "unsupported OWOR pixel format {format} (expected 0 or {OWOR_FORMAT_RGBA8})"
        )));
    }
    let expected_bytes = validated_pixel_bytes(width, height)?;
    if payload.len() != expected_bytes {
        return Err(CtlError::InvalidFrame(format!(
            "OWOR RGBA8 payload length {} does not match {width}x{height}x4 ({expected_bytes})",
            payload.len()
        )));
    }
    let timestamp_ms = u64::from_le_bytes([
        hdr[20], hdr[21], hdr[22], hdr[23], hdr[24], hdr[25], hdr[26], hdr[27],
    ]);
    Ok(OworRgba8Frame {
        width,
        height,
        timestamp_ms,
        rgba: payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owor_encode_decode_round_trip_and_legacy_format_zero() -> Result<(), CtlError> {
        let pixels = vec![0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0x80];
        let encoded = encode_owor_rgba8_frame(2, 1, 1_700_000_042, &pixels)?;
        assert_eq!(encoded.len(), OWOR_HEADER_BYTES + pixels.len());
        assert_eq!(&encoded[0..4], OWOR_MAGIC);
        assert_eq!(&encoded[4..8], &1u32.to_le_bytes());
        assert_eq!(&encoded[8..12], &2u32.to_le_bytes());
        assert_eq!(&encoded[12..16], &1u32.to_le_bytes());
        assert_eq!(&encoded[16..20], &OWOR_FORMAT_RGBA8.to_le_bytes());
        assert_eq!(&encoded[20..28], &1_700_000_042u64.to_le_bytes());

        let decoded = decode_owor_rgba8_frame(&encoded)?;
        assert_eq!(decoded.width, 2);
        assert_eq!(decoded.height, 1);
        assert_eq!(decoded.timestamp_ms, 1_700_000_042);
        assert_eq!(decoded.rgba, pixels.as_slice());

        // Legacy format == 0 is accepted on decode for wire parity.
        let mut legacy = encoded.clone();
        legacy[16..20].copy_from_slice(&0u32.to_le_bytes());
        let decoded_legacy = decode_owor_rgba8_frame(&legacy)?;
        assert_eq!(decoded_legacy, decoded);
        Ok(())
    }

    #[test]
    fn owor_encode_rejects_invalid_dims_overflow_and_length_mismatch() {
        assert!(encode_owor_header(0, 1, 0, 0).is_err());
        assert!(encode_owor_header(1, 0, 0, 0).is_err());
        assert!(encode_owor_header(MAX_OWOR_DIM + 1, 1, 0, (MAX_OWOR_DIM as usize + 1) * 4).is_err());
        assert!(encode_owor_header(1, MAX_OWOR_DIM + 1, 0, (MAX_OWOR_DIM as usize + 1) * 4).is_err());
        // 8192 x 8192 x 4 = 256 MiB > 32 MiB cap
        assert!(matches!(
            encode_owor_header(MAX_OWOR_DIM, MAX_OWOR_DIM, 0, 256 * 1024 * 1024),
            Err(CtlError::FrameTooLarge { .. })
        ));
        // Length mismatch
        assert!(encode_owor_header(2, 2, 0, 12).is_err());
        assert!(encode_owor_rgba8_frame(2, 2, 0, &[0u8; 20]).is_err());
        // Exact 32 MiB boundary succeeds; 1 extra row exceeds MAX_OWOR_FRAMEBUFFER_BYTES
        assert!(encode_owor_header(4096, 2048, 0, MAX_OWOR_FRAMEBUFFER_BYTES).is_ok());
        assert!(matches!(
            encode_owor_header(4096, 2049, 0, 4096 * 2049 * 4),
            Err(CtlError::FrameTooLarge { .. })
        ));
        // u32::MAX overflow
        assert!(encode_owor_header(u32::MAX, u32::MAX, 0, 0).is_err());
    }

    #[test]
    fn owor_decode_fuzz_mutations_never_panic_and_satisfy_invariants() -> Result<(), CtlError> {
        // Deterministic xorshift64 fuzzing over truncated, random, and header-mutated inputs.
        let mut state: u64 = 0x5EED_0052_0000_0001;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let base_pixels = vec![0x3Cu8; 3 * 2 * 4];
        let base_frame = encode_owor_rgba8_frame(3, 2, 555, &base_pixels)?;

        for iter in 0..2_000usize {
            let mut candidate = if iter % 2 == 0 {
                // Mutate 1..=3 bytes in a valid frame (heavy coverage of header fields)
                let mut mutated = base_frame.clone();
                let flips = (next_u64() as usize % 3) + 1;
                for _ in 0..flips {
                    let idx = next_u64() as usize % mutated.len();
                    mutated[idx] ^= ((next_u64() & 0xFF) as u8).max(1);
                }
                mutated
            } else {
                // Arbitrary length 0..=64 buffer (half prefixed with b"OWOR")
                let len = next_u64() as usize % 65;
                let mut buf = vec![0u8; len];
                for b in &mut buf {
                    *b = (next_u64() & 0xFF) as u8;
                }
                if len >= 4 && iter % 4 == 1 {
                    buf[0..4].copy_from_slice(OWOR_MAGIC);
                }
                buf
            };

            if let Ok(frame) = decode_owor_rgba8_frame(&candidate) {
                assert!((1..=MAX_OWOR_DIM).contains(&frame.width));
                assert!((1..=MAX_OWOR_DIM).contains(&frame.height));
                let expected = (frame.width as usize) * (frame.height as usize) * 4;
                assert_eq!(frame.rgba.len(), expected);
                assert!(expected <= MAX_OWOR_FRAMEBUFFER_BYTES);
                // Re-encoding any accepted frame must produce an identical canonical frame
                // once format is normalized to OWOR_FORMAT_RGBA8 (1).
                let reencoded = encode_owor_rgba8_frame(
                    frame.width,
                    frame.height,
                    frame.timestamp_ms,
                    frame.rgba,
                )?;
                candidate[16..20].copy_from_slice(&OWOR_FORMAT_RGBA8.to_le_bytes());
                assert_eq!(reencoded, candidate);
            }
        }
        Ok(())
    }

    #[test]
    fn owor_decode_rejects_corrupt_truncated_trailing_overflow_and_pty_be_headers()
    -> Result<(), CtlError> {
        let pixels = vec![0xAAu8; 4 * 2 * 4];
        let valid = encode_owor_rgba8_frame(4, 2, 99, &pixels)?;

        // Empty and truncated headers
        assert!(decode_owor_rgba8_frame(&[]).is_err());
        assert!(decode_owor_rgba8_frame(&valid[..OWOR_HEADER_BYTES - 1]).is_err());

        // 16-byte big-endian PTY replay OWOR header must fail closed (both short and padded)
        let mut pty_be = Vec::new();
        pty_be.extend_from_slice(b"OWOR");
        pty_be.extend_from_slice(&1u32.to_be_bytes());
        pty_be.extend_from_slice(&16u64.to_be_bytes());
        assert!(decode_owor_rgba8_frame(&pty_be).is_err());
        pty_be.extend_from_slice(&[0u8; 16]);
        assert!(decode_owor_rgba8_frame(&pty_be).is_err());

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(decode_owor_rgba8_frame(&bad_magic).is_err());

        // Bad version (0 and 2)
        for bad_ver in [0u32, 2u32, u32::MAX] {
            let mut buf = valid.clone();
            buf[4..8].copy_from_slice(&bad_ver.to_le_bytes());
            assert!(decode_owor_rgba8_frame(&buf).is_err());
        }

        // Bad format (>= 2)
        for bad_fmt in [2u32, 99u32, u32::MAX] {
            let mut buf = valid.clone();
            buf[16..20].copy_from_slice(&bad_fmt.to_le_bytes());
            assert!(decode_owor_rgba8_frame(&buf).is_err());
        }

        // Zero / oversized / overflow dimensions
        for (w, h) in [
            (0u32, 2u32),
            (2u32, 0u32),
            (MAX_OWOR_DIM + 1, 1),
            (1, MAX_OWOR_DIM + 1),
            (MAX_OWOR_DIM, MAX_OWOR_DIM),
            (u32::MAX, u32::MAX),
        ] {
            let mut buf = valid.clone();
            buf[8..12].copy_from_slice(&w.to_le_bytes());
            buf[12..16].copy_from_slice(&h.to_le_bytes());
            assert!(decode_owor_rgba8_frame(&buf).is_err());
        }

        // Truncated payload and trailing garbage byte
        assert!(decode_owor_rgba8_frame(&valid[..valid.len() - 1]).is_err());
        let mut trailing = valid;
        trailing.push(0x00);
        assert!(decode_owor_rgba8_frame(&trailing).is_err());
        Ok(())
    }
}
