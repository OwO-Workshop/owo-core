//! Re-exports canonical BLAKE3, SHA-256, RGB565, and PNG encoding helpers from `owo-ctl` / `owo-packs`.

pub use owo_ctl::hash::{blake3_hash, blake3_hex, bytes_to_lower_hex, rgb8_to_rgb565, sha256_hex};

use crate::error::HwError;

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

/// Encodes an RGBA8 buffer (`width * height * 4` bytes) into a compressed PNG via `owo-packs`.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, HwError> {
    owo_packs::encode_rgba_png(width, height, rgba)
        .map_err(|err| HwError::PngEncoding(err.to_string()))
}

/// Parses a 64-character hexadecimal BLAKE3 digest into 32 raw bytes.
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

#[cfg(test)]
mod tests {
    use super::*;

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
