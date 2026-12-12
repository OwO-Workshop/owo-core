//! Headless `mux.capture` and `mux.inject` seams for `owo-mux` (`CHARTER.md` §9).
//!
//! - [`HeadlessMuxHost`]: coordinates a [`MuxRenderTarget`], injectable [`Clock`],
//!   [`InputInjector`], and [`MuxSlotBridge`] to serve `mux.capture` (atomic `0600` PNG
//!   under `~/.owo/global/captures/` + structured `layout_rects`) and strictly in-process
//!   `mux.inject` batches.
//! - [`InputInjector`]: deterministic keyboard/pointer/chord/hold/drop/clock state machine
//!   routed through real `LayoutRect` hit-testing with zero OS-global `CGEvent` synthesis.

use std::ffi::{c_int, c_ulong};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::{
    ArtifactKind, ArtifactRef, CaptureRequest, CaptureResult, Clock, CtlError, InjectBatchParams,
    InjectEvent, LayoutRect, validate_artifact_path,
};

use crate::render_target::{
    BoringSlotBridge, ColorRgba, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE,
    DEFAULT_CAPTURE_WIDTH, MuxRenderTarget, MuxSlotBridge, RenderError, RenderScene, SceneQuad,
};
use crate::{DisplayMode, MonitorOverlay, resolve_display_mode};

/// Canonical double-tap timing window in milliseconds (`CHARTER.md` §9).
pub const DOUBLE_TAP_WINDOW_MS: u64 = 300;

/// Canonical hold-to-delete duration threshold in milliseconds (`CHARTER.md` §9).
pub const HOLD_DELETE_THRESHOLD_MS: u64 = 1_600;

/// Canonical Variant `#16` geometry constants (`CHARTER.md` §3.4 / `#10`).
pub const TOP_BAR_HEIGHT: f64 = 40.0;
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

/// Computes standard IEEE 802.3 CRC-32 (used by PNG chunks).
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

/// Pure-Rust FIPS 180-4 SHA-256 digest returned as lowercase 64-character hex.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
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

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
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

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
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

