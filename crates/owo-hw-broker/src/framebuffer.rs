//! Software `600x450` RGB565 framebuffer rasterizer, burn-in pixel shift, and dirfd-pinned
//! atomic `0600` PNG capture writer (`CHARTER.md` §§6, 9).

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use owo_ctl::{
    ArtifactKind, ArtifactRef, CaptureRequest, CaptureResult, DrawCmd, validate_artifact_path,
};

use crate::cobs::PsramAssetCache;
use crate::error::HwError;
use crate::hash::{encode_rgba_png, rgb565_to_rgba8, sha256_hex};
use crate::sim_window::SimWindowLayout;

/// Canonical `OwO Terminal` AMOLED logical/physical width in pixels.
pub const DISPLAY_WIDTH: u32 = 600;

/// Canonical `OwO Terminal` AMOLED logical/physical height in pixels.
pub const DISPLAY_HEIGHT: u32 = 450;

/// Maximum pixel dimension allowed for scaled capture readback.
pub const MAX_CAPTURE_DIM: u32 = 4_096;

/// Maximum text scale factor permitted in `DrawCmd::DrawText` (prevents CPU DoS).
pub const MAX_DRAW_TEXT_SCALE: u8 = 16;

/// Burn-in pixel shift cadence on idle (`60 s`, ±2 px cycle).
pub const BURN_IN_SHIFT_PERIOD_MS: u64 = 60_000;

/// Deterministic 8-step ±2 px burn-in offsets matching `spec/hardware-wire/wire.json`.
pub const BURN_IN_OFFSETS: [(i16, i16); 8] = [
    (0, 0),
    (1, 0),
    (2, 0),
    (2, 1),
    (0, 2),
    (-2, 1),
    (-2, 0),
    (-1, -1),
];

/// Software `600x450` RGB565 framebuffer shared identically by headless CI and live simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgb565Framebuffer {
    width: u32,
    height: u32,
    pixels: Vec<u16>,
    brightness: u8,
    burn_in_offset: (i16, i16),
}

impl Default for Rgb565Framebuffer {
    fn default() -> Self {
        Self::new(DISPLAY_WIDTH, DISPLAY_HEIGHT)
    }
}

