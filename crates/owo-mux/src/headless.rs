//! Headless `mux.capture` and `mux.inject` seams for `owo-mux` (`CHARTER.md` §9).
//!
//! - [`HeadlessMuxHost`]: coordinates a [`MuxRenderTarget`] and injectable [`Clock`] to serve
//!   `mux.capture` (dirfd-pinned atomic `0600` PNG under `~/.owo/global/captures/` + structured
//!   `layout_rects`).
//! - [`InputInjector`]: coordinate / semantic `target_id` resolution helper shared by `BoringShell`.

use std::ffi::{c_int, c_long, c_uint, c_ulong, c_void};
use std::path::{Path, PathBuf};

use owo_ctl::{
    ArtifactKind, ArtifactRef, CAPTURE_MAX_PNG_DIM, CaptureError, CaptureRequest, CaptureResult,
    Clock, CtlError, LayoutRect, StagedCaptureGuard, stage_validate_and_promote_png,
    strip_trailing_slashes, validate_capture_out_path,
};

use crate::metal_renderer::MetalSceneRenderer;
use crate::raster::SceneRasterTarget;
use crate::render_target::{MuxRenderTarget, RenderError, RenderScene};
use crate::{chrome_style_wire_display_mode, ChromeStyle};

/// Canonical double-tap timing window in milliseconds (`CHARTER.md` §9, Variant `#16`).
pub const DOUBLE_TAP_WINDOW_MS: u64 = 300;

/// Canonical hold-to-delete duration threshold in milliseconds (`CHARTER.md` §9).
pub const HOLD_DELETE_THRESHOLD_MS: u64 = 1_600;

/// Canonical Variant `#16` geometry constants (`CHARTER.md` §3.4 / `#10` / `#65`).
pub const SHELL_PAD_Y: f64 = 12.0;
pub const SHELL_PAD_X: f64 = 14.0;
pub const SHELL_GAP_Y: f64 = 10.0;
pub const SHELL_GAP_X: f64 = 12.0;
pub const TOP_BAR_HEIGHT: f64 = 46.0;
pub const AUTH_PILL_HEIGHT: f64 = 26.0;
pub const LEFT_RAIL_WIDTH: f64 = 288.0;
pub const STATUS_STRIP_HEIGHT: f64 = 92.0;
pub const SESSION_TILE_HEIGHT: f64 = 62.0;
pub const RIGHT_PANEL_WIDTH: f64 = 316.0;

/// Default Boring skin identifier.
pub const DEFAULT_BORING_SKIN: &str = "clean-studio";

/// Default Fun skin identifier.
pub const DEFAULT_FUN_SKIN: &str = "pixel-biome";

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Minimum RGBA byte count before `encode_rgba_png` fans out across worker threads.
const PARALLEL_PNG_MIN_BYTES: usize = 256 * 1024;
/// Minimum image height (rows) before `encode_rgba_png` fans out across worker threads.
const PARALLEL_PNG_MIN_ROWS: usize = 128;
/// Upper bound on worker threads for parallel PNG deflate so capture never oversubscribes.
const PARALLEL_PNG_MAX_WORKERS: usize = 8;

const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_SYNC_FLUSH: c_int = 2;
const Z_FINISH: c_int = 4;
const Z_DEFLATED: c_int = 8;
const Z_DEFAULT_STRATEGY: c_int = 0;
const ZLIB_VERSION_CSTR: &[u8] = b"1.2.12\0";

#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const i8,
    state: *mut c_void,
    zalloc: *mut c_void,
    zfree: *mut c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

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
    fn deflateInit2_(
        strm: *mut ZStream,
        level: c_int,
        method: c_int,
        window_bits: c_int,
        mem_level: c_int,
        strategy: c_int,
        version: *const u8,
        stream_size: c_int,
    ) -> c_int;
    fn deflate(strm: *mut ZStream, flush: c_int) -> c_int;
    fn deflateEnd(strm: *mut ZStream) -> c_int;
    fn adler32(adler: c_ulong, buf: *const u8, len: c_uint) -> c_ulong;
    fn adler32_combine(adler1: c_ulong, adler2: c_ulong, len2: c_long) -> c_ulong;
}

/// Computes standard IEEE 802.3 CRC-32 (delegating to canonical [`owo_packs::png_crc32`]).
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    owo_packs::png_crc32(bytes)
}

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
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

