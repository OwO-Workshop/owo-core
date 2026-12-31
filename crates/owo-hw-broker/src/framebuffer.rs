//! Software `600x450` RGB565 framebuffer rasterizer, burn-in pixel shift, and hardened
//! atomic `0600` PNG capture writer delegating to [`owo_ctl::capture`] and
//! [`owo_ctl::sqlite_fs`] (`CHARTER.md` §§6, 9).

use std::path::{Path, PathBuf};
use std::time::Instant;

use owo_ctl::{
    ArtifactKind, ArtifactRef, CaptureError, CaptureRequest, CaptureResult, DrawCmd,
    StagedCaptureGuard, stage_validate_and_promote_png, strip_trailing_slashes,
    validate_artifact_path, validate_capture_out_path, write_atomic_0600_nofollow,
};

use crate::cobs::PsramAssetCache;
use crate::error::HwError;
use crate::hash::{encode_rgba_png, rgb565_to_rgba8};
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
        if let Some(explicit) = req.out_path.as_deref() {
            let _ = validate_capture_out_path(explicit).map_err(map_capture_error)?;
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

        let (dest_path, validated) = stage_validate_and_promote_png(
            owo_home,
            "hw-capture",
            &png_bytes,
            req.out_path.as_deref(),
            MAX_CAPTURE_DIM,
        )
        .map_err(map_capture_error)?;
        let mut cleanup_guard = req
            .out_path
            .is_none()
            .then(|| StagedCaptureGuard::new(dest_path.clone()));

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
            sha256: validated.sha256.clone(),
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
            sha256: validated.sha256,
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
        if let Some(ref mut guard) = cleanup_guard {
            guard.disarm();
        }
        Ok(result)
    }
}