impl Rgb565Framebuffer {
    /// Creates a cleared (black) RGB565 framebuffer with `width x height` dimensions.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            pixels: vec![0u16; len],
            brightness: 255,
            burn_in_offset: (0, 0),
        }
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn burn_in_offset(&self) -> (i16, i16) {
        self.burn_in_offset
    }

    /// Updates the deterministic ±2px/60s idle burn-in shift offset from monotonic uptime.
    pub fn update_burn_in_shift(&mut self, idle_ms: u64) {
        let step = ((idle_ms / BURN_IN_SHIFT_PERIOD_MS) as usize) % BURN_IN_OFFSETS.len();
        self.burn_in_offset = BURN_IN_OFFSETS[step];
    }

    /// Reads the RGB565 pixel at `(x, y)`, returning `None` if out of bounds.
    #[must_use]
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<u16> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?;
        self.pixels.get(idx).copied()
    }

    /// Writes a single RGB565 pixel if `(x, y)` lies inside the framebuffer bounds.
    #[inline]
    pub fn set_pixel(&mut self, x: i32, y: i32, color: u16) {
        if x < 0 || y < 0 {
            return;
        }
        let ux = x as u32;
        let uy = y as u32;
        if ux >= self.width || uy >= self.height {
            return;
        }
        let idx = (uy as usize) * (self.width as usize) + (ux as usize);
        if let Some(slot) = self.pixels.get_mut(idx) {
            *slot = color;
        }
    }

    /// Fills the entire framebuffer with `color_rgb565`.
    pub fn clear(&mut self, color_rgb565: u16) {
        self.pixels.fill(color_rgb565);
    }

    /// Pre-validates a batch of [`DrawCmd`]s (scale bounds and `BlitAsset` cache hits) so
    /// [`Self::apply_cmds`] never leaves a partially mutated framebuffer on error.
    pub fn validate_cmds(cmds: &[DrawCmd], assets: &PsramAssetCache) -> Result<(), HwError> {
        for cmd in cmds {
            cmd.validate()?;
            match cmd {
                DrawCmd::BlitAsset { asset_blake3, .. } => {
                    if !assets.contains(asset_blake3) {
                        return Err(HwError::NotFound(format!(
                            "PSRAM asset '{asset_blake3}' is not cached; upload via hw.asset_upload first"
                        )));
                    }
                }
                DrawCmd::DrawText { scale: Some(s), .. } if *s > MAX_DRAW_TEXT_SCALE => {
                    return Err(HwError::InvalidParams(format!(
                        "draw_text scale {s} exceeds maximum {MAX_DRAW_TEXT_SCALE}"
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Atomically validates and executes `cmds` against this framebuffer, refreshing PSRAM
    /// LRU recency for every blitted asset.
    pub fn apply_cmds(
        &mut self,
        cmds: &[DrawCmd],
        assets: &mut PsramAssetCache,
    ) -> Result<(), HwError> {
        Self::validate_cmds(cmds, assets)?;
        for cmd in cmds {
            match cmd {
                DrawCmd::Clear { color_rgb565 } => {
                    self.clear(*color_rgb565);
                }
                DrawCmd::FillRect {
                    x,
                    y,
                    width,
                    height,
                    color_rgb565,
                } => {
                    self.fill_rect(*x, *y, *width, *height, *color_rgb565);
                }
                DrawCmd::DrawRect {
                    x,
                    y,
                    width,
                    height,
                    color_rgb565,
                    stroke_px,
                } => {
                    self.draw_rect(*x, *y, *width, *height, *color_rgb565, *stroke_px);
                }
                DrawCmd::BlitAsset {
                    asset_blake3,
                    x,
                    y,
                    src_x,
                    src_y,
                    width,
                    height,
                } => {
                    let asset = assets.get_touch(asset_blake3).ok_or_else(|| {
                        HwError::NotFound(format!("PSRAM asset '{asset_blake3}' not cached"))
                    })?;
                    let sx = usize::from(src_x.unwrap_or(0));
                    let sy = usize::from(src_y.unwrap_or(0));
                    let aw = usize::from(asset.width);
                    let ah = usize::from(asset.height);
                    let copy_w = usize::from(width.unwrap_or(asset.width))
                        .min(aw.saturating_sub(sx));
                    let copy_h = usize::from(height.unwrap_or(asset.height))
                        .min(ah.saturating_sub(sy));
                    let base_x = i32::from(*x);
                    let base_y = i32::from(*y);
                    for row in 0..copy_h {
                        let src_row = (sy + row).saturating_mul(aw);
                        for col in 0..copy_w {
                            if let Some(&px) = asset.pixels_rgb565.get(src_row + sx + col) {
                                self.set_pixel(base_x + col as i32, base_y + row as i32, px);
                            }
                        }
                    }
                }
                DrawCmd::DrawText {
                    x,
                    y,
                    text,
                    color_rgb565,
                    scale,
                } => {
                    self.draw_text(*x, *y, text, *color_rgb565, scale.unwrap_or(1));
                }
                DrawCmd::SetBrightness { level } => {
                    self.brightness = *level;
                }
                DrawCmd::Present => {}
                other => {
                    return Err(HwError::InvalidParams(format!(
                        "unsupported DrawCmd variant: {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn fill_rect(&mut self, x: i16, y: i16, width: u16, height: u16, color: u16) {
        if width == 0 || height == 0 {
            return;
        }
        let x0 = i32::from(x).max(0);
        let y0 = i32::from(y).max(0);
        let x1 = (i32::from(x) + i32::from(width)).min(self.width as i32);
        let y1 = (i32::from(y) + i32::from(height)).min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for py in y0..y1 {
            let row_start = (py as usize) * (self.width as usize);
            let start = row_start + (x0 as usize);
            let end = row_start + (x1 as usize);
            if let Some(slice) = self.pixels.get_mut(start..end) {
                slice.fill(color);
            }
        }
    }

    fn draw_rect(&mut self, x: i16, y: i16, width: u16, height: u16, color: u16, stroke_px: u8) {
        if width == 0 || height == 0 || stroke_px == 0 {
            return;
        }
        let s = u16::from(stroke_px).min(width).min(height);
        self.fill_rect(x, y, width, s, color);
        let bottom_y = i32::from(y) + i32::from(height) - i32::from(s);
        if let Ok(by) = i16::try_from(bottom_y) {
            self.fill_rect(x, by, width, s, color);
        }
        self.fill_rect(x, y, s, height, color);
        let right_x = i32::from(x) + i32::from(width) - i32::from(s);
        if let Ok(rx) = i16::try_from(right_x) {
            self.fill_rect(rx, y, s, height, color);
        }
    }

    fn draw_text(&mut self, x: i16, y: i16, text: &str, color: u16, scale: u8) {
        let s = i32::from(scale.clamp(1, MAX_DRAW_TEXT_SCALE));
        let mut cursor_x = i32::from(x);
        let mut cursor_y = i32::from(y);
        let start_x = cursor_x;

        for ch in text.chars() {
            if ch == '\n' {
                cursor_x = start_x;
                cursor_y += 9 * s;
                continue;
            }
            let glyph = bitmap_glyph_5x7(ch);
            for (row_idx, &row_bits) in glyph.iter().enumerate() {
                for col_idx in 0..5 {
                    if (row_bits & (1 << (4 - col_idx))) != 0 {
                        let px = cursor_x + col_idx * s;
                        let py = cursor_y + (row_idx as i32) * s;
                        for dy in 0..s {
                            for dx in 0..s {
                                self.set_pixel(px + dx, py + dy, color);
                            }
                        }
                    }
                }
            }
            cursor_x += 6 * s;
        }
    }

    /// Converts the RGB565 framebuffer into RGBA8 (`width * height * 4` bytes) in place inside
    /// `rgba`, applying brightness modulation and burn-in pixel offset without re-allocating.
    pub fn write_rgba8_into(&self, rgba: &mut Vec<u8>) {
        let w = self.width as usize;
        let h = self.height as usize;
        let byte_len = w.saturating_mul(h).saturating_mul(4);
        let (dx, dy) = self.burn_in_offset;
        let br = u16::from(self.brightness);

        if dx == 0 && dy == 0 && br == 255 {
            rgba.resize(byte_len, 0);
            let (chunks, _) = rgba.as_chunks_mut::<4>();
            for (&px, dst) in self.pixels.iter().zip(chunks) {
                *dst = rgb565_to_rgba8(px);
            }
            return;
        }

        rgba.clear();
        rgba.resize(byte_len, 0);
        for y in 0..h {
            let src_y = (y as i32) - i32::from(dy);
            if src_y < 0 || src_y >= h as i32 {
                for x in 0..w {
                    let dst = (y * w + x) * 4;
                    rgba[dst + 3] = 255;
                }
                continue;
            }
            let src_row = (src_y as usize) * w;
            for x in 0..w {
                let dst = (y * w + x) * 4;
                let src_x = (x as i32) - i32::from(dx);
                if src_x < 0 || src_x >= w as i32 {
                    rgba[dst + 3] = 255;
                    continue;
                }
                let px = self.pixels[src_row + (src_x as usize)];
                let mut c = rgb565_to_rgba8(px);
                if br < 255 {
                    c[0] = ((u16::from(c[0]) * br) / 255) as u8;
                    c[1] = ((u16::from(c[1]) * br) / 255) as u8;
                    c[2] = ((u16::from(c[2]) * br) / 255) as u8;
                }
                rgba[dst..dst + 4].copy_from_slice(&c);
            }
        }
    }

    /// Converts the RGB565 framebuffer into RGBA8 (`width * height * 4` bytes), applying
    /// brightness modulation and burn-in pixel offset.
    #[must_use]
    pub fn to_rgba8(&self) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(
            (self.width as usize)
                .saturating_mul(self.height as usize)
                .saturating_mul(4),
        );
        self.write_rgba8_into(&mut rgba);
        rgba
    }

    /// Converts the framebuffer to RGBA8 resized via nearest-neighbor if requested dimensions
    /// differ from native `600x450`.
    pub fn to_scaled_rgba8(&self, out_width: u32, out_height: u32) -> Result<Vec<u8>, HwError> {
        if self.width == 0 || self.height == 0 {
            return Err(HwError::InvalidParams(
                "source framebuffer has zero dimensions".into(),
            ));
        }
        if out_width == 0
            || out_height == 0
            || out_width > MAX_CAPTURE_DIM
            || out_height > MAX_CAPTURE_DIM
        {
            return Err(HwError::InvalidParams(format!(
                "capture dimensions {out_width}x{out_height} outside 1..={MAX_CAPTURE_DIM}"
            )));
        }
        let native = self.to_rgba8();
        if out_width == self.width && out_height == self.height {
            return Ok(native);
        }
        let out_len = (out_width as usize)
            .checked_mul(out_height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| HwError::PngEncoding("scaled capture buffer overflow".into()))?;
        let mut out = vec![0u8; out_len];
        for y in 0..out_height {
            let sy = ((u64::from(y) * u64::from(self.height)) / u64::from(out_height)) as usize;
            for x in 0..out_width {
                let sx = ((u64::from(x) * u64::from(self.width)) / u64::from(out_width)) as usize;
                let src_idx = (sy * (self.width as usize) + sx) * 4;
                let dst_idx = ((y as usize) * (out_width as usize) + (x as usize)) * 4;
                out[dst_idx..dst_idx + 4].copy_from_slice(&native[src_idx..src_idx + 4]);
            }
        }
        Ok(out)
    }

    /// Renders an atomic `0600` PNG capture into `<owo_home>/global/captures/` (or a validated
    /// `.png` caller path) and returns a validated [`CaptureResult`] whose `layout_rects` match
    /// [`SimWindowLayout::canonical`] 1:1.
    pub fn capture_png(
        &self,
        req: &CaptureRequest,
        owo_home: &Path,
        capture_seq: u64,
    ) -> Result<CaptureResult, HwError> {
        req.validate()?;
        if let Some(ref surf) = req.surface {
            if surf != "hw" {
                return Err(HwError::InvalidParams(format!(
                    "owo-hw-broker only serves surface 'hw', got '{surf}'"
                )));
            }
        }
        let started = Instant::now();
        let scale = req.scale.unwrap_or(1.0);
        let logical_w = req.width.unwrap_or(self.width);
        let logical_h = req.height.unwrap_or(self.height);
        let phys_w_f = (f64::from(logical_w) * scale).round();
        let phys_h_f = (f64::from(logical_h) * scale).round();
        if !phys_w_f.is_finite()
            || !phys_h_f.is_finite()
            || phys_w_f < 1.0
            || phys_h_f < 1.0
            || phys_w_f > f64::from(MAX_CAPTURE_DIM)
            || phys_h_f > f64::from(MAX_CAPTURE_DIM)
        {
            return Err(HwError::InvalidParams(format!(
                "scaled capture dimensions {logical_w}x{logical_h}@{scale}x outside 1..={MAX_CAPTURE_DIM}"
            )));
        }
        let phys_w = phys_w_f as u32;
        let phys_h = phys_h_f as u32;

        let rgba = self.to_scaled_rgba8(phys_w, phys_h)?;
        let png_bytes = encode_rgba_png(phys_w, phys_h, &rgba)?;
        let sha256 = sha256_hex(&png_bytes);

        let dest_path = match req.out_path.as_deref() {
            Some(explicit) => {
                if !explicit.ends_with(".png") {
                    return Err(HwError::PathRejected(
                        "capture out_path must end with '.png'".into(),
                    ));
                }
                PathBuf::from(explicit)
            }
            None => {
                let captures_dir = ensure_captures_dir(owo_home)?;
                captures_dir.join(format!("hw-capture-{capture_seq:06}.png"))
            }
        };
        write_atomic_0600(&dest_path, &png_bytes, capture_seq)?;

        let png_path = dest_path
            .to_str()
            .ok_or_else(|| HwError::PathRejected("capture path must be valid UTF-8".into()))?
            .to_owned();
        let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let layout_rects = if req.include_layout_rects {
            Some(SimWindowLayout::canonical().all_rects())
        } else {
            None
        };

        let artifact = ArtifactRef {
            artifact_id: format!("art_hw_capture_{capture_seq:06}"),
            path: png_path.clone(),
            mime_type: "image/png".to_owned(),
            byte_len: png_bytes.len() as u64,
            sha256: sha256.clone(),
            expires_at_unix_ms: None,
            host_id: req.host_id.clone(),
            kind: Some(ArtifactKind::Screenshot),
            extra: serde_json::Map::new(),
        };

        let result = CaptureResult {
            png_path,
            width: phys_w,
            height: phys_h,
            scale,
            sha256,
            // Strictly biome-blind and buddy-blind: reports only neutral hardware pixel format.
            skin: "hardware-rgb565".to_owned(),
            display_mode: "hardware".to_owned(),
            chrome_style: None,
            slot_mode: None,
            color_scheme: None,
            render_ms,
            layout_rects,
            artifact: Some(artifact),
            extra: serde_json::Map::new(),
        };
        result.validate()?;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Dirfd-pinned component-by-component `O_NOFOLLOW` atomic `0600` capture writer
// ---------------------------------------------------------------------------

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]))
}

/// Normalizes macOS top-level `/tmp` and `/var` system links into `/private/tmp` and
/// `/private/var` before component-by-component `O_NOFOLLOW` directory walking, while
/// rejecting `.`/`..` and non-absolute paths.
fn normalize_abs_no_dot_segments(path: &Path) -> Result<Vec<CString>, HwError> {
    let clean = strip_trailing_slashes(path);
    if !clean.is_absolute() {
        return Err(HwError::PathRejected(format!(
            "path '{}' must be absolute",
            path.display()
        )));
    }
    let mut segs: Vec<Vec<u8>> = Vec::new();
    for comp in clean.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(s) => segs.push(s.as_bytes().to_vec()),
            Component::CurDir | Component::ParentDir => {
                return Err(HwError::PathRejected(format!(
                    "path '{}' must not contain '.' or '..' segments",
                    path.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(HwError::PathRejected(format!(
                    "unsupported path prefix in '{}'",
                    path.display()
                )));
            }
        }
    }

    #[cfg(target_os = "macos")]
    if let Some(first) = segs.first() {
        if first.as_slice() == b"tmp" || first.as_slice() == b"var" {
            let sys_root = if first.as_slice() == b"tmp" {
                Path::new("/tmp")
            } else {
                Path::new("/var")
            };
            if fs::symlink_metadata(sys_root)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                segs.insert(0, b"private".to_vec());
            }
        }
    }

    let mut out = Vec::with_capacity(segs.len());
    for seg in segs {
        let cstr = CString::new(seg)
            .map_err(|_| HwError::PathRejected("path segment contains NUL byte".into()))?;
        out.push(cstr);
    }
    Ok(out)
}

/// Walks every directory component from `/` using `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
/// so no intermediate or terminal symlink can ever be traversed (zero TOCTOU).
fn open_dir_walk_nofollow(path: &Path, create_missing: bool) -> Result<OwnedFd, HwError> {
    let segs = normalize_abs_no_dot_segments(path)?;
    // SAFETY: Opening `"/"` read-only with `O_DIRECTORY | O_CLOEXEC`.
    let root_fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(HwError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `root_fd >= 0` is newly opened.
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };

    for seg in &segs {
        if create_missing {
            // SAFETY: Creates missing directory segment inside pinned `cur` FD with mode `0700`.
            let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), seg.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(HwError::Io(err));
                }
            }
        }
        // SAFETY: Opens next component strictly without following symlinks.
        let next_fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ELOOP)
                || err.raw_os_error() == Some(libc::ENOTDIR)
            {
                return Err(HwError::PathRejected(format!(
                    "path component '{}' in '{}' is a symlink or not a directory",
                    seg.to_string_lossy(),
                    path.display()
                )));
            }
            return Err(HwError::Io(err));
        }
        // SAFETY: `next_fd >= 0` is newly opened and replaces `cur`.
        cur = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }
    Ok(cur)
}

fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, HwError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(HwError::Io(io::Error::last_os_error()));
    }
    Ok(st)
}

/// Resolves `$OWO_HOME` (`explicit` > `OWO_HOME` env > `$HOME/.owo`).
pub fn resolve_owo_home(explicit: Option<&Path>) -> Result<PathBuf, HwError> {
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
        return Err(HwError::PathRejected(
            "owo_home must be an absolute path".into(),
        ));
    }
    Ok(clean)
}

fn default_home_owo() -> Result<PathBuf, HwError> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            HwError::PathRejected("neither OWO_HOME nor HOME is set in environment".into())
        })?;
    let home_path = strip_trailing_slashes(&PathBuf::from(home));
    if !home_path.is_absolute() {
        return Err(HwError::PathRejected("HOME must be an absolute path".into()));
    }
    Ok(home_path.join(".owo"))
}

