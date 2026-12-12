use crate::error::PackError;
use crate::model::SpriteDescriptor;
use crate::{PngInfo, MAX_DECODED_RGBA_BYTES};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const BYTES_PER_RGBA_PIXEL: u64 = 4;

/// Validates raw PNG bytes: signature, every chunk's IEEE 802.3 CRC32, `IHDR`, `IDAT`, `IEND`
/// with zero trailing bytes, and decoded RGBA buffer `<= MAX_DECODED_RGBA_BYTES` (16 MiB).
pub fn validate_png_bytes_named(path: &str, bytes: &[u8]) -> Result<PngInfo, PackError> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "missing or invalid 8-byte PNG signature".to_owned(),
        });
    }

    let mut offset = 8usize;
    let mut ihdr: Option<PngInfo> = None;
    let mut saw_idat = false;
    let mut saw_iend = false;

    while offset < bytes.len() {
        if saw_iend {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: "unexpected trailing bytes after IEND chunk".to_owned(),
            });
        }
        let header_end = offset
            .checked_add(8)
            .ok_or_else(|| PackError::PngInvalid {
                path: path.to_owned(),
                reason: "chunk offset overflow".to_owned(),
            })?;
        if header_end > bytes.len() {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: "truncated PNG chunk header".to_owned(),
            });
        }

        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = header_end;
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| PackError::PngInvalid {
                path: path.to_owned(),
                reason: "chunk length overflow".to_owned(),
            })?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| PackError::PngInvalid {
                path: path.to_owned(),
                reason: "chunk CRC offset overflow".to_owned(),
            })?;
        if crc_end > bytes.len() {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: "truncated PNG chunk payload or CRC".to_owned(),
            });
        }

        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let actual_crc = crc32(&bytes[offset + 4..data_end]);
        if actual_crc != expected_crc {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: format!(
                    "CRC32 mismatch on chunk {:?} (expected {expected_crc:#010x}, got {actual_crc:#010x})",
                    String::from_utf8_lossy(chunk_type)
                ),
            });
        }

        let data = &bytes[data_start..data_end];
        if ihdr.is_none() {
            if chunk_type != b"IHDR" || data.len() != 13 {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "first PNG chunk must be 13-byte IHDR".to_owned(),
                });
            }
            ihdr = Some(parse_ihdr(path, data)?);
        } else if chunk_type == b"IHDR" {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: "duplicate IHDR chunk".to_owned(),
            });
        } else if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            if !data.is_empty() {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "IEND chunk must have zero length".to_owned(),
                });
            }
            saw_iend = true;
        }

        offset = crc_end;
    }

    let info = ihdr.ok_or_else(|| PackError::PngInvalid {
        path: path.to_owned(),
        reason: "missing IHDR chunk".to_owned(),
    })?;
    if !saw_idat {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "missing IDAT image data chunk".to_owned(),
        });
    }
    if !saw_iend {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "missing terminating IEND chunk".to_owned(),
        });
    }

    Ok(info)
}

/// Validates PNG integrity + RGBA cap + exact integer `frame_w`/`frame_h` grid math for every
/// declared animation row and frame count.
pub fn validate_sprite_png_named(
    path: &str,
    bytes: &[u8],
    sprite: &SpriteDescriptor,
) -> Result<PngInfo, PackError> {
    let info = validate_png_bytes_named(path, bytes)?;
    if sprite.frame_w == 0 || sprite.frame_h == 0 {
        return Err(PackError::PngGridMismatch {
            path: path.to_owned(),
            width: info.width,
            height: info.height,
            frame_w: sprite.frame_w,
            frame_h: sprite.frame_h,
            reason: "frame dimensions must be non-zero".to_owned(),
        });
    }
    if info.width % sprite.frame_w != 0 || info.height % sprite.frame_h != 0 {
        return Err(PackError::PngGridMismatch {
            path: path.to_owned(),
            width: info.width,
            height: info.height,
            frame_w: sprite.frame_w,
            frame_h: sprite.frame_h,
            reason: "sheet dimensions must be exact integer multiples of frame_w and frame_h"
                .to_owned(),
        });
    }
    let cols = info.width / sprite.frame_w;
    let rows = info.height / sprite.frame_h;
    for (slug, anim) in &sprite.animations {
        if anim.row >= rows {
            return Err(PackError::PngGridMismatch {
                path: path.to_owned(),
                width: info.width,
                height: info.height,
                frame_w: sprite.frame_w,
                frame_h: sprite.frame_h,
                reason: format!("animation '{slug}' row {} >= sheet rows {rows}", anim.row),
            });
        }
        if anim.frames > cols {
            return Err(PackError::PngGridMismatch {
                path: path.to_owned(),
                width: info.width,
                height: info.height,
                frame_w: sprite.frame_w,
                frame_h: sprite.frame_h,
                reason: format!(
                    "animation '{slug}' frames {} > sheet columns {cols}",
                    anim.frames
                ),
            });
        }
    }
    Ok(info)
}

fn parse_ihdr(path: &str, data: &[u8]) -> Result<PngInfo, PackError> {
    let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let bit_depth = data[8];
    let color_type = data[9];
    let compression = data[10];
    let filter = data[11];
    let interlace = data[12];

    if width == 0 || height == 0 {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "PNG width and height must be > 0".to_owned(),
        });
    }
    if compression != 0 || filter != 0 || interlace > 1 {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "unsupported PNG IHDR compression/filter/interlace parameters".to_owned(),
        });
    }
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: format!(
                "invalid PNG color_type/bit_depth combination ({color_type}/{bit_depth})"
            ),
        });
    }

    let decoded_rgba_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(BYTES_PER_RGBA_PIXEL))
        .ok_or(PackError::PngDecodedRgbaExceeded {
            path: path.to_owned(),
            decoded_bytes: u64::MAX,
            max_bytes: MAX_DECODED_RGBA_BYTES,
        })?;
    if decoded_rgba_bytes > MAX_DECODED_RGBA_BYTES {
        return Err(PackError::PngDecodedRgbaExceeded {
            path: path.to_owned(),
            decoded_bytes: decoded_rgba_bytes,
            max_bytes: MAX_DECODED_RGBA_BYTES,
        });
    }

    Ok(PngInfo {
        width,
        height,
        bit_depth,
        color_type,
        decoded_rgba_bytes,
    })
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}
