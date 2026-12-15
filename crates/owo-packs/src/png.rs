use std::ffi::{c_int, c_ulong};

use crate::error::PackError;
use crate::model::SpriteDescriptor;
use crate::{PngInfo, MAX_DECODED_RGBA_BYTES};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const BYTES_PER_RGBA_PIXEL: u64 = 4;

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
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
    ) -> c_int;
}

/// Decoded RGBA8 PNG image returned by [`decode_png_rgba`] / [`decode_png_rgba_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPng {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Validates raw PNG bytes: signature, ASCII chunk types, every chunk's IEEE 802.3 CRC32,
/// `IHDR`, `PLTE` (when indexed color_type 3), contiguous non-empty `IDAT`, `IEND` with zero
/// trailing bytes, and decoded RGBA buffer `<= MAX_DECODED_RGBA_BYTES` (16 MiB).
pub fn validate_png_bytes_named(path: &str, bytes: &[u8]) -> Result<PngInfo, PackError> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "missing or invalid 8-byte PNG signature".to_owned(),
        });
    }

    let mut offset = 8usize;
    let mut ihdr: Option<PngInfo> = None;
    let mut saw_plte = false;
    let mut idat_bytes: usize = 0;
    let mut idat_finished = false;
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
        if !chunk_type.iter().all(u8::is_ascii_alphabetic) {
            return Err(PackError::PngInvalid {
                path: path.to_owned(),
                reason: "non-ASCII PNG chunk type".to_owned(),
            });
        }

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
        } else if chunk_type == b"PLTE" {
            if idat_bytes > 0 || idat_finished {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "PLTE chunk must appear before IDAT".to_owned(),
                });
            }
            if data.is_empty() || !data.len().is_multiple_of(3) || data.len() > 768 {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "invalid PLTE palette length".to_owned(),
                });
            }
            saw_plte = true;
        } else if chunk_type == b"IDAT" {
            if idat_finished {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "non-contiguous IDAT chunks".to_owned(),
                });
            }
            idat_bytes = idat_bytes.saturating_add(data.len());
        } else if chunk_type == b"IEND" {
            if !data.is_empty() {
                return Err(PackError::PngInvalid {
                    path: path.to_owned(),
                    reason: "IEND chunk must have zero length".to_owned(),
                });
            }
            saw_iend = true;
        } else if idat_bytes > 0 {
            idat_finished = true;
        }

        offset = crc_end;
    }

    let info = ihdr.ok_or_else(|| PackError::PngInvalid {
        path: path.to_owned(),
        reason: "missing IHDR chunk".to_owned(),
    })?;
    if info.color_type == 3 && !saw_plte {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "indexed PNG (color_type=3) missing required PLTE chunk".to_owned(),
        });
    }
    if idat_bytes == 0 {
        return Err(PackError::PngInvalid {
            path: path.to_owned(),
            reason: "missing non-empty IDAT image data chunk".to_owned(),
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
    if sprite.animations.is_empty() {
        return Err(PackError::PngGridMismatch {
            path: path.to_owned(),
            width: info.width,
            height: info.height,
            frame_w: sprite.frame_w,
            frame_h: sprite.frame_h,
            reason: "sprite descriptor must declare at least one animation".to_owned(),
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
        if anim.frames == 0 {
            return Err(PackError::PngGridMismatch {
                path: path.to_owned(),
                width: info.width,
                height: info.height,
                frame_w: sprite.frame_w,
                frame_h: sprite.frame_h,
                reason: format!("animation '{slug}' must declare frames >= 1"),
            });
        }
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

/// Computes IEEE 802.3 CRC32 used by PNG chunks.
pub fn crc32(bytes: &[u8]) -> u32 {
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

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), PackError> {
    let len_i32 = i32::try_from(data.len()).map_err(|_| PackError::PngInvalid {
        path: "<encode.png>".to_owned(),
        reason: "PNG chunk exceeds ISO 2^31-1 length limit".to_owned(),
    })?;
    let len = len_i32 as u32;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[crc_start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Encodes an RGBA8 pixel buffer (`width * height * 4` bytes) into a valid compressed PNG
/// using system `libz` (compression level 1, filter 0).
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PackError> {
    if width == 0 || height == 0 || i32::try_from(width).is_err() || i32::try_from(height).is_err()
    {
        return Err(PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: "PNG dimensions must be in 1..=2147483647".to_owned(),
        });
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: "PNG row size overflow".to_owned(),
        })?;
    let expected_rgba = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: "PNG framebuffer size overflow".to_owned(),
        })?;
    if rgba.len() != expected_rgba {
        return Err(PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: format!(
                "RGBA buffer length {} does not match {}x{}x4 ({})",
                rgba.len(),
                width,
                height,
                expected_rgba
            ),
        });
    }

    let raw_len = row_bytes
        .checked_add(1)
        .and_then(|r| r.checked_mul(height as usize))
        .ok_or_else(|| PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: "PNG scanline buffer size overflow".to_owned(),
        })?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }

    let src_len = c_ulong::try_from(raw.len()).map_err(|_| PackError::PngInvalid {
        path: "<encode.png>".to_owned(),
        reason: "PNG scanline length exceeds zlib limit".to_owned(),
    })?;
    // SAFETY: `compressBound` is a pure calculation taking only the source length.
    let bound = unsafe { compressBound(src_len) };
    let bound_usize = usize::try_from(bound).map_err(|_| PackError::PngInvalid {
        path: "<encode.png>".to_owned(),
        reason: "zlib compressBound exceeds usize".to_owned(),
    })?;
    let mut compressed = vec![0u8; bound_usize];
    let mut dest_len = bound;
    // SAFETY: `compressed` is writable for `dest_len` bytes and `raw` is readable for `src_len` bytes.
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
        return Err(PackError::PngInvalid {
            path: "<encode.png>".to_owned(),
            reason: format!("zlib compress2 failed (rc={rc})"),
        });
    }
    let final_len = usize::try_from(dest_len).map_err(|_| PackError::PngInvalid {
        path: "<encode.png>".to_owned(),
        reason: "zlib output length exceeds usize".to_owned(),
    })?;
    compressed.truncate(final_len);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 6; // RGBA color type
    ihdr[10] = 0; // deflate compression
    ihdr[11] = 0; // adaptive filter method 0
    ihdr[12] = 0; // non-interlaced

    let mut out = Vec::with_capacity(8 + 25 + compressed.len() + 12 + 12);
    out.extend_from_slice(&PNG_SIGNATURE);
    push_png_chunk(&mut out, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut out, *b"IDAT", &compressed)?;
    push_png_chunk(&mut out, *b"IEND", &[])?;
    Ok(out)
}