fn ensure_private_dir(path: &Path) -> Result<(), HwError> {
    let dir_fd = open_dir_walk_nofollow(path, true)?;
    let st = fstat_fd(&dir_fd)?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(HwError::PathRejected(format!(
            "path '{}' is not a directory",
            path.display()
        )));
    }
    // SAFETY: `geteuid` is infallible.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(HwError::PathRejected(format!(
            "directory '{}' is owned by uid {}, expected {euid}",
            path.display(),
            st.st_uid
        )));
    }
    if (st.st_mode & 0o777) != 0o700 {
        // SAFETY: `dir_fd` is a pinned `O_NOFOLLOW` directory FD.
        if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Ensures `<owo_home>/global/captures/` exists with mode `0700` and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, HwError> {
    let root = strip_trailing_slashes(owo_home);
    ensure_private_dir(&root)?;
    let global_dir = root.join("global");
    ensure_private_dir(&global_dir)?;
    let captures_dir = global_dir.join("captures");
    ensure_private_dir(&captures_dir)?;
    Ok(captures_dir)
}

fn check_dest_missing_or_regular_file(dir_fd: &OwnedFd, dest_name: &CString) -> Result<(), HwError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open and `dest_name` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            dest_name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let kind = st.st_mode & libc::S_IFMT;
        if kind != libc::S_IFREG {
            return Err(HwError::PathRejected(
                "capture destination must not be a symlink, directory, or special file".into(),
            ));
        }
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    Err(HwError::Io(err))
}