/// Appends one PNG chunk (`length || type || data || crc32`).
fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), RenderError> {
    let len = u32::try_from(data.len())
        .map_err(|_| RenderError::PngEncoding("PNG chunk exceeds u32 length".into()))?;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let checksum = crc32(&out[crc_start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Encodes an RGBA8 pixel buffer (`width * height * 4` bytes) into a valid compressed PNG.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    if width == 0 || height == 0 {
        return Err(RenderError::PngEncoding(
            "PNG dimensions must be non-zero".into(),
        ));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RenderError::PngEncoding("row size overflow".into()))?;
    let expected_rgba = row_bytes
        .checked_mul(height as usize)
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

    // Prepend PNG filter byte 0 (`None`) to each scanline.
    let raw_len = (row_bytes + 1)
        .checked_mul(height as usize)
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

    // Level 1 yields fast (~ms) compression while shrinking flat UI frames by >50x.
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

/// Resolves the `$OWO_HOME` root directory (`explicit` > `OWO_HOME` env > `$HOME/.owo`).
pub fn resolve_owo_home(explicit: Option<&Path>) -> Result<PathBuf, RenderError> {
    if let Some(root) = explicit {
        if !root.is_absolute() {
            return Err(RenderError::PathRejected(
                "explicit owo_home must be an absolute path".into(),
            ));
        }
        return Ok(root.to_path_buf());
    }
    if let Some(env_root) = std::env::var_os("OWO_HOME") {
        if !env_root.is_empty() {
            let path = PathBuf::from(env_root);
            if !path.is_absolute() {
                return Err(RenderError::PathRejected(
                    "OWO_HOME must be an absolute path".into(),
                ));
            }
            return Ok(path);
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            RenderError::PathRejected("neither OWO_HOME nor HOME is set in environment".into())
        })?;
    let home_path = PathBuf::from(home);
    if !home_path.is_absolute() {
        return Err(RenderError::PathRejected(
            "HOME must be an absolute path".into(),
        ));
    }
    Ok(home_path.join(".owo"))
}

/// Ensures a directory exists with `0700` permissions, rejecting symlinks fail-closed.
fn ensure_private_dir(path: &Path) -> Result<(), RenderError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RenderError::PathRejected(format!(
                    "directory '{}' must not be a symlink",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(RenderError::PathRejected(format!(
                    "path '{}' exists and is not a directory",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(err) => Err(RenderError::Io(err)),
    }
}

/// Ensures `<owo_home>/global/captures/` exists with `0700` permissions and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, RenderError> {
    ensure_private_dir(owo_home)?;
    let global_dir = owo_home.join("global");
    ensure_private_dir(&global_dir)?;
    let captures_dir = global_dir.join("captures");
    ensure_private_dir(&captures_dir)?;
    Ok(captures_dir)
}

/// Validates an explicit capture output path against traversal, control chars, and symlinks.
fn validate_capture_destination(dest: &Path) -> Result<(), RenderError> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| RenderError::PathRejected("capture path must be valid UTF-8".into()))?;
    validate_artifact_path(dest_str)?;

    let parent = dest.parent().ok_or_else(|| {
        RenderError::PathRejected("capture path must have a parent directory".into())
    })?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|err| {
        RenderError::PathRejected(format!(
            "capture parent directory '{}' is not accessible: {err}",
            parent.display()
        ))
    })?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(RenderError::PathRejected(format!(
            "capture parent '{}' must be a real directory (symlinks rejected)",
            parent.display()
        )));
    }

    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RenderError::PathRejected(format!(
                    "capture destination '{}' must not be a symlink",
                    dest.display()
                )));
            }
            if meta.is_dir() {
                return Err(RenderError::PathRejected(format!(
                    "capture destination '{}' is a directory",
                    dest.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(RenderError::Io(err)),
    }

    Ok(())
}

/// Writes `bytes` atomically to `dest` with mode `0600` (`O_CREAT | O_EXCL | O_NOFOLLOW`
/// sibling temp file -> `sync_all` -> `rename`), rejecting symlink targets and parents.
pub fn write_atomic_0600(dest: &Path, bytes: &[u8], nonce: u64) -> Result<(), RenderError> {
    validate_capture_destination(dest)?;
    let parent = dest.parent().ok_or_else(|| {
        RenderError::PathRejected("capture path must have a parent directory".into())
    })?;

    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_path, mut file) = loop {
        let candidate = parent.join(format!(".owo-capture-{pid}-{nonce}-{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 16 => {
                attempt += 1;
            }
            Err(err) => return Err(RenderError::Io(err)),
        }
    };

    let write_res = (|| -> Result<(), RenderError> {
        file.write_all(bytes)?;
        file.sync_all()?;
        // Explicitly clamp mode to 0600 regardless of process umask.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        drop(file);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Outcome recorded for each individual injected [`InjectEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchedInput {
    pub timestamp_ms: u64,
    pub action: String,
    pub hit_target_id: Option<String>,
    pub point: Option<(f64, f64)>,
}

/// Summary returned by [`InputInjector::inject_batch`].
#[derive(Debug, Clone, PartialEq)]
pub struct InjectBatchReport {
    pub dispatched: Vec<DispatchedInput>,
    pub end_clock_ms: u64,
    pub focused_id: Option<String>,
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub auth_popover_open: bool,
    pub hold_delete_triggered: bool,
}

/// Strictly in-process UI input & gesture router for `mux.inject` (`CHARTER.md` §9).
///
/// Routes every [`InjectEvent`] through real `LayoutRect` hit-testing and a deterministic
/// keyboard/gesture state machine driven by the injected [`Clock`] — never synthesizing
/// OS-global `CGEvent` clicks or keystrokes.
#[derive(Debug, Default, Clone)]
pub struct InputInjector {
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub auth_popover_open: bool,
    pub focused_id: Option<String>,
    pub hovered_id: Option<String>,
    pub pointer_pos: (f64, f64),
    pub scroll_offset: (f64, f64),
    pub text_buffer: String,
    pub dropped_files: Vec<(Option<String>, Vec<String>)>,
    pub hold_delete_triggered: bool,
    pub active_keys: Vec<(String, Vec<String>)>,
    pub double_tap_count: u64,
    pub history: Vec<DispatchedInput>,
    last_tap: Option<(String, Vec<String>, u64)>,
}

impl InputInjector {
    /// Creates a clean [`InputInjector`] with all overlays closed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hit-tests logical point `(x, y)` against `layout_rects` in reverse draw order
    /// (topmost rendered element wins).
    #[must_use]
    pub fn hit_test(layout_rects: &[LayoutRect], x: f64, y: f64) -> Option<&LayoutRect> {
        layout_rects.iter().rev().find(|rect| {
            x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
        })
    }

    /// Resolves an optional semantic `target_id` to its `LayoutRect` center, or validates
    /// raw `(x, y)` coordinates.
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
        Ok((x, y))
    }

    /// Validates and dispatches a complete [`InjectBatchParams`] sequence deterministically.
    pub fn inject_batch(
        &mut self,
        batch: &InjectBatchParams,
        layout_rects: &[LayoutRect],
        clock: &impl Clock,
    ) -> Result<InjectBatchReport, RenderError> {
        batch.validate()?;
        let mut dispatched = Vec::with_capacity(batch.events.len());
        for event in &batch.events {
            dispatched.push(self.inject_event(event, layout_rects, clock)?);
        }
        Ok(InjectBatchReport {
            dispatched,
            end_clock_ms: clock.now_ms(),
            focused_id: self.focused_id.clone(),
            monitor_overlay: self.monitor_overlay,
            settings_open: self.settings_open,
            command_palette_open: self.command_palette_open,
            auth_popover_open: self.auth_popover_open,
            hold_delete_triggered: self.hold_delete_triggered,
        })
    }

    /// Validates and dispatches one [`InjectEvent`] through the in-process state machine.
    pub fn inject_event(
        &mut self,
        event: &InjectEvent,
        layout_rects: &[LayoutRect],
        clock: &impl Clock,
    ) -> Result<DispatchedInput, RenderError> {
        event.validate()?;
        let record = match event {
            InjectEvent::KeyDown { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                if !self
                    .active_keys
                    .iter()
                    .any(|(k, m)| k == key && *m == norm)
                {
                    self.active_keys.push((key.clone(), norm));
                }
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_down:{key}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::KeyUp { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                self.active_keys.retain(|(k, m)| !(k == key && *m == norm));
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_up:{key}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::KeyTap {
                key,
                modifiers,
                count,
            } => {
                let norm = normalize_mods(modifiers);
                let now = clock.now_ms();
                let mut action = String::new();
                for tap_idx in 0..*count {
                    let is_double = tap_idx > 0
                        || self.last_tap.as_ref().is_some_and(|(lk, lm, lts)| {
                            lk == key
                                && *lm == norm
                                && crate::clock::is_within_window(*lts, now, DOUBLE_TAP_WINDOW_MS)
                        });
                    if is_double {
                        self.double_tap_count = self.double_tap_count.saturating_add(1);
                    }
                    action = self.apply_key_chord(key, &norm, is_double);
                    self.last_tap = Some((key.clone(), norm.clone(), now));
                }
                DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::KeyHold {
                key,
                modifiers: _,
                duration_ms,
            } => {
                clock.sleep(Duration::from_millis(*duration_ms));
                if (key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc"))
                    && *duration_ms >= HOLD_DELETE_THRESHOLD_MS
                {
                    self.hold_delete_triggered = true;
                }
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_hold:{key}:{duration_ms}ms"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::Text { text } => {
                self.text_buffer.push_str(text);
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("text:{}B", text.len()),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::PointerClick {
                x,
                y,
                button: _,
                count,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                self.focused_id.clone_from(&hit);
                if hit.as_deref() == Some("auth_pill") {
                    self.auth_popover_open = !self.auth_popover_open;
                }
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_click:x{count}"),
                    hit_target_id: hit,
                    point: Some(pt),
                }
            }
            InjectEvent::PointerDown {
                x,
                y,
                button: _,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                self.focused_id.clone_from(&hit);
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_down".into(),
                    hit_target_id: hit,
                    point: Some(pt),
                }
            }
            InjectEvent::PointerMove { x, y } => {
                self.pointer_pos = (*x, *y);
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                self.hovered_id.clone_from(&hit);
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_move".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                }
            }
            InjectEvent::PointerUp { x, y, button: _ } => {
                self.pointer_pos = (*x, *y);
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_up".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                }
            }
            InjectEvent::PointerHold {
                x,
                y,
                duration_ms,
                button: _,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                self.focused_id.clone_from(&hit);
                clock.sleep(Duration::from_millis(*duration_ms));
                if *duration_ms >= HOLD_DELETE_THRESHOLD_MS {
                    self.hold_delete_triggered = true;
                }
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_hold:{duration_ms}ms"),
                    hit_target_id: hit,
                    point: Some(pt),
                }
            }
            InjectEvent::Scroll { x, y, dx, dy } => {
                self.pointer_pos = (*x, *y);
                self.scroll_offset.0 += *dx;
                self.scroll_offset.1 += *dy;
                let hit = Self::hit_test(layout_rects, *x, *y).map(|r| r.id.clone());
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "scroll".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                }
            }
            InjectEvent::DropFiles {
                x,
                y,
                paths,
                target_id,
            } => {
                let pt = Self::resolve_target_point(layout_rects, *x, *y, target_id.as_deref())?;
                self.pointer_pos = pt;
                let hit = Self::hit_test(layout_rects, pt.0, pt.1).map(|r| r.id.clone());
                self.dropped_files.push((hit.clone(), paths.clone()));
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("drop_files:{}", paths.len()),
                    hit_target_id: hit,
                    point: Some(pt),
                }
            }
            InjectEvent::AdvanceMs { ms } => {
                clock.sleep(Duration::from_millis(*ms));
                DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("advance_ms:{ms}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                }
            }
            InjectEvent::HardwareKey { key_id, pressed } => DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!(
                    "hardware_key:{key_id}:{}",
                    if *pressed { "down" } else { "up" }
                ),
                hit_target_id: self.focused_id.clone(),
                point: None,
            },
            InjectEvent::AudioFixture { path } => DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!("audio_fixture:{path}"),
                hit_target_id: self.focused_id.clone(),
                point: None,
            },
            _ => DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: "unsupported_inject_event".into(),
                hit_target_id: self.focused_id.clone(),
                point: None,
            },
        };
        self.history.push(record.clone());
        Ok(record)
    }

    fn apply_key_chord(&mut self, key: &str, mods: &[String], is_double: bool) -> String {
        let has_cmd = mods
            .iter()
            .any(|m| matches!(m.as_str(), "cmd" | "super" | "meta"));
        let key_lower = key.to_ascii_lowercase();

        if has_cmd {
            match key_lower.as_str() {
                "m" => {
                    self.monitor_overlay = self.monitor_overlay.on_cmd_m();
                    return format!("chord:cmd+m->{:?}", self.monitor_overlay);
                }
                "/" => {
                    self.settings_open = !self.settings_open;
                    return format!("chord:cmd+/->settings:{}", self.settings_open);
                }
                "k" => {
                    self.command_palette_open = !self.command_palette_open;
                    return format!(
                        "chord:cmd+k{}->palette:{}",
                        if is_double { "x2" } else { "" },
                        self.command_palette_open
                    );
                }
                "u" => {
                    self.auth_popover_open = !self.auth_popover_open;
                    return format!("chord:cmd+u->auth:{}", self.auth_popover_open);
                }
                _ => {}
            }
        } else if key_lower == "escape" || key_lower == "esc" {
            self.monitor_overlay = MonitorOverlay::Closed;
            self.settings_open = false;
            self.command_palette_open = false;
            self.auth_popover_open = false;
            return "key_tap:escape->close_overlays".into();
        }

        if is_double {
            format!("key_tap:{key_lower}:double")
        } else {
            format!("key_tap:{key_lower}")
        }
    }
}