/// Pure-Rust streaming FIPS 180-4 SHA-256 digest returned as lowercase 64-character hex.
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

    // Pad remaining `< 64` bytes into 1 or 2 fixed stack blocks (zero heap copy).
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

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for byte in word.to_be_bytes() {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), RenderError> {
    // ISO/IEC 15948 bounds every PNG chunk length to 2^31 - 1.
    let len_i32 = i32::try_from(data.len()).map_err(|_| {
        RenderError::PngEncoding("PNG chunk exceeds ISO 2^31-1 length limit".into())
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

fn compress_scanlines_single(
    row_bytes: usize,
    height: usize,
    rgba: &[u8],
) -> Result<Vec<u8>, RenderError> {
    let raw_len = (row_bytes + 1)
        .checked_mul(height)
        .ok_or_else(|| RenderError::PngEncoding("scanline buffer size overflow".into()))?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }

    let src_len = c_ulong::try_from(raw.len())
        .map_err(|_| RenderError::PngEncoding("scanline length exceeds zlib limit".into()))?;
    // SAFETY: `compressBound` is a pure calculation taking only the source length.
    let bound = unsafe { compressBound(src_len) };
    let bound_usize = usize::try_from(bound)
        .map_err(|_| RenderError::PngEncoding("zlib bound exceeds usize".into()))?;
    let mut compressed = vec![0u8; bound_usize];
    let mut dest_len = bound;

    // Level 1 yields fast compression while shrinking flat UI frames by >50x.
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
    if rc != Z_OK {
        return Err(RenderError::PngEncoding(format!(
            "zlib compress2 failed with code {rc}"
        )));
    }
    let final_len = usize::try_from(dest_len)
        .map_err(|_| RenderError::PngEncoding("zlib output length exceeds usize".into()))?;
    if final_len > compressed.len() {
        return Err(RenderError::PngEncoding(
            "zlib output length exceeded destination buffer".into(),
        ));
    }
    compressed.truncate(final_len);
    Ok(compressed)
}

struct DeflateChunk {
    bytes: Vec<u8>,
    adler: c_ulong,
    raw_len: c_long,
}

fn compress_raw_deflate_chunk(
    row_bytes: usize,
    chunk_rows: usize,
    slice: &[u8],
    is_last: bool,
) -> Result<DeflateChunk, RenderError> {
    let raw_len = (row_bytes + 1)
        .checked_mul(chunk_rows)
        .ok_or_else(|| RenderError::PngEncoding("chunk scanline buffer size overflow".into()))?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in slice.chunks_exact(row_bytes) {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }
    let raw_len_u32 = c_uint::try_from(raw.len())
        .map_err(|_| RenderError::PngEncoding("chunk length exceeds zlib u32 limit".into()))?;
    let raw_len_long = c_long::try_from(raw.len())
        .map_err(|_| RenderError::PngEncoding("chunk length exceeds zlib long limit".into()))?;
    let src_len = c_ulong::try_from(raw.len())
        .map_err(|_| RenderError::PngEncoding("chunk length exceeds zlib ulong limit".into()))?;

    // SAFETY: `raw` is valid for `raw_len_u32` readable bytes.
    let chunk_adler = unsafe { adler32(1, raw.as_ptr(), raw_len_u32) };

    // SAFETY: `compressBound` is a pure calculation taking only the source length.
    let bound = unsafe { compressBound(src_len) };
    let bound_usize = usize::try_from(bound)
        .ok()
        .and_then(|b| b.checked_add(16))
        .ok_or_else(|| RenderError::PngEncoding("zlib bound exceeds usize".into()))?;
    let bound_u32 = c_uint::try_from(bound_usize)
        .map_err(|_| RenderError::PngEncoding("zlib bound exceeds u32".into()))?;
    let stream_size = c_int::try_from(std::mem::size_of::<ZStream>())
        .map_err(|_| RenderError::PngEncoding("ZStream size exceeds c_int".into()))?;

    let mut out: Vec<u8> = Vec::with_capacity(bound_usize);
    let mut strm = ZStream {
        next_in: raw.as_ptr(),
        avail_in: raw_len_u32,
        total_in: 0,
        next_out: out.as_mut_ptr(),
        avail_out: bound_u32,
        total_out: 0,
        msg: std::ptr::null(),
        state: std::ptr::null_mut(),
        zalloc: std::ptr::null_mut(),
        zfree: std::ptr::null_mut(),
        opaque: std::ptr::null_mut(),
        data_type: 0,
        adler: 0,
        reserved: 0,
    };

    // Raw deflate (`window_bits = -15`) at level 1 so independent row stripes concatenate cleanly
    // into a single RFC 1950 zlib stream via `Z_SYNC_FLUSH` + `adler32_combine`.
    // SAFETY: `strm` is a valid `ZStream`, `ZLIB_VERSION_CSTR` is NUL-terminated.
    let init_rc = unsafe {
        deflateInit2_(
            &raw mut strm,
            1,
            Z_DEFLATED,
            -15,
            8,
            Z_DEFAULT_STRATEGY,
            ZLIB_VERSION_CSTR.as_ptr(),
            stream_size,
        )
    };
    if init_rc != Z_OK {
        return Err(RenderError::PngEncoding(format!(
            "zlib deflateInit2_ failed with code {init_rc}"
        )));
    }

    let flush = if is_last { Z_FINISH } else { Z_SYNC_FLUSH };
    // SAFETY: `strm` was initialized by `deflateInit2_`; input/output buffers outlive this call.
    let deflate_rc = unsafe { deflate(&raw mut strm, flush) };
    let total_out = strm.total_out;
    let remaining_in = strm.avail_in;
    // SAFETY: `strm` was initialized by `deflateInit2_` and must be freed regardless of `deflate_rc`.
    let _ = unsafe { deflateEnd(&raw mut strm) };

    let expected_rc = if is_last { Z_STREAM_END } else { Z_OK };
    if deflate_rc != expected_rc || remaining_in != 0 {
        return Err(RenderError::PngEncoding(format!(
            "zlib deflate failed (rc={deflate_rc}, expected={expected_rc}, avail_in={remaining_in})"
        )));
    }
    let out_len = usize::try_from(total_out)
        .map_err(|_| RenderError::PngEncoding("zlib output length exceeds usize".into()))?;
    if out_len > out.capacity() {
        return Err(RenderError::PngEncoding(
            "zlib output length exceeded destination buffer".into(),
        ));
    }
    // SAFETY: `deflate` initialized the first `out_len` bytes of `out` (`out_len <= capacity`).
    unsafe { out.set_len(out_len) };
    Ok(DeflateChunk {
        bytes: out,
        adler: chunk_adler,
        raw_len: raw_len_long,
    })
}

fn compress_scanlines_parallel(
    row_bytes: usize,
    height: usize,
    rgba: &[u8],
    workers: usize,
) -> Result<Vec<u8>, RenderError> {
    let rows_per_chunk = height.div_ceil(workers);
    let results: Vec<Result<DeflateChunk, RenderError>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for chunk_idx in 0..workers {
            let y_start = chunk_idx * rows_per_chunk;
            if y_start >= height {
                break;
            }
            let y_end = ((chunk_idx + 1) * rows_per_chunk).min(height);
            let is_last = y_end == height;
            let slice = &rgba[y_start * row_bytes..y_end * row_bytes];
            handles.push(s.spawn(move || {
                compress_raw_deflate_chunk(row_bytes, y_end - y_start, slice, is_last)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(RenderError::PngEncoding(
                        "parallel PNG deflate worker panicked".into(),
                    ))
                })
            })
            .collect()
    });

    let mut chunks = Vec::with_capacity(results.len());
    let mut total_compressed = 0usize;
    for res in results {
        let chunk = res?;
        total_compressed = total_compressed
            .checked_add(chunk.bytes.len())
            .ok_or_else(|| RenderError::PngEncoding("compressed PNG size overflow".into()))?;
        chunks.push(chunk);
    }

    let mut zlib = Vec::with_capacity(total_compressed + 6);
    // RFC 1950 zlib header: CMF=0x78 (deflate, 32KiB window), FLG=0x01 (level 1, FCHECK valid).
    zlib.push(0x78);
    zlib.push(0x01);
    let mut combined_adler: c_ulong = 1;
    for chunk in &chunks {
        zlib.extend_from_slice(&chunk.bytes);
        // SAFETY: `adler32_combine` is a pure arithmetic function over checksum values.
        combined_adler = unsafe { adler32_combine(combined_adler, chunk.adler, chunk.raw_len) };
    }
    let adler_u32 = u32::try_from(combined_adler & 0xFFFF_FFFF)
        .map_err(|_| RenderError::PngEncoding("adler32 checksum overflow".into()))?;
    zlib.extend_from_slice(&adler_u32.to_be_bytes());
    Ok(zlib)
}