/// Writes `bytes` atomically to `dest` with mode `0600` via component-by-component dirfd
/// walk (`O_NOFOLLOW`) -> `openat(O_CREAT|O_EXCL|O_NOFOLLOW|O_CLOEXEC)` -> `fchmod(0600)` ->
/// `fsync` -> `renameat` -> `fsync(dir_fd)`.
pub fn write_atomic_0600(dest: &Path, bytes: &[u8], temp_seq: u64) -> Result<(), HwError> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| HwError::PathRejected("capture path must be valid UTF-8".into()))?;
    validate_artifact_path(dest_str)?;
    if dest_str.split('/').any(|seg| seg == ".") {
        return Err(HwError::PathRejected(format!(
            "capture path '{dest_str}' must not contain '.' segments"
        )));
    }

    let parent = dest.parent().ok_or_else(|| {
        HwError::PathRejected("capture path must have a parent directory".into())
    })?;
    let file_name = dest
        .file_name()
        .ok_or_else(|| HwError::PathRejected("capture path must include a file name".into()))?;
    let dest_cstr = CString::new(file_name.as_bytes())
        .map_err(|_| HwError::PathRejected("capture file name contains NUL byte".into()))?;

    let dir_fd = open_dir_walk_nofollow(parent, false)?;
    check_dest_missing_or_regular_file(&dir_fd, &dest_cstr)?;

    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_cstr, mut file) = loop {
        let tmp_name = format!(".owo-hw-capture-{pid}-{temp_seq}-{attempt}.tmp");
        let tmp_cstr = CString::new(tmp_name)
            .map_err(|_| HwError::PathRejected("invalid temp file name".into()))?;
        // SAFETY: Creates an exclusive `0600` temp file inside pinned `dir_fd`.
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: `fd >= 0` is newly opened and exclusively owned by `File`.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            break (tmp_cstr, File::from(owned));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists && attempt < 16 {
            attempt += 1;
            continue;
        }
        return Err(HwError::Io(err));
    };

    let commit_res = (|| -> Result<(), HwError> {
        file.write_all(bytes)?;
        // SAFETY: `file` holds a valid open FD.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        file.sync_all()?;
        drop(file);

        check_dest_missing_or_regular_file(&dir_fd, &dest_cstr)?;
        // SAFETY: Atomic rename inside pinned `dir_fd`.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                tmp_cstr.as_ptr(),
                dir_fd.as_raw_fd(),
                dest_cstr.as_ptr(),
            )
        } != 0
        {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        // Best-effort directory fsync for rename durability.
        // SAFETY: `dir_fd` is an open directory descriptor.
        let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
        Ok(())
    })();

    if commit_res.is_err() {
        // SAFETY: Best-effort cleanup of the exclusive temp file inside pinned `dir_fd`.
        let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), tmp_cstr.as_ptr(), 0) };
    }
    commit_res
}