fn normalize_mods(modifiers: &[String]) -> Vec<String> {
    let mut norm: Vec<String> = modifiers
        .iter()
        .map(|m| m.to_ascii_lowercase())
        .collect();
    norm.sort();
    norm.dedup();
    norm
}

/// Palette colors for Variant `#16` shell rendering across Boring (`clean-studio`) and Fun
/// (`pixel-biome`) display modes while keeping layout geometry 100% identical (§3.4).
#[derive(Debug, Clone, Copy)]
struct ShellPalette {
    background: ColorRgba,
    top_bar: ColorRgba,
    mux_badge: ColorRgba,
    auth_pill: ColorRgba,
    picker: ColorRgba,
    left_rail: ColorRgba,
    status_strip: ColorRgba,
    session_tile: ColorRgba,
    session_tile_alt: ColorRgba,
    keybar: ColorRgba,
    terminal_pane: ColorRgba,
    right_panel: ColorRgba,
    overlay_monitor: ColorRgba,
    overlay_wire: ColorRgba,
    overlay_settings: ColorRgba,
    overlay_palette: ColorRgba,
    overlay_auth: ColorRgba,
    focus_accent: ColorRgba,
}

impl ShellPalette {
    const fn for_mode(mode: DisplayMode) -> Self {
        match mode {
            DisplayMode::Boring => Self {
                background: ColorRgba::rgb(18, 20, 24),
                top_bar: ColorRgba::rgb(26, 29, 36),
                mux_badge: ColorRgba::rgb(52, 62, 82),
                auth_pill: ColorRgba::rgb(36, 98, 72),
                picker: ColorRgba::rgb(44, 49, 60),
                left_rail: ColorRgba::rgb(22, 25, 31),
                status_strip: ColorRgba::rgb(31, 36, 46),
                session_tile: ColorRgba::rgb(38, 44, 56),
                session_tile_alt: ColorRgba::rgb(33, 38, 49),
                keybar: ColorRgba::rgb(29, 33, 42),
                terminal_pane: ColorRgba::rgb(14, 16, 20),
                right_panel: ColorRgba::rgb(24, 27, 34),
                overlay_monitor: ColorRgba::rgba(46, 118, 186, 230),
                overlay_wire: ColorRgba::rgba(162, 84, 198, 235),
                overlay_settings: ColorRgba::rgba(52, 134, 112, 235),
                overlay_palette: ColorRgba::rgba(68, 76, 96, 240),
                overlay_auth: ColorRgba::rgba(40, 122, 88, 240),
                focus_accent: ColorRgba::rgba(92, 174, 255, 220),
            },
            DisplayMode::Fun => Self {
                background: ColorRgba::rgb(26, 20, 34),
                top_bar: ColorRgba::rgb(42, 30, 56),
                mux_badge: ColorRgba::rgb(112, 64, 148),
                auth_pill: ColorRgba::rgb(64, 152, 110),
                picker: ColorRgba::rgb(78, 52, 102),
                left_rail: ColorRgba::rgb(34, 25, 46),
                status_strip: ColorRgba::rgb(58, 44, 82),
                session_tile: ColorRgba::rgb(66, 48, 88),
                session_tile_alt: ColorRgba::rgb(54, 40, 74),
                keybar: ColorRgba::rgb(46, 34, 62),
                terminal_pane: ColorRgba::rgb(20, 15, 28),
                right_panel: ColorRgba::rgb(38, 28, 52),
                overlay_monitor: ColorRgba::rgba(74, 156, 224, 230),
                overlay_wire: ColorRgba::rgba(214, 96, 178, 235),
                overlay_settings: ColorRgba::rgba(82, 176, 138, 235),
                overlay_palette: ColorRgba::rgba(102, 74, 134, 240),
                overlay_auth: ColorRgba::rgba(68, 166, 122, 240),
                focus_accent: ColorRgba::rgba(255, 198, 92, 230),
            },
        }
    }
}