/// Encodes an RGBA8 pixel buffer (`width * height * 4` bytes) into a valid compressed PNG.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    if width == 0 || height == 0 || i32::try_from(width).is_err() || i32::try_from(height).is_err()
    {
        return Err(RenderError::PngEncoding(
            "PNG dimensions must be in 1..=2147483647".into(),
        ));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RenderError::PngEncoding("row size overflow".into()))?;
    let height_usize = height as usize;
    let expected_rgba = row_bytes
        .checked_mul(height_usize)
        .ok_or_else(|| RenderError::PngEncoding("framebuffer size overflow".into()))?;
    if rgba.len() != expected_rgba {
        return Err(RenderError::PngEncoding(format!(
            "RGBA buffer length {} does not match {}x{}x4 ({})",
            rgba.len(),
            width,
            height,
            expected_rgba
        )));
    }

    let workers = if expected_rgba >= PARALLEL_PNG_MIN_BYTES && height_usize >= PARALLEL_PNG_MIN_ROWS
    {
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(PARALLEL_PNG_MAX_WORKERS)
            .min(height_usize / 64)
    } else {
        1
    };

    let compressed = if workers > 1 {
        compress_scanlines_parallel(row_bytes, height_usize, rgba, workers)?
    } else {
        compress_scanlines_single(row_bytes, height_usize, rgba)?
    };

    let mut png = Vec::with_capacity(PNG_SIGNATURE.len() + 64 + compressed.len());
    png.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit channels
    ihdr[9] = 6; // RGBA color type
    ihdr[10] = 0; // deflate compression
    ihdr[11] = 0; // adaptive filter method 0
    ihdr[12] = 0; // no interlace
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &compressed)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    Ok(png)
}