// ---------------------------------------------------------------------------
// Compact 5x7 ASCII pixel bitmap font (zero external font dependencies)
// ---------------------------------------------------------------------------

const fn bitmap_glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        '<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        '>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        ' ' => [0b00000; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_rgba_handles_2x_and_rejects_zero_dimensions() -> Result<(), HwError> {
        let zero = Rgb565Framebuffer::new(0, 0);
        assert!(zero.to_scaled_rgba8(10, 10).is_err());

        let mut fb = Rgb565Framebuffer::new(2, 2);
        fb.set_pixel(0, 0, crate::hash::rgb8_to_rgb565(255, 0, 0));
        let scaled = fb.to_scaled_rgba8(4, 4)?;
        assert_eq!(scaled.len(), 4 * 4 * 4);
        assert_eq!(&scaled[0..4], &[255, 0, 0, 255]);
        assert_eq!(&scaled[4..8], &[255, 0, 0, 255]);
        Ok(())
    }

    #[test]
    fn draw_text_rejects_excessive_scale_to_prevent_cpu_dos() {
        let mut fb = Rgb565Framebuffer::default();
        let mut cache = PsramAssetCache::default();
        let res = fb.apply_cmds(
            &[DrawCmd::DrawText {
                x: 0,
                y: 0,
                text: "A".to_owned(),
                color_rgb565: 0xFFFF,
                scale: Some(MAX_DRAW_TEXT_SCALE + 1),
            }],
            &mut cache,
        );
        assert!(res.is_err());
    }
}