/// Decodes an 8-bit non-interlaced PNG (color types `6` RGBA8 or `2` RGB8, all 5 scanline
/// filters) into RGBA8 pixels, bounded by `MAX_DECODED_RGBA_BYTES` (16 MiB).
pub fn decode_png_rgba(bytes: &[u8]) -> Result<DecodedPng, PackError> {
    decode_png_rgba_bounded(bytes, MAX_DECODED_RGBA_BYTES as usize)
}

/// Decodes an 8-bit non-interlaced PNG (color types `6` RGBA8 or `2` RGB8, all 5 scanline
/// filters) into RGBA8 pixels, enforcing an explicit `max_decoded_bytes` RGBA cap (and matching
/// compressed IDAT / raw scanline bounds).
pub fn decode_png_rgba_bounded(
    bytes: &[u8],
    max_decoded_bytes: usize,
) -> Result<DecodedPng, PackError> {
    const PATH: &str = "<memory.png>";
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "missing or invalid 8-byte PNG signature".to_owned(),
        });
    }

    let mut pos = 8usize;
    let mut ihdr: Option<(u32, u32, u8)> = None;
    let mut idat = Vec::new();
    let mut idat_finished = false;
    let mut saw_iend = false;

    while pos < bytes.len() {
        if saw_iend {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "unexpected trailing bytes after IEND chunk".to_owned(),
            });
        }
        let header_end = pos.checked_add(8).ok_or_else(|| PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "chunk offset overflow".to_owned(),
        })?;
        if header_end > bytes.len() {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "truncated PNG chunk header".to_owned(),
            });
        }

        let length =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        if !chunk_type.iter().all(u8::is_ascii_alphabetic) {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "non-ASCII PNG chunk type".to_owned(),
            });
        }

        let data_start = header_end;
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "chunk length overflow".to_owned(),
            })?;
        let crc_end = data_end.checked_add(4).ok_or_else(|| PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "chunk CRC offset overflow".to_owned(),
        })?;
        if crc_end > bytes.len() {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "truncated PNG chunk payload or CRC".to_owned(),
            });
        }

        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let actual_crc = crc32(&bytes[pos + 4..data_end]);
        if actual_crc != expected_crc {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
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
                    path: PATH.to_owned(),
                    reason: "first PNG chunk must be 13-byte IHDR".to_owned(),
                });
            }
            let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            let bit_depth = data[8];
            let color_type = data[9];
            let compression = data[10];
            let filter = data[11];
            let interlace = data[12];
            if width == 0 || height == 0 {
                return Err(PackError::PngInvalid {
                    path: PATH.to_owned(),
                    reason: "PNG width and height must be > 0".to_owned(),
                });
            }
            if bit_depth != 8 || !matches!(color_type, 2 | 6) {
                return Err(PackError::PngInvalid {
                    path: PATH.to_owned(),
                    reason: format!(
                        "unsupported PNG bit_depth={bit_depth} color_type={color_type}"
                    ),
                });
            }
            if compression != 0 || filter != 0 || interlace != 0 {
                return Err(PackError::PngInvalid {
                    path: PATH.to_owned(),
                    reason: "unsupported PNG compression/filter/interlace parameters".to_owned(),
                });
            }
            let decoded_rgba_bytes = u64::from(width)
                .checked_mul(u64::from(height))
                .and_then(|px| px.checked_mul(BYTES_PER_RGBA_PIXEL))
                .ok_or(PackError::PngDecodedRgbaExceeded {
                    path: PATH.to_owned(),
                    decoded_bytes: u64::MAX,
                    max_bytes: max_decoded_bytes as u64,
                })?;
            if decoded_rgba_bytes > max_decoded_bytes as u64 {
                return Err(PackError::PngDecodedRgbaExceeded {
                    path: PATH.to_owned(),
                    decoded_bytes: decoded_rgba_bytes,
                    max_bytes: max_decoded_bytes as u64,
                });
            }
            ihdr = Some((width, height, color_type));
        } else if chunk_type == b"IHDR" {
            return Err(PackError::PngInvalid {
                path: PATH.to_owned(),
                reason: "duplicate IHDR chunk".to_owned(),
            });
        } else if chunk_type == b"IDAT" {
            if idat_finished {
                return Err(PackError::PngInvalid {
                    path: PATH.to_owned(),
                    reason: "non-contiguous IDAT chunks".to_owned(),
                });
            }
            // Bound compressed IDAT to avoid unbounded memory before zlib uncompress.
            let idat_cap = max_decoded_bytes.saturating_add(65_536);
            if idat.len().saturating_add(data.len()) > idat_cap {
                return Err(PackError::PngDecodedRgbaExceeded {
                    path: PATH.to_owned(),
                    decoded_bytes: idat.len().saturating_add(data.len()) as u64,
                    max_bytes: idat_cap as u64,
                });
            }
            idat.extend_from_slice(data);
        } else if chunk_type == b"IEND" {
            if !data.is_empty() {
                return Err(PackError::PngInvalid {
                    path: PATH.to_owned(),
                    reason: "IEND chunk must have zero length".to_owned(),
                });
            }
            saw_iend = true;
        } else if !idat.is_empty() {
            idat_finished = true;
        }

        pos = crc_end;
    }

    let (width, height, color_type) = ihdr.ok_or_else(|| PackError::PngInvalid {
        path: PATH.to_owned(),
        reason: "missing IHDR chunk".to_owned(),
    })?;
    if idat.is_empty() || !saw_iend {
        return Err(PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "missing IDAT or IEND chunk".to_owned(),
        });
    }

    let bpp = if color_type == 6 { 4usize } else { 3usize };
    let stride = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "PNG stride overflow".to_owned(),
        })?;
    let expected_raw_len = stride
        .checked_add(1)
        .and_then(|r| r.checked_mul(height as usize))
        .ok_or_else(|| PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "PNG scanline size overflow".to_owned(),
        })?;

    let mut raw = vec![0u8; expected_raw_len];
    let mut dest_len = c_ulong::try_from(expected_raw_len).map_err(|_| PackError::PngInvalid {
        path: PATH.to_owned(),
        reason: "PNG exceeds zlib buffer limit".to_owned(),
    })?;
    let src_len = c_ulong::try_from(idat.len()).map_err(|_| PackError::PngInvalid {
        path: PATH.to_owned(),
        reason: "PNG IDAT exceeds zlib length".to_owned(),
    })?;
    // SAFETY: `raw` is writable for `dest_len` bytes and `idat` is readable for `src_len` bytes.
    let rc = unsafe { uncompress(raw.as_mut_ptr(), &raw mut dest_len, idat.as_ptr(), src_len) };
    if rc != 0 || usize::try_from(dest_len) != Ok(expected_raw_len) {
        return Err(PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: format!("zlib uncompress failed (rc={rc})"),
        });
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PackError::PngInvalid {
            path: PATH.to_owned(),
            reason: "PNG RGBA size overflow".to_owned(),
        })?;
    let mut rgba = Vec::with_capacity(rgba_len);
    let mut prev_scanline = vec![0u8; stride];
    let mut curr_scanline = vec![0u8; stride];

    for y in 0..(height as usize) {
        let row_start = y * (stride + 1);
        let filter = raw[row_start];
        let src_row = &raw[row_start + 1..row_start + 1 + stride];
        for x in 0..stride {
            let left = if x >= bpp { curr_scanline[x - bpp] } else { 0 };
            let up = prev_scanline[x];
            let up_left = if x >= bpp { prev_scanline[x - bpp] } else { 0 };
            let recon = match filter {
                0 => src_row[x],
                1 => src_row[x].wrapping_add(left),
                2 => src_row[x].wrapping_add(up),
                3 => src_row[x].wrapping_add(((u16::from(left) + u16::from(up)) >> 1) as u8),
                4 => src_row[x].wrapping_add(paeth_predictor(left, up, up_left)),
                other => {
                    return Err(PackError::PngInvalid {
                        path: PATH.to_owned(),
                        reason: format!("unsupported PNG scanline filter {other}"),
                    });
                }
            };
            curr_scanline[x] = recon;
        }
        if color_type == 6 {
            rgba.extend_from_slice(&curr_scanline);
        } else {
            for px in curr_scanline.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        std::mem::swap(&mut prev_scanline, &mut curr_scanline);
    }

    Ok(DecodedPng {
        width,
        height,
        rgba,
    })
}

const fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let ai = a as i32;
    let bi = b as i32;
    let ci = c as i32;
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn encode_and_decode_rgba_png_round_trip() -> TestResult {
        let width = 5u32;
        let height = 4u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for i in 0..(width * height) {
            rgba.push((i.wrapping_mul(29) & 0xFF) as u8);
            rgba.push((i.wrapping_mul(53) & 0xFF) as u8);
            rgba.push((i.wrapping_mul(97) & 0xFF) as u8);
            rgba.push(if i % 3 == 0 { 128 } else { 255 });
        }
        let encoded = encode_rgba_png(width, height, &rgba)?;
        let info = validate_png_bytes_named("<roundtrip.png>", &encoded)?;
        assert_eq!((info.width, info.height, info.bit_depth, info.color_type), (5, 4, 8, 6));

        let decoded = decode_png_rgba(&encoded)?;
        assert_eq!(decoded.width, width);
        assert_eq!(decoded.height, height);
        assert_eq!(decoded.rgba, rgba);
        Ok(())
    }

    #[test]
    fn decode_png_rejects_corrupt_crc_truncated_and_cap_exceeded() -> TestResult {
        let rgba = vec![0xAAu8; 4 * 4 * 4];
        let encoded = encode_rgba_png(4, 4, &rgba)?;

        // Bound cap enforced fail-closed.
        let cap_err = decode_png_rgba_bounded(&encoded, 16);
        assert!(matches!(cap_err, Err(PackError::PngDecodedRgbaExceeded { .. })));

        // Corrupt CRC rejected.
        let mut bad_crc = encoded.clone();
        if let Some(last_idat_byte) = bad_crc.get_mut(encoded.len() - 13) {
            *last_idat_byte ^= 0xFF;
        }
        assert!(matches!(decode_png_rgba(&bad_crc), Err(PackError::PngInvalid { .. })));

        // Invalid signature & empty input rejected.
        assert!(decode_png_rgba(b"not-a-png").is_err());
        assert!(decode_png_rgba(&[]).is_err());

        // Zero dims / mismatched buffer rejected on encode.
        assert!(encode_rgba_png(0, 4, &[]).is_err());
        assert!(encode_rgba_png(4, 4, &[0u8; 10]).is_err());
        Ok(())
    }

    #[test]
    fn decode_png_handles_rgb8_and_all_five_scanline_filters() -> TestResult {
        // 3x5 RGB8 image where row y uses PNG filter y (0=None, 1=Sub, 2=Up, 3=Avg, 4=Paeth).
        let width = 3u32;
        let height = 5u32;
        let bpp = 3usize;
        let stride = (width as usize) * bpp;
        let mut pixels = vec![vec![0u8; stride]; height as usize];
        for (y, row) in pixels.iter_mut().enumerate() {
            for (x, byte) in row.iter_mut().enumerate() {
                *byte = ((y * 41 + x * 19 + 7) & 0xFF) as u8;
            }
        }
        let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
        for y in 0..(height as usize) {
            let filter = y as u8;
            raw.push(filter);
            for x in 0..stride {
                let curr = pixels[y][x];
                let left = if x >= bpp { pixels[y][x - bpp] } else { 0 };
                let up = if y > 0 { pixels[y - 1][x] } else { 0 };
                let up_left = if y > 0 && x >= bpp { pixels[y - 1][x - bpp] } else { 0 };
                let enc = match filter {
                    0 => curr,
                    1 => curr.wrapping_sub(left),
                    2 => curr.wrapping_sub(up),
                    3 => curr.wrapping_sub(((u16::from(left) + u16::from(up)) >> 1) as u8),
                    4 => curr.wrapping_sub(paeth_predictor(left, up, up_left)),
                    _ => curr,
                };
                raw.push(enc);
            }
        }
        let src_len = c_ulong::try_from(raw.len())?;
        // SAFETY: `compressBound` takes only source length.
        let bound = unsafe { compressBound(src_len) };
        let mut compressed = vec![0u8; usize::try_from(bound)?];
        let mut dest_len = bound;
        // SAFETY: valid buffers for compress2.
        let rc = unsafe {
            compress2(
                compressed.as_mut_ptr(),
                &raw mut dest_len,
                raw.as_ptr(),
                src_len,
                1,
            )
        };
        assert_eq!(rc, 0);
        compressed.truncate(usize::try_from(dest_len)?);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = 2; // RGB8
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_SIGNATURE);
        push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
        push_png_chunk(&mut png, *b"IDAT", &compressed)?;
        push_png_chunk(&mut png, *b"IEND", &[])?;

        let decoded = decode_png_rgba(&png)?;
        assert_eq!((decoded.width, decoded.height), (width, height));
        let mut expected_rgba = Vec::new();
        for row in &pixels {
            for px in row.as_chunks::<3>().0 {
                expected_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        assert_eq!(decoded.rgba, expected_rgba);
        Ok(())
    }
}