fn map_capture_err(err: CaptureError) -> RenderError {
    match err {
        CaptureError::InvalidPath(msg) | CaptureError::PermissionDenied(msg) => {
            RenderError::PathRejected(msg)
        }
        CaptureError::InvalidPng(msg) => RenderError::PngEncoding(msg),
        CaptureError::NotFound(msg) => RenderError::PathRejected(msg),
        CaptureError::Io(io_err) => RenderError::Io(io_err),
    }
}

/// Resolves the `$OWO_HOME` root directory (`explicit` > `OWO_HOME` env > `$HOME/.owo`).
pub fn resolve_owo_home(explicit: Option<&Path>) -> Result<PathBuf, RenderError> {
    let raw = if let Some(root) = explicit {
        root.to_path_buf()
    } else if let Some(env_root) = std::env::var_os("OWO_HOME") {
        if !env_root.is_empty() {
            PathBuf::from(env_root)
        } else {
            default_home_owo()?
        }
    } else {
        default_home_owo()?
    };

    let clean = strip_trailing_slashes(&raw);
    if !clean.is_absolute() {
        return Err(RenderError::PathRejected(
            "owo_home must be an absolute path".into(),
        ));
    }
    Ok(clean)
}

fn default_home_owo() -> Result<PathBuf, RenderError> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            RenderError::PathRejected("neither OWO_HOME nor HOME is set in environment".into())
        })?;
    let home_path = strip_trailing_slashes(&PathBuf::from(home));
    if !home_path.is_absolute() {
        return Err(RenderError::PathRejected(
            "HOME must be an absolute path".into(),
        ));
    }
    Ok(home_path.join(".owo"))
}

fn validate_mux_surface(surface: Option<&str>) -> Result<(), RenderError> {
    if let Some(surf) = surface {
        if surf != "mux" {
            return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                "owo-mux only serves surface 'mux', got '{surf}'"
            ))));
        }
    }
    Ok(())
}

/// Outcome recorded for each individual injected [`owo_ctl::InjectEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchedInput {
    pub timestamp_ms: u64,
    pub action: String,
    pub hit_target_id: Option<String>,
    pub point: Option<(f64, f64)>,
}

/// Strictly in-process target coordinate resolution helper for `mux.inject` (`CHARTER.md` §9).
#[derive(Debug, Default, Clone, Copy)]
pub struct InputInjector;

impl InputInjector {
    /// Resolves an optional semantic `target_id` to its `LayoutRect` center, or validates
    /// raw finite `(x, y)` coordinates.
    pub fn resolve_target_point(
        layout_rects: &[LayoutRect],
        x: f64,
        y: f64,
        target_id: Option<&str>,
    ) -> Result<(f64, f64), RenderError> {
        if let Some(tid) = target_id {
            let rect = layout_rects
                .iter()
                .rev()
                .find(|r| r.id == tid)
                .ok_or_else(|| {
                    RenderError::Ctl(CtlError::InvalidParams(format!(
                        "unknown target_id '{tid}' in current layout_rects"
                    )))
                })?;
            return Ok((rect.x + rect.width * 0.5, rect.y + rect.height * 0.5));
        }
        if !x.is_finite() || !y.is_finite() {
            return Err(RenderError::Ctl(CtlError::InvalidParams(
                "pointer coordinates must be finite".into(),
            )));
        }
        Ok((x, y))
    }
}