/// Headless `owo-mux` host wiring [`MuxRenderTarget`], injectable [`Clock`],
/// [`InputInjector`], and [`MuxSlotBridge`] for `mux.capture` and `mux.inject`.
pub struct HeadlessMuxHost<T: MuxRenderTarget, C: Clock> {
    target: T,
    clock: C,
    injector: InputInjector,
    slot_bridge: Box<dyn MuxSlotBridge>,
    skin: String,
    requested_mode: DisplayMode,
    buddy_installed: bool,
    owo_home: Option<PathBuf>,
    capture_seq: u64,
}

impl<T: MuxRenderTarget, C: Clock> HeadlessMuxHost<T, C> {
    /// Creates a new 100% Boring [`HeadlessMuxHost`] (`clean-studio`, `BoringSlotBridge`).
    #[must_use]
    pub fn new(target: T, clock: C) -> Self {
        Self {
            target,
            clock,
            injector: InputInjector::new(),
            slot_bridge: Box::new(BoringSlotBridge),
            skin: DEFAULT_BORING_SKIN.to_owned(),
            requested_mode: DisplayMode::Boring,
            buddy_installed: false,
            owo_home: None,
            capture_seq: 0,
        }
    }

    /// Overrides the `$OWO_HOME` root used for default `~/.owo/global/captures/` writes.
    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.owo_home = Some(root);
        self
    }

    /// Replaces the active [`MuxSlotBridge`] (Wave 5/6 `SlotCanvas` integration seam).
    pub fn set_slot_bridge(&mut self, bridge: Box<dyn MuxSlotBridge>) {
        self.slot_bridge = bridge;
    }

    /// Forwards a `pack_rev` update to the active [`MuxSlotBridge`].
    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        self.slot_bridge.on_pack_rev(pack_rev);
    }

    /// Configures display skin, requested mode, and whether optional `owo-buddy` is installed.
    pub fn set_display(
        &mut self,
        skin: impl Into<String>,
        requested_mode: DisplayMode,
        buddy_installed: bool,
    ) {
        self.requested_mode = requested_mode;
        self.buddy_installed = buddy_installed;
        let effective = self.effective_display_mode();
        self.skin = match effective {
            DisplayMode::Boring => DEFAULT_BORING_SKIN.to_owned(),
            DisplayMode::Fun => skin.into(),
        };
    }

    /// Returns the effective display mode (`Fun` only when `owo-buddy` is installed).
    #[must_use]
    pub const fn effective_display_mode(&self) -> DisplayMode {
        resolve_display_mode(self.requested_mode, self.buddy_installed)
    }

    /// Accesses the injectable [`Clock`].
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Accesses the in-process [`InputInjector`].
    #[must_use]
    pub const fn injector(&self) -> &InputInjector {
        &self.injector
    }

    /// Accesses the underlying [`MuxRenderTarget`].
    #[must_use]
    pub const fn target(&self) -> &T {
        &self.target
    }

    /// Builds the canonical Variant `#16` [`RenderScene`] for `(width, height, scale)`,
    /// enforcing §3.4 Strict Layout Invariant across Boring and Fun skins.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let mode = self.effective_display_mode();
        let pal = ShellPalette::for_mode(mode);
        let w = f64::from(logical_width);
        let h = f64::from(logical_height);
        let content_h = (h - TOP_BAR_HEIGHT).max(1.0);
        let left_w = LEFT_RAIL_WIDTH.min(w * 0.4);
        let right_w = RIGHT_PANEL_WIDTH.min(w * 0.4);
        let center_w = (w - left_w - right_w).max(1.0);
        let picker_w = 144.0_f64.min((w - 260.0).max(40.0));
        let picker_x = (w - picker_w - 12.0).max(260.0);
        let keybar_h = 76.0_f64.min(content_h * 0.25);
        let keybar_y = (h - keybar_h - 8.0).max(TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT);
        let tile_w = (left_w - 16.0).max(16.0);

        let mut quads = vec![
            SceneQuad::new("top_bar", "chrome", 0.0, 0.0, w, TOP_BAR_HEIGHT, pal.top_bar),
            SceneQuad::new(
                "mux_badge",
                "badge",
                12.0,
                7.0,
                96.0,
                AUTH_PILL_HEIGHT,
                pal.mux_badge,
            ),
            SceneQuad::new(
                "auth_pill",
                "auth_pill",
                120.0,
                7.0,
                132.0,
                AUTH_PILL_HEIGHT,
                pal.auth_pill,
            ),
            SceneQuad::new(
                "palette_picker",
                "picker",
                picker_x,
                7.0,
                picker_w,
                AUTH_PILL_HEIGHT,
                pal.picker,
            ),
            SceneQuad::new(
                "left_rail",
                "chrome",
                0.0,
                TOP_BAR_HEIGHT,
                left_w,
                content_h,
                pal.left_rail,
            ),
            SceneQuad::new(
                "status_strip",
                "status_strip",
                0.0,
                TOP_BAR_HEIGHT,
                left_w,
                STATUS_STRIP_HEIGHT,
                pal.status_strip,
            ),
            SceneQuad::new(
                "session_tile_0",
                "session_tile",
                8.0,
                TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT + 8.0,
                tile_w,
                SESSION_TILE_HEIGHT,
                pal.session_tile,
            ),
            SceneQuad::new(
                "session_tile_1",
                "session_tile",
                8.0,
                TOP_BAR_HEIGHT + STATUS_STRIP_HEIGHT + 8.0 + SESSION_TILE_HEIGHT + 8.0,
                tile_w,
                SESSION_TILE_HEIGHT,
                pal.session_tile_alt,
            ),
            SceneQuad::new(
                "keybar",
                "keybar",
                8.0,
                keybar_y,
                tile_w,
                keybar_h,
                pal.keybar,
            ),
            SceneQuad::new(
                "terminal_pane",
                "terminal",
                left_w,
                TOP_BAR_HEIGHT,
                center_w,
                content_h,
                pal.terminal_pane,
            ),
            SceneQuad::new(
                "right_panel",
                "panel",
                left_w + center_w,
                TOP_BAR_HEIGHT,
                right_w,
                content_h,
                pal.right_panel,
            ),
        ];

        // Overlays toggled via `mux.inject` keyboard chords / pointer clicks.
        match self.injector.monitor_overlay {
            MonitorOverlay::Closed => {}
            MonitorOverlay::Monitor => {
                quads.push(SceneQuad::new(
                    "monitor_overlay",
                    "overlay",
                    left_w + 24.0,
                    TOP_BAR_HEIGHT + 24.0,
                    (center_w - 48.0).max(32.0),
                    (content_h - 48.0).max(32.0),
                    pal.overlay_monitor,
                ));
            }
            MonitorOverlay::WireInspector => {
                quads.push(SceneQuad::new(
                    "wire_inspector",
                    "overlay",
                    left_w + 24.0,
                    TOP_BAR_HEIGHT + 24.0,
                    (center_w - 48.0).max(32.0),
                    (content_h - 48.0).max(32.0),
                    pal.overlay_wire,
                ));
            }
        }
        if self.injector.settings_open {
            quads.push(SceneQuad::new(
                "settings_view",
                "overlay",
                left_w + 40.0,
                TOP_BAR_HEIGHT + 40.0,
                (center_w - 80.0).max(32.0),
                (content_h - 80.0).max(32.0),
                pal.overlay_settings,
            ));
        }
        if self.injector.command_palette_open {
            let pal_w = 520.0_f64.min((w - 80.0).max(40.0));
            quads.push(SceneQuad::new(
                "command_palette",
                "overlay",
                (w - pal_w) * 0.5,
                TOP_BAR_HEIGHT + 56.0,
                pal_w,
                220.0_f64.min(content_h * 0.5),
                pal.overlay_palette,
            ));
        }
        if self.injector.auth_popover_open {
            quads.push(SceneQuad::new(
                "auth_popover",
                "popover",
                120.0,
                TOP_BAR_HEIGHT + 4.0,
                260.0,
                148.0,
                pal.overlay_auth,
            ));
        }

        // Canonical layout rects remain strictly invariant between Boring and Fun modes (§3.4).
        let canonical_rects: Vec<LayoutRect> =
            quads.iter().map(SceneQuad::to_layout_rect).collect();

        // Highlight currently focused element so `mux.inject` focus changes are visible on GPU.
        if let Some(ref fid) = self.injector.focused_id {
            if let Some(rect) = canonical_rects.iter().rev().find(|r| r.id == *fid) {
                quads.push(SceneQuad::new(
                    "focus_indicator",
                    "focus",
                    rect.x + 2.0,
                    rect.y + 2.0,
                    (rect.width - 4.0).max(2.0),
                    4.0_f64.min(rect.height),
                    pal.focus_accent,
                ));
            }
        }

        // Synchronize optional `MuxSlotBridge` (returns `None` in Boring mode).
        let now_ms = self.clock.now_ms();
        if let Some(slot) = self.slot_bridge.sync_frame(now_ms, mode)? {
            quads.extend(slot.quads);
        }

        let scene = RenderScene {
            logical_width,
            logical_height,
            scale,
            clear_color: pal.background,
            skin: self.skin.clone(),
            display_mode: mode,
            frame_time_ms: now_ms,
            quads,
        };
        Ok((scene, canonical_rects))
    }

    /// Executes `mux.inject` on the current canonical `1440×900` layout geometry.
    pub fn inject(&mut self, batch: &InjectBatchParams) -> Result<InjectBatchReport, RenderError> {
        let (_, rects) =
            self.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        self.injector.inject_batch(batch, &rects, &self.clock)
    }

    /// Executes `mux.capture`: renders via [`MuxRenderTarget`], encodes PNG, writes atomically
    /// with `0600` permissions, and returns a validated [`CaptureResult`].
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(DEFAULT_CAPTURE_SCALE);

        let (scene, canonical_rects) = self.build_scene(logical_w, logical_h, scale)?;
        let frame = self.target.render_frame(&scene)?;
        let png_bytes = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
        let digest = sha256_hex(&png_bytes);

        self.capture_seq = self.capture_seq.saturating_add(1);
        let seq = self.capture_seq;
        let dest_path = match req.out_path {
            Some(ref explicit) => PathBuf::from(explicit),
            None => {
                let root = resolve_owo_home(self.owo_home.as_deref())?;
                let captures_dir = ensure_captures_dir(&root)?;
                captures_dir.join(format!("mux-{}-{seq}.png", scene.frame_time_ms))
            }
        };

        write_atomic_0600(&dest_path, &png_bytes, seq)?;

        let png_path = dest_path
            .to_str()
            .ok_or_else(|| RenderError::PathRejected("capture path must be valid UTF-8".into()))?
            .to_owned();
        let artifact = ArtifactRef {
            artifact_id: format!("mux-capture-{}-{seq}", scene.frame_time_ms),
            path: png_path.clone(),
            mime_type: "image/png".to_owned(),
            byte_len: u64::try_from(png_bytes.len()).unwrap_or(u64::MAX),
            sha256: digest.clone(),
            expires_at_unix_ms: None,
            host_id: req.host_id.clone(),
            kind: Some(ArtifactKind::Screenshot),
            extra: serde_json::Map::new(),
        };

        let result = CaptureResult {
            png_path,
            width: frame.width,
            height: frame.height,
            scale: frame.scale,
            sha256: digest,
            skin: scene.skin,
            display_mode: scene.display_mode.as_str().to_owned(),
            render_ms: frame.render_ms,
            layout_rects: if req.include_layout_rects {
                Some(canonical_rects)
            } else {
                None
            },
            artifact: Some(artifact),
            extra: serde_json::Map::new(),
        };
        result.validate()?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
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
    fn encode_rgba_png_produces_valid_ihdr_idat_iend_with_crc() -> Result<(), RenderError> {
        let pixels = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let png = encode_rgba_png(2, 2, &pixels)?;
        assert_eq!(&png[..8], &PNG_SIGNATURE);

        // Parse every chunk and verify CRC-32 + chunk order.
        let mut cursor = 8usize;
        let mut chunk_types = Vec::new();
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
            let computed_crc = crc32(&png[cursor + 4..data_end]);
            assert_eq!(stored_crc, computed_crc, "chunk CRC mismatch");
            chunk_types.push([ctype[0], ctype[1], ctype[2], ctype[3]]);
            cursor = data_end + 4;
        }
        assert_eq!(chunk_types, vec![*b"IHDR", *b"IDAT", *b"IEND"]);
        Ok(())
    }

    #[test]
    fn input_injector_enforces_double_tap_window_and_hold_threshold() -> Result<(), RenderError> {
        let clock = ManualClock::new(1_000);
        let mut injector = InputInjector::new();
        let rects = vec![LayoutRect {
            id: "session_tile_0".into(),
            x: 8.0,
            y: 140.0,
            width: 272.0,
            height: 62.0,
            kind: Some("session_tile".into()),
            extra: serde_json::Map::new(),
        }];

        // Two Cmd+K taps 200ms apart (<= 300ms) register a double-tap.
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 200 },
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
            ],
            extra: serde_json::Map::new(),
        };
        let report = injector.inject_batch(&batch, &rects, &clock)?;
        assert_eq!(report.end_clock_ms, 1_200);
        assert_eq!(injector.double_tap_count, 1);

        // Advance past 300ms window: next tap is NOT a double-tap.
        clock.advance_ms(350);
        let _ = injector.inject_event(
            &InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            &rects,
            &clock,
        )?;
        assert_eq!(injector.double_tap_count, 1);

        // Short Esc hold (< 1600ms) does not trigger delete; 1600ms hold does.
        let _ = injector.inject_event(
            &InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: vec![],
                duration_ms: 800,
            },
            &rects,
            &clock,
        )?;
        assert!(!injector.hold_delete_triggered);
        assert_eq!(clock.now_ms(), 2_350);

        let _ = injector.inject_event(
            &InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: vec![],
                duration_ms: 1_600,
            },
            &rects,
            &clock,
        )?;
        assert!(injector.hold_delete_triggered);
        assert_eq!(clock.now_ms(), 3_950);
        Ok(())
    }
}