fn map_capture_error(err: CaptureError) -> HwError {
    match err {
        CaptureError::InvalidPath(msg)
        | CaptureError::PermissionDenied(msg)
        | CaptureError::NotFound(msg) => HwError::PathRejected(msg),
        CaptureError::InvalidPng(msg) => HwError::PngEncoding(msg),
        CaptureError::Io(io_err) => HwError::Io(io_err),
    }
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

/// Ensures `<owo_home>/global/captures/` exists with mode `0700` and zero symlinks,
/// failing closed on group/world-writable directories (`mode & 0o022 != 0`).
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, HwError> {
    owo_ctl::ensure_captures_dir(owo_home).map_err(map_capture_error)
}

/// Writes `bytes` atomically to `dest` with mode `0600` via [`owo_ctl::write_atomic_0600_nofollow`],
/// rejecting traversal, ancestor or target symlinks (outside macOS top-level `/tmp`/`/var`),
/// missing parents, group/world-writable (`0o022`) or special-bit (`0o7000`) parents, and
/// non-regular targets without mutating parent directory permissions.
pub fn write_atomic_0600(dest: &Path, bytes: &[u8], _temp_seq: u64) -> Result<(), HwError> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| HwError::PathRejected("capture path must be valid UTF-8".into()))?;
    validate_artifact_path(dest_str)?;
    if dest_str.split('/').any(|seg| seg == ".") {
        return Err(HwError::PathRejected(format!(
            "capture path '{dest_str}' must not contain '.' segments"
        )));
    }
    write_atomic_0600_nofollow(dest, bytes).map_err(map_capture_error)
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

    #[test]
    fn ensure_captures_dir_and_capture_png_fail_closed_on_group_world_writable_dirs()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("oc689-hw-cap-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;

        for bad_mode in [0o775_u32, 0o777_u32] {
            let home = base.join(format!("home-{bad_mode:o}"));
            let cap_dir = home.join("global/captures");
            fs::create_dir_all(&cap_dir)?;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(home.join("global"), fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&cap_dir, fs::Permissions::from_mode(bad_mode))?;

            let err = ensure_captures_dir(&home)
                .err()
                .ok_or("ensure_captures_dir must fail closed on 0o022 dir")?;
            assert!(
                matches!(err, HwError::PathRejected(ref msg) if msg.contains("chmod 0700")),
                "expected PathRejected with chmod 0700 guidance on {bad_mode:04o}, got {err:?}"
            );
            let after_ensure = fs::symlink_metadata(&cap_dir)?.permissions().mode() & 0o777;
            assert_eq!(after_ensure, bad_mode, "fail-closed must not chmod dir");

            let fb = Rgb565Framebuffer::default();
            let cap_err = fb
                .capture_png(&CaptureRequest::default(), &home, 1)
                .err()
                .ok_or("capture_png must fail closed on 0o022 dir")?;
            assert!(
                matches!(cap_err, HwError::PathRejected(ref msg) if msg.contains("chmod 0700")),
                "expected PathRejected on {bad_mode:04o}, got {cap_err:?}"
            );
            let after_cap = fs::symlink_metadata(&cap_dir)?.permissions().mode() & 0o777;
            assert_eq!(after_cap, bad_mode, "capture_png must not chmod dir");
        }

        // Nearest valid passing neighbor: safe read-excessive 0755 auto-tightens to 0700
        // and succeeds for both ensure_captures_dir and capture_png.
        let safe_home = base.join("safe-0755");
        let safe_cap = safe_home.join("global/captures");
        fs::create_dir_all(&safe_cap)?;
        fs::set_permissions(&safe_home, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(safe_home.join("global"), fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&safe_cap, fs::Permissions::from_mode(0o755))?;

        let resolved = ensure_captures_dir(&safe_home)?;
        assert_eq!(resolved, safe_cap);
        assert_eq!(
            fs::symlink_metadata(&safe_cap)?.permissions().mode() & 0o7777,
            0o700
        );
        let fb = Rgb565Framebuffer::default();
        let captured = fb.capture_png(&CaptureRequest::default(), &safe_home, 1)?;
        assert_eq!(
            fs::symlink_metadata(&captured.png_path)?
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn write_atomic_0600_enforces_ancestor_symlinks_022_and_preserves_external_parent_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = std::env::temp_dir().join(format!("oc689-hw-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;

        for bad_mode in [0o775_u32, 0o777_u32] {
            let dir = base.join(format!("parent-{bad_mode:o}"));
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(bad_mode))?;
            let dest = dir.join("shot.png");

            let err = write_atomic_0600(&dest, b"payload", 1)
                .err()
                .ok_or("write_atomic_0600 must fail closed on 0o022 parent")?;
            assert!(
                matches!(err, HwError::PathRejected(ref msg) if msg.contains("chmod 0700")),
                "expected PathRejected with chmod 0700 guidance on {bad_mode:04o}, got {err:?}"
            );
            assert!(!dest.exists());
            let after = fs::symlink_metadata(&dir)?.permissions().mode() & 0o7777;
            assert_eq!(after, bad_mode, "fail-closed must not chmod parent dir");
        }

        // Intermediate ancestor symlink must fail closed without creating target.
        let real_anc = base.join("real-anc");
        let real_sub = real_anc.join("sub");
        fs::create_dir_all(&real_sub)?;
        fs::set_permissions(&real_sub, fs::Permissions::from_mode(0o700))?;
        let sym_anc = base.join("sym-anc");
        symlink(&real_anc, &sym_anc)?;
        let anc_dest = sym_anc.join("sub/escape.png");
        assert!(matches!(
            write_atomic_0600(&anc_dest, b"nope", 2),
            Err(HwError::PathRejected(_))
        ));
        assert!(!real_sub.join("escape.png").exists());

        // Missing parent must fail closed without creating directories.
        let missing_dir = base.join("does-not-exist");
        assert!(matches!(
            write_atomic_0600(&missing_dir.join("shot.png"), b"nope", 3),
            Err(HwError::PathRejected(_))
        ));
        assert!(!missing_dir.exists());

        // Nearest valid passing neighbor: existing 0755 external parent succeeds without chmodding parent.
        let safe_dir = base.join("parent-0755");
        fs::create_dir_all(&safe_dir)?;
        fs::set_permissions(&safe_dir, fs::Permissions::from_mode(0o755))?;
        let safe_dest = safe_dir.join("ok.png");
        write_atomic_0600(&safe_dest, b"ok", 4)?;
        assert_eq!(fs::read(&safe_dest)?, b"ok");
        assert_eq!(
            fs::symlink_metadata(&safe_dest)?.permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(
            fs::symlink_metadata(&safe_dir)?.permissions().mode() & 0o7777,
            0o755,
            "external parent directory mode must remain untouched"
        );

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