/// Headless `owo-mux` host wiring [`MuxRenderTarget`] and injectable [`Clock`] for `mux.capture`.
pub struct HeadlessMuxHost<T: MuxRenderTarget, C: Clock> {
    target: T,
    clock: C,
    skin: String,
    chrome_style: ChromeStyle,
    owo_home: Option<PathBuf>,
    capture_seq: u64,
}

impl<C: Clock> HeadlessMuxHost<MetalSceneRenderer, C> {
    /// Creates a [`HeadlessMuxHost`] backed by the live Apple Silicon [`MetalSceneRenderer`]
    /// offscreen `MTLTexture` path (same 4-pipeline MSL shaders as `--window`).
    pub fn new_metal(clock: C) -> Result<Self, RenderError> {
        Ok(Self::new(MetalSceneRenderer::new()?, clock))
    }
}

impl<C: Clock> HeadlessMuxHost<SceneRasterTarget, C> {
    /// Creates a [`HeadlessMuxHost`] backed by the CPU [`SceneRasterTarget`] fallback and
    /// visual-parity reference renderer.
    pub fn new_raster(clock: C) -> Result<Self, RenderError> {
        Ok(Self::new(SceneRasterTarget::new()?, clock))
    }
}

impl<T: MuxRenderTarget, C: Clock> HeadlessMuxHost<T, C> {
    /// Creates a new minimal [`HeadlessMuxHost`] (`clean-studio`).
    #[must_use]
    pub fn new(target: T, clock: C) -> Self {
        Self {
            target,
            clock,
            skin: DEFAULT_BORING_SKIN.to_owned(),
            chrome_style: ChromeStyle::Minimal,
            owo_home: None,
            capture_seq: 0,
        }
    }

    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.owo_home = Some(root);
        self
    }

    /// Configures display skin and effective [`ChromeStyle`].
    pub fn set_display(&mut self, skin: impl Into<String>, chrome_style: ChromeStyle) {
        self.chrome_style = chrome_style;
        let requested_skin = skin.into();
        self.skin = if requested_skin.is_empty() {
            DEFAULT_BORING_SKIN.to_owned()
        } else {
            requested_skin
        };
    }

    #[must_use]
    pub const fn chrome_style(&self) -> ChromeStyle {
        self.chrome_style
    }

    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    #[must_use]
    pub const fn target(&self) -> &T {
        &self.target
    }

    pub fn target_mut(&mut self) -> &mut T {
        &mut self.target
    }

    /// Executes `mux.capture` for an externally constructed [`RenderScene`] and [`LayoutRect`]s.
    pub fn capture_scene(
        &mut self,
        req: &CaptureRequest,
        scene: &RenderScene,
        layout_rects: &[LayoutRect],
    ) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        validate_mux_surface(req.surface.as_deref())?;
        // Validate explicit external `--out` BEFORE GPU rendering or staging so unsafe paths fail fast.
        if let Some(ref explicit) = req.out_path {
            let _ = validate_capture_out_path(explicit).map_err(map_capture_err)?;
        }
        let owo_home = resolve_owo_home(self.owo_home.as_deref())?;
        self.render_and_write_capture(req, scene, layout_rects, &owo_home)
    }

    /// Renders `scene` through the host's [`MuxRenderTarget`] and encodes RGBA8 PNG bytes in memory.
    pub fn capture_png(&mut self, scene: &RenderScene) -> Result<Vec<u8>, RenderError> {
        let frame = self.target.render_frame(scene)?;
        encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)
    }

    fn render_and_write_capture(
        &mut self,
        req: &CaptureRequest,
        scene: &RenderScene,
        canonical_rects: &[LayoutRect],
        owo_home: &Path,
    ) -> Result<CaptureResult, RenderError> {
        let frame = self.target.render_frame(scene)?;
        let png_bytes = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;

        self.capture_seq = self.capture_seq.saturating_add(1);
        let seq = self.capture_seq;

        // Pre-validate DTO metadata BEFORE staging/writing so invalid fields never touch disk.
        let provisional_path = req.out_path.clone().unwrap_or_else(|| {
            owo_home
                .join("global")
                .join("captures")
                .join(format!(
                    "mux-{}-{}-{seq}.png",
                    self.clock.now_ms(),
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned()
        });
        let placeholder_sha = "0".repeat(64);
        let mut artifact = ArtifactRef {
            artifact_id: format!("mux-capture-{}-{seq}", scene.frame_time_ms),
            path: provisional_path.clone(),
            mime_type: "image/png".to_owned(),
            byte_len: u64::try_from(png_bytes.len()).unwrap_or(u64::MAX),
            sha256: placeholder_sha.clone(),
            expires_at_unix_ms: None,
            host_id: req.host_id.clone(),
            kind: Some(ArtifactKind::Screenshot),
            extra: serde_json::Map::new(),
        };

        let mut extra = serde_json::Map::new();
        extra.insert(
            "renderer".to_owned(),
            serde_json::Value::String(self.target.backend_name().to_owned()),
        );
        let mut result = CaptureResult {
            png_path: provisional_path,
            width: frame.width,
            height: frame.height,
            scale: frame.scale,
            sha256: placeholder_sha,
            skin: scene.skin.clone(),
            display_mode: chrome_style_wire_display_mode(scene.chrome_style).to_owned(),
            chrome_style: Some(
                match scene.chrome_style {
                    ChromeStyle::Minimal => "minimal",
                    ChromeStyle::Pixel => "pixel",
                }
                .to_owned(),
            ),
            slot_mode: Some(scene.slot_mode.as_str().to_owned()),
            color_scheme: scene.color_scheme.clone(),
            render_ms: frame.render_ms,
            layout_rects: if req.include_layout_rects {
                Some(canonical_rects.to_vec())
            } else {
                None
            },
            artifact: Some(artifact.clone()),
            extra,
        };
        result.validate()?;

        let (final_path, validated) = stage_validate_and_promote_png(
            owo_home,
            "mux",
            &png_bytes,
            req.out_path.as_deref(),
            CAPTURE_MAX_PNG_DIM,
        )
        .map_err(map_capture_err)?;
        // Guard default staged files until final CaptureResult validation succeeds so no orphan leaks.
        let mut cleanup_guard = req
            .out_path
            .is_none()
            .then(|| StagedCaptureGuard::new(final_path.clone()));

        let png_path = final_path
            .to_str()
            .ok_or_else(|| RenderError::PathRejected("capture path must be valid UTF-8".into()))?
            .to_owned();
        artifact.path = png_path.clone();
        artifact.sha256 = validated.sha256.clone();
        result.png_path = png_path;
        result.sha256 = validated.sha256;
        result.artifact = Some(artifact);
        result.validate()?;
        if let Some(ref mut guard) = cleanup_guard {
            guard.disarm();
        }
        Ok(result)
    }
}

/// Popover preset for `--headless-capture --popover <auth|biome>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePopover {
    Auth,
    Biome,
}

impl CapturePopover {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auth" => Ok(Self::Auth),
            "biome" | "palette" => Ok(Self::Biome),
            other => Err(format!(
                "invalid --popover '{other}' (expected auth | biome)"
            )),
        }
    }
}

/// Modal preset for `--headless-capture --modal <palette|helper|picker|sysmon|wire|settings|buddy|ticket>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureModal {
    Palette,
    Helper,
    Picker,
    Sysmon,
    Wire,
    Settings,
    Buddy,
    BuddyHats,
    BuddyAccessories,
    Ticket,
}

impl CaptureModal {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "palette" | "command-palette" => Ok(Self::Palette),
            "helper" | "hallway" => Ok(Self::Helper),
            "picker" | "session-picker" => Ok(Self::Picker),
            "sysmon" | "monitor" => Ok(Self::Sysmon),
            "wire" | "wire-inspector" => Ok(Self::Wire),
            "settings" => Ok(Self::Settings),
            "buddy" | "buddy-picker" => Ok(Self::Buddy),
            "buddy-hats" | "hats" => Ok(Self::BuddyHats),
            "buddy-accessories" | "accessories" => Ok(Self::BuddyAccessories),
            "ticket" | "ticket-detail" => Ok(Self::Ticket),
            other => Err(format!(
                "invalid --modal '{other}' (expected palette | helper | picker | sysmon | wire | settings | buddy | ticket)"
            )),
        }
    }
}

/// Validated headless visual-regression state configuration for `--headless-capture`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadlessCaptureState {
    pub biome: Option<String>,
    pub palette: Option<String>,
    pub popover: Option<CapturePopover>,
    pub modal: Option<CaptureModal>,
    pub tab: Option<crate::right_panel::RightPanelTab>,
    pub collapse_right: bool,
}

impl HeadlessCaptureState {
    /// Validates a Fun biome ID against safe runtime pack slug rules (`[a-z0-9][a-z0-9_-]*`).
    pub fn validate_biome(raw: &str) -> Result<String, String> {
        let norm = raw.trim().to_ascii_lowercase();
        let valid = !norm.is_empty()
            && norm.len() <= 64
            && !norm.starts_with('-')
            && norm.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
            });
        if valid {
            Ok(norm)
        } else {
            Err(format!(
                "invalid --biome '{raw}' (expected lowercase pack slug [a-z0-9][a-z0-9_-]*)"
            ))
        }
    }

    /// Validates a Biome #1 color scheme / palette ID against Biome #1 (`minimal`/`classic`),
    /// its 5 canonical built-in presets from `owo-packs`, or `"custom"`.
    pub fn validate_palette(raw: &str) -> Result<String, String> {
        let norm = raw.trim().to_ascii_lowercase();
        if owo_packs::is_builtin_minimal_biome(&norm)
            || norm == owo_packs::CUSTOM_COLOR_SCHEME_ID
            || owo_packs::builtin_color_scheme_by_id(&norm).is_some()
        {
            Ok(norm)
        } else {
            let mut expected: Vec<&str> = vec![owo_packs::DEFAULT_BIOME_ID];
            expected.extend(
                owo_packs::builtin_color_schemes()
                    .iter()
                    .map(|s| s.id.as_str()),
            );
            expected.push(owo_packs::CUSTOM_COLOR_SCHEME_ID);
            Err(format!(
                "invalid --palette '{raw}' (expected one of: {})",
                expected.join(", ")
            ))
        }
    }

    /// Validates a Right Panel tab flag (`tickets | speak | artifacts`, with `files` alias).
    pub fn parse_tab(raw: &str) -> Result<crate::right_panel::RightPanelTab, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tickets" => Ok(crate::right_panel::RightPanelTab::Tickets),
            "speak" => Ok(crate::right_panel::RightPanelTab::Speak),
            "artifacts" | "files" => Ok(crate::right_panel::RightPanelTab::Files),
            other => Err(format!(
                "invalid --tab '{other}' (expected tickets | speak | artifacts)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "z")]
    unsafe extern "C" {
        fn uncompress(
            dest: *mut u8,
            dest_len: *mut c_ulong,
            source: *const u8,
            source_len: c_ulong,
        ) -> c_int;
    }

    #[test]
    fn sha256_matches_single_and_multi_block_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte NIST FIPS 180-4 2-block boundary vector.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn encode_rgba_png_roundtrips_chunks_crc_and_decompressed_pixels() -> Result<(), RenderError> {
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png = encode_rgba_png(2, 2, &pixels)?;
        assert_eq!(&png[..8], &PNG_SIGNATURE);

        let mut cursor = 8usize;
        let mut chunk_types = Vec::new();
        let mut idat_bytes = Vec::new();
        while cursor < png.len() {
            let len = u32::from_be_bytes([
                png[cursor],
                png[cursor + 1],
                png[cursor + 2],
                png[cursor + 3],
            ]) as usize;
            let ctype = &png[cursor + 4..cursor + 8];
            let data_end = cursor + 8 + len;
            let stored_crc = u32::from_be_bytes([
                png[data_end],
                png[data_end + 1],
                png[data_end + 2],
                png[data_end + 3],
            ]);
            assert_eq!(stored_crc, crc32(&png[cursor + 4..data_end]));
            if ctype == b"IDAT" {
                idat_bytes.extend_from_slice(&png[cursor + 8..data_end]);
            }
            chunk_types.push([ctype[0], ctype[1], ctype[2], ctype[3]]);
            cursor = data_end + 4;
        }
        assert_eq!(chunk_types, vec![*b"IHDR", *b"IDAT", *b"IEND"]);

        // Decompress IDAT via libz and verify filter byte 0 + exact RGBA scanlines.
        let expected_raw = vec![
            0, 255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let mut decoded = vec![0u8; expected_raw.len()];
        let mut decoded_len = c_ulong::try_from(decoded.len()).unwrap_or(0);
        let src_len = c_ulong::try_from(idat_bytes.len()).unwrap_or(0);
        // SAFETY: `decoded` and `idat_bytes` are valid buffers matching their passed lengths.
        let rc = unsafe {
            uncompress(
                decoded.as_mut_ptr(),
                &raw mut decoded_len,
                idat_bytes.as_ptr(),
                src_len,
            )
        };
        assert_eq!(rc, 0, "libz uncompress failed");
        assert_eq!(decoded_len as usize, expected_raw.len());
        assert_eq!(decoded, expected_raw);
        Ok(())
    }

    #[test]
    fn encode_rgba_png_parallel_roundtrips_pixel_exact_and_beats_single_thread()
    -> Result<(), RenderError> {
        // Odd height exercises non-divisible row stripes across workers.
        let (odd_w, odd_h) = (512u32, 257u32);
        let mut odd_rgba = vec![0u8; (odd_w as usize) * (odd_h as usize) * 4];
        for (i, byte) in odd_rgba.iter_mut().enumerate() {
            *byte = ((i.wrapping_mul(31).wrapping_add(7)) & 0xFF) as u8;
        }
        let odd_png = encode_rgba_png(odd_w, odd_h, &odd_rgba)?;
        let decoded_odd = owo_packs::decode_png_rgba(&odd_png)
            .map_err(|e| RenderError::PngEncoding(e.to_string()))?;
        assert_eq!((decoded_odd.width, decoded_odd.height), (odd_w, odd_h));
        assert_eq!(decoded_odd.rgba, odd_rgba);

        // Realistic 2880x1800 UI frame: verify pixel-exact roundtrip and speedup over single-thread.
        let (w, h) = (2880usize, 1800usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            let row_off = y * w * 4;
            for x in 0..w {
                let idx = row_off + x * 4;
                if x > 300 && x < 2200 && y > 80 && y < 1700 && (y % 28 < 14) && (x % 14 < 8) {
                    let v = ((x * 7 + y * 13) & 0xFF) as u8;
                    rgba[idx] = v;
                    rgba[idx + 1] = v.wrapping_add(30);
                    rgba[idx + 2] = 220;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 24;
                    rgba[idx + 1] = 28;
                    rgba[idx + 2] = 36;
                    rgba[idx + 3] = 255;
                }
            }
        }

        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(PARALLEL_PNG_MAX_WORKERS);

        let t_single = std::time::Instant::now();
        let single_zlib = compress_scanlines_single(w * 4, h, &rgba)?;
        let single_ms = t_single.elapsed().as_secs_f64() * 1000.0;

        let t_par = std::time::Instant::now();
        let par_zlib = compress_scanlines_parallel(w * 4, h, &rgba, workers.max(2))?;
        let par_ms = t_par.elapsed().as_secs_f64() * 1000.0;

        let par_png = encode_rgba_png(w as u32, h as u32, &rgba)?;
        let decoded = owo_packs::decode_png_rgba_bounded(&par_png, w * h * 4)
            .map_err(|e| RenderError::PngEncoding(e.to_string()))?;
        assert_eq!((decoded.width as usize, decoded.height as usize), (w, h));
        assert_eq!(decoded.rgba, rgba);
        assert!(
            !single_zlib.is_empty() && !par_zlib.is_empty() && par_png.len() < rgba.len() / 10,
            "expected >10x PNG compression on UI frame (got {} bytes)",
            par_png.len()
        );
        if workers >= 4 {
            assert!(
                par_ms < single_ms,
                "expected parallel deflate ({par_ms:.2}ms, {workers} workers) to beat single-thread ({single_ms:.2}ms)"
            );
        }
        Ok(())
    }

    #[test]
    fn resolve_target_point_resolves_rect_center_and_rejects_unknown_or_non_finite()
    -> Result<(), RenderError> {
        let rects = vec![LayoutRect {
            id: "auth_pill".into(),
            x: 120.0,
            y: 7.0,
            width: 132.0,
            height: 26.0,
            kind: Some("auth_pill".into()),
            extra: serde_json::Map::new(),
        }];
        assert_eq!(
            InputInjector::resolve_target_point(&rects, 0.0, 0.0, Some("auth_pill"))?,
            (186.0, 20.0)
        );
        assert_eq!(
            InputInjector::resolve_target_point(&rects, 42.0, 84.0, None)?,
            (42.0, 84.0)
        );
        assert!(InputInjector::resolve_target_point(&rects, 0.0, 0.0, Some("missing")).is_err());
        assert!(InputInjector::resolve_target_point(&rects, f64::NAN, 0.0, None).is_err());
        Ok(())
    }
}
