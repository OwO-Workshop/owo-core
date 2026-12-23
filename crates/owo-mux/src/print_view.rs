//! Read-only `SessionKind::Print` center pane, `OWOR` RGBA8 SHM frame decoder,
//! and 30px bottom telemetry strip (`OwO-Workshop/owo-core#432`).
//!
//! Strictly read-only display: zero buttons, zero menus, zero config forms.

use std::os::fd::OwnedFd;
use std::sync::Arc;

use owo_ctl::{CtlError, LayoutRect, ShmRegion};
use serde_json::{json, Map, Value};

use crate::palette::ResolvedTheme;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneSprite, SceneText, TextAlign,
    MAX_FRAMEBUFFER_BYTES, MAX_TEXTURE_DIM, Z_PANEL,
};
use crate::terminal_pane::{main_frame_rect, telemetry_frame_rect};

/// Maximum JSON payload size accepted for `print.*` `StateTable` deltas (`4 KiB`).
pub const PRINT_STATE_MAX_BYTES: usize = 4_096;

/// Maximum simultaneous printers tracked in `owo-mux` (`BTreeMap<String, PrintViewState>`).
pub const MAX_PRINT_VIEWS: usize = 32;

/// Canonical `OWOR` raw RGBA8 SHM frame magic header (`4` bytes).
pub const OWOR_MAGIC: &[u8; 4] = b"OWOR";

/// Fixed `OWOR` raw RGBA8 SHM frame header size in bytes.
///
/// Layout (little-endian):
/// - `0..4`:   magic (`b"OWOR"`)
/// - `4..8`:   version (`u32`, must be `1`)
/// - `8..12`:  width (`u32`, `1..=MAX_TEXTURE_DIM`)
/// - `12..16`: height (`u32`, `1..=MAX_TEXTURE_DIM`)
/// - `16..20`: format (`u32`, `0` or `1` = RGBA8)
/// - `20..28`: timestamp_ms / seq (`u64`)
pub const OWOR_HEADER_BYTES: usize = 28;

/// Placeholder text shown when no camera stream is attached.
pub const CAMERA_OFFLINE_PLACEHOLDER: &str = "Camera offline — waiting for owo-printd";

/// Canonical left-rail session ID prefix for `SessionKind::Print` tiles.
pub const PRINT_SESSION_ID_PREFIX: &str = "print:";

fn payload_non_empty_str<'a>(payload: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Resolves a printer `device_id` from a `print.*` `StateTable` key and optional JSON payload.
///
/// Priority:
/// 1. Explicit non-empty `device_id` or `id` field in `payload`.
/// 2. Trimmed key suffix after `print.status.` or `print.<device_id>` (excluding bare `print` / `print.status`).
#[must_use]
pub fn extract_print_device_id(key: &str, payload: Option<&Map<String, Value>>) -> Option<String> {
    if let Some(p) = payload {
        if let Some(id) =
            payload_non_empty_str(p, "device_id").or_else(|| payload_non_empty_str(p, "id"))
        {
            return Some(id.to_owned());
        }
    }
    let trimmed_key = key.trim();
    if let Some(rest) = trimmed_key.strip_prefix("print.status.") {
        let trimmed = rest.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    trimmed_key
        .strip_prefix("print.")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "status")
        .map(ToOwned::to_owned)
}

/// Single AMS filament slot projected from `print.*` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintAmsSlot {
    pub slot: u8,
    pub material: String,
    pub color_hex: String,
    pub color: ColorRgba,
    pub remaining_pct: Option<u8>,
}

/// Decoded RGBA8 camera frame from an `OWOR` `ShmRegion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintCameraFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
    pub rgba: Arc<Vec<u8>>,
}

/// Live read-only printer state projected from `print.*` `StateTable` deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintViewState {
    pub device_id: String,
    pub device_name: String,
    pub state: String,
    pub stage: Option<String>,
    pub progress_pct: Option<u8>,
    pub layer_current: Option<u32>,
    pub layer_total: Option<u32>,
    pub remaining_mins: Option<u32>,
    pub nozzle_c: Option<f32>,
    pub nozzle_target_c: Option<f32>,
    pub bed_c: Option<f32>,
    pub bed_target_c: Option<f32>,
    pub active_job: Option<String>,
    pub ams: Vec<PrintAmsSlot>,
    pub camera_frame: Option<PrintCameraFrame>,
}

impl Default for PrintViewState {
    fn default() -> Self {
        Self {
            device_id: "default".to_owned(),
            device_name: "Printer".to_owned(),
            state: "offline".to_owned(),
            stage: None,
            progress_pct: None,
            layer_current: None,
            layer_total: None,
            remaining_mins: None,
            nozzle_c: None,
            nozzle_target_c: None,
            bed_c: None,
            bed_target_c: None,
            active_job: None,
            ams: Vec::new(),
            camera_frame: None,
        }
    }
}

impl PrintViewState {
    /// Canonical left-rail session ID for this printer tile.
    #[must_use]
    pub fn session_id(&self) -> String {
        format!("{PRINT_SESSION_ID_PREFIX}{}", self.device_id)
    }

    /// Parses a `print.*` `StateTable` JSON payload (enforcing `<= 4 KiB` serialized size).
    #[must_use]
    pub fn from_state_payload(payload: &Map<String, Value>) -> Option<Self> {
        let serialized_len = serde_json::to_vec(payload).ok()?.len();
        if serialized_len > PRINT_STATE_MAX_BYTES {
            return None;
        }
        let mut view = Self::default();
        view.apply_payload(payload);
        Some(view)
    }

    /// Applies a `print.*` `StateTable` JSON payload onto `self`, preserving any attached camera frame.
    pub fn apply_payload(&mut self, payload: &Map<String, Value>) {
        if let Some(id) = payload_non_empty_str(payload, "device_id")
            .or_else(|| payload_non_empty_str(payload, "id"))
        {
            self.device_id = id.to_owned();
        }
        if let Some(name) = payload
            .get("device_name")
            .or_else(|| payload.get("name"))
            .or_else(|| payload.get("printer"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.device_name = name.to_owned();
        } else if self.device_name == "Printer" && self.device_id != "default" {
            self.device_name = self.device_id.clone();
        }
        if let Some(state) = payload
            .get("state")
            .or_else(|| payload.get("status"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.state = state.to_owned();
        }
        if let Some(stage) = payload.get("stage").and_then(Value::as_str) {
            let trimmed = stage.trim();
            self.stage = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(pct) = payload
            .get("progress_pct")
            .or_else(|| payload.get("progress"))
            .and_then(Value::as_u64)
        {
            self.progress_pct = Some(pct.min(100) as u8);
        }
        if let Some(cur) = payload.get("layer_current").and_then(Value::as_u64) {
            self.layer_current = u32::try_from(cur).ok();
        }
        if let Some(tot) = payload.get("layer_total").and_then(Value::as_u64) {
            self.layer_total = u32::try_from(tot).ok();
        }
        if let Some(rem) = payload.get("remaining_mins").and_then(Value::as_u64) {
            self.remaining_mins = u32::try_from(rem).ok();
        }
        if let Some(v) = payload.get("nozzle_c").and_then(Value::as_f64) {
            self.nozzle_c = Some(v as f32);
        }
        if let Some(v) = payload.get("nozzle_target_c").and_then(Value::as_f64) {
            self.nozzle_target_c = Some(v as f32);
        }
        if let Some(v) = payload.get("bed_c").and_then(Value::as_f64) {
            self.bed_c = Some(v as f32);
        }
        if let Some(v) = payload.get("bed_target_c").and_then(Value::as_f64) {
            self.bed_target_c = Some(v as f32);
        }
        if let Some(job_val) = payload.get("active_job").or_else(|| payload.get("job")) {
            self.active_job = match job_val {
                Value::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                Value::Null => None,
                _ => self.active_job.clone(),
            };
        }
        if let Some(ams_arr) = payload.get("ams").and_then(Value::as_array) {
            let mut slots = Vec::with_capacity(ams_arr.len().min(16));
            for (idx, item) in ams_arr.iter().take(16).enumerate() {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let slot = obj
                    .get("slot")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or((idx + 1) as u8);
                let material = obj
                    .get("material")
                    .or_else(|| obj.get("type"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("PLA")
                    .to_owned();
                let color_hex = obj
                    .get("color")
                    .or_else(|| obj.get("color_hex"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("#CCCCCC")
                    .to_owned();
                let color = parse_hex_color(&color_hex)
                    .unwrap_or_else(|| ColorRgba::rgb(0xCC, 0xCC, 0xCC));
                let remaining_pct = obj
                    .get("remaining_pct")
                    .and_then(Value::as_u64)
                    .map(|v| v.min(100) as u8);
                slots.push(PrintAmsSlot {
                    slot,
                    material,
                    color_hex,
                    color,
                    remaining_pct,
                });
            }
            self.ams = slots;
        }
    }

    /// Compact single-line summary for the right-hand helper workspace summary.
    #[must_use]
    pub fn helper_summary(&self) -> String {
        let ams_list: Vec<String> = self
            .ams
            .iter()
            .take(8)
            .map(|s| format!("{}:{}({})", s.slot, s.material, s.color_hex))
            .collect();
        let job = self.active_job.as_deref().unwrap_or("none");
        format!(
            "print_device={} ({}) ams=[{}] active_job={}",
            self.device_name,
            self.state,
            ams_list.join(","),
            job
        )
    }

    /// Compact JSON representation for `buddy` `workspace_context`.
    #[must_use]
    pub fn helper_context_json(&self) -> Value {
        let ams: Vec<Value> = self
            .ams
            .iter()
            .take(8)
            .map(|s| {
                json!({
                    "slot": s.slot,
                    "material": s.material,
                    "color": s.color_hex,
                })
            })
            .collect();
        json!({
            "device_id": self.device_id,
            "device": self.device_name,
            "state": self.state,
            "stage": self.stage,
            "progress_pct": self.progress_pct,
            "active_job": self.active_job,
            "ams": ams,
        })
    }
}

/// Decodes a raw `OWOR` RGBA8 frame (`28`-byte header + `width * height * 4` bytes).
#[must_use]
pub fn decode_owor_rgba8_frame(bytes: &[u8]) -> Option<PrintCameraFrame> {
    if bytes.len() < OWOR_HEADER_BYTES {
        return None;
    }
    if &bytes[0..4] != OWOR_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if version != 1 {
        return None;
    }
    let width = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    let format = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
    if format > 1 {
        return None;
    }
    if width == 0 || height == 0 || width > MAX_TEXTURE_DIM || height > MAX_TEXTURE_DIM {
        return None;
    }
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if pixel_bytes > MAX_FRAMEBUFFER_BYTES {
        return None;
    }
    let expected_len = OWOR_HEADER_BYTES.checked_add(pixel_bytes)?;
    if bytes.len() != expected_len {
        return None;
    }
    let timestamp_ms = u64::from_le_bytes(bytes[20..28].try_into().ok()?);
    Some(PrintCameraFrame {
        width,
        height,
        timestamp_ms,
        rgba: Arc::new(bytes[OWOR_HEADER_BYTES..].to_vec()),
    })
}

/// Outcome of polling an attached `OWOR` camera [`ShmRegion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintShmPoll {
    /// No newly committed seqlock frame (detached, seq == 0, writer in progress, or unchanged).
    Unchanged,
    /// A newly committed valid `OWOR` RGBA8 frame was decoded.
    Frame(PrintCameraFrame),
    /// A newly committed seqlock payload failed `OWOR` validation (fail closed).
    Malformed,
}

/// Read-only `ShmRegion` receiver for `owo-printd` `OWOR` RGBA8 camera frames.
pub struct PrintShmReceiver {
    region: Option<ShmRegion>,
    scratch: Vec<u8>,
    last_seq: u64,
}

impl Default for PrintShmReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl PrintShmReceiver {
    #[must_use]
    pub fn new() -> Self {
        Self {
            region: None,
            scratch: Vec::new(),
            last_seq: 0,
        }
    }

    pub fn attach_shm_fd(&mut self, fd: &OwnedFd) -> Result<(), CtlError> {
        let region = ShmRegion::map_from_fd(fd, false)?;
        self.region = Some(region);
        self.last_seq = 0;
        Ok(())
    }

    pub fn detach(&mut self) {
        self.region = None;
        self.scratch = Vec::new();
        self.last_seq = 0;
    }

    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.region.is_some()
    }

    /// Polls the attached `ShmRegion` seqlock, distinguishing idle/unchanged frames from
    /// newly committed malformed `OWOR` payloads (or corrupt SHM headers) so callers fail closed.
    pub fn poll_frame_status(&mut self) -> PrintShmPoll {
        let Some(region) = self.region.as_ref() else {
            return PrintShmPoll::Unchanged;
        };
        let current_seq = region.seq();
        if current_seq == 0 || (current_seq & 1) != 0 || current_seq == self.last_seq {
            return PrintShmPoll::Unchanged;
        }
        let (seq, _flags) = match region.read_slot(&mut self.scratch, 64) {
            Ok(res) => res,
            Err(CtlError::Timeout(_)) => return PrintShmPoll::Unchanged,
            Err(_) => return PrintShmPoll::Malformed,
        };
        if seq == 0 || seq == self.last_seq {
            return PrintShmPoll::Unchanged;
        }
        self.last_seq = seq;
        match decode_owor_rgba8_frame(&self.scratch) {
            Some(frame) => PrintShmPoll::Frame(frame),
            None => PrintShmPoll::Malformed,
        }
    }

    /// Polls the attached `ShmRegion` seqlock without decoding when the sequence is unchanged.
    pub fn poll_frame(&mut self) -> Option<PrintCameraFrame> {
        match self.poll_frame_status() {
            PrintShmPoll::Frame(frame) => Some(frame),
            PrintShmPoll::Unchanged | PrintShmPoll::Malformed => None,
        }
    }
}

/// Computes an aspect-preserving destination [`Rect`] centered inside `bounds`.
#[must_use]
pub fn aspect_fit_rect(bounds: Rect, src_w: u32, src_h: u32) -> Rect {
    if bounds.width <= 0.0 || bounds.height <= 0.0 || src_w == 0 || src_h == 0 {
        return Rect::new(bounds.x, bounds.y, 0.0, 0.0);
    }
    let sw = f64::from(src_w);
    let sh = f64::from(src_h);
    let scale = (bounds.width / sw).min(bounds.height / sh);
    let w = (sw * scale).max(1.0);
    let h = (sh * scale).max(1.0);
    let x = bounds.x + (bounds.width - w) * 0.5;
    let y = bounds.y + (bounds.height - h) * 0.5;
    Rect::new(x, y, w, h)
}

/// Appends the strictly read-only `SessionKind::Print` center pane (aspect-fit camera `SceneSprite`
/// or offline placeholder, plus 30px bottom telemetry strip). Zero buttons, zero menus, zero forms.
pub fn append_print_center_scene(
    pane: Rect,
    view: Option<&PrintViewState>,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let main_rect = main_frame_rect(pane);
    let tele_rect = telemetry_frame_rect(pane);

    // 1. Main camera viewport (strictly read-only; no interactive controls).
    if main_rect.width > 0.0 && main_rect.height > 0.0 {
        hit_rects.push(LayoutRect {
            id: "print_viewport".to_owned(),
            kind: Some("viewport".to_owned()),
            x: main_rect.x,
            y: main_rect.y,
            width: main_rect.width,
            height: main_rect.height,
            extra: Default::default(),
        });
        scene.push_quad(
            SceneQuad::new(
                "print_viewport_bg",
                "panel",
                main_rect.x,
                main_rect.y,
                main_rect.width,
                main_rect.height,
                theme.tokens.panel,
            )
            .with_border(theme.tokens.border, 1.0)
            .with_z_layer(Z_PANEL),
        );

        let inner = Rect::new(
            main_rect.x + 8.0,
            main_rect.y + 8.0,
            (main_rect.width - 16.0).max(0.0),
            (main_rect.height - 16.0).max(0.0),
        );

        if let Some(frame) = view.and_then(|v| v.camera_frame.as_ref()) {
            let dest = aspect_fit_rect(inner, frame.width, frame.height);
            if dest.width > 0.0 && dest.height > 0.0 {
                scene.push_sprite(
                    SceneSprite::new(
                        "print_camera_frame",
                        dest,
                        frame.width,
                        frame.height,
                        Arc::clone(&frame.rgba),
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
        } else {
            let txt = SceneText::new(
                "print_camera_offline",
                main_rect,
                CAMERA_OFFLINE_PLACEHOLDER,
                13.0,
                false,
                theme.tokens.muted,
                TextAlign::Center,
            )
            .with_z_layer(Z_PANEL);
            scene.push_text(txt);
        }
    }

    // 2. 30px bottom telemetry strip (`SceneQuad` + `SceneText` only).
    if tele_rect.width > 0.0 && tele_rect.height > 0.0 {
        scene.push_quad(
            SceneQuad::new(
                "print_telemetry_bg",
                "panel",
                tele_rect.x,
                tele_rect.y,
                tele_rect.width,
                tele_rect.height,
                theme.tokens.panel,
            )
            .with_border(theme.tokens.border, 1.0)
            .with_z_layer(Z_PANEL),
        );

        let mut cursor_x = tele_rect.x + 10.0;

        // Stage + progress bar
        let stage_label = view
            .and_then(|v| v.stage.as_deref())
            .or_else(|| view.map(|v| v.state.as_str()))
            .unwrap_or("offline")
            .to_ascii_uppercase();
        let pct = view.and_then(|v| v.progress_pct);
        let stage_text = match pct {
            Some(p) => format!("{stage_label} {p}%"),
            None => stage_label,
        };
        let stage_w = (stage_text.chars().count() as f64 * 6.8).max(64.0);
        let t_stage = SceneText::new(
            "print_telemetry_stage",
            Rect::new(cursor_x, tele_rect.y, stage_w, tele_rect.height),
            &stage_text,
            11.0,
            true,
            theme.tokens.text,
            TextAlign::Left,
        )
        .with_z_layer(Z_PANEL);
        scene.push_text(t_stage);
        cursor_x += stage_w + 8.0;

        let bar_w = 80.0_f64.min((tele_rect.right() - cursor_x - 12.0).max(0.0));
        if bar_w >= 24.0 {
            let bar_h = 8.0;
            let bar_y = tele_rect.y + (tele_rect.height - bar_h) * 0.5;
            scene.push_quad(
                SceneQuad::new(
                    "print_progress_track",
                    "telemetry",
                    cursor_x,
                    bar_y,
                    bar_w,
                    bar_h,
                    theme.tokens.border,
                )
                .with_z_layer(Z_PANEL),
            );
            let fill_frac = f64::from(pct.unwrap_or(0).min(100)) / 100.0;
            let fill_w = (bar_w * fill_frac).max(0.0);
            if fill_w > 0.0 {
                scene.push_quad(
                    SceneQuad::new(
                        "print_progress_fill",
                        "telemetry",
                        cursor_x,
                        bar_y,
                        fill_w,
                        bar_h,
                        theme.tokens.accent,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
            cursor_x += bar_w + 14.0;
        }

        // Nozzle & bed temps
        if let Some(v) = view {
            let mut temp_parts = Vec::new();
            if let Some(noz) = v.nozzle_c {
                if let Some(tgt) = v.nozzle_target_c {
                    temp_parts.push(format!("NOZ {noz:.0}/{tgt:.0}C"));
                } else {
                    temp_parts.push(format!("NOZ {noz:.0}C"));
                }
            }
            if let Some(bed) = v.bed_c {
                if let Some(tgt) = v.bed_target_c {
                    temp_parts.push(format!("BED {bed:.0}/{tgt:.0}C"));
                } else {
                    temp_parts.push(format!("BED {bed:.0}C"));
                }
            }
            if !temp_parts.is_empty() && cursor_x + 40.0 < tele_rect.right() {
                let temp_str = temp_parts.join("  ");
                let temp_w = (temp_str.chars().count() as f64 * 6.6).max(40.0);
                let t_temp = SceneText::new(
                    "print_telemetry_temps",
                    Rect::new(cursor_x, tele_rect.y, temp_w, tele_rect.height),
                    &temp_str,
                    11.0,
                    false,
                    theme.tokens.muted,
                    TextAlign::Left,
                )
                .with_z_layer(Z_PANEL);
                scene.push_text(t_temp);
                cursor_x += temp_w + 14.0;
            }

            // AMS color swatches
            for slot in v.ams.iter().take(8) {
                if cursor_x + 14.0 >= tele_rect.right() - 8.0 {
                    break;
                }
                let swatch_size = 10.0;
                let swatch_y = tele_rect.y + (tele_rect.height - swatch_size) * 0.5;
                scene.push_quad(
                    SceneQuad::new(
                        format!("print_ams_swatch_{}", slot.slot),
                        "telemetry",
                        cursor_x,
                        swatch_y,
                        swatch_size,
                        swatch_size,
                        slot.color,
                    )
                    .with_border(theme.tokens.border, 1.0)
                    .with_z_layer(Z_PANEL),
                );
                cursor_x += swatch_size + 4.0;
                let mat_label = slot.material.as_str();
                if cursor_x + 28.0 < tele_rect.right() - 8.0 {
                    let mat_w = (mat_label.chars().count() as f64 * 6.0).max(20.0);
                    let t_mat = SceneText::new(
                        format!("print_ams_label_{}", slot.slot),
                        Rect::new(cursor_x, tele_rect.y, mat_w, tele_rect.height),
                        mat_label,
                        10.0,
                        false,
                        theme.tokens.muted,
                        TextAlign::Left,
                    )
                    .with_z_layer(Z_PANEL);
                    scene.push_text(t_mat);
                    cursor_x += mat_w + 8.0;
                }
            }
        }
    }
}

fn parse_hex_color(raw: &str) -> Option<ColorRgba> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() < 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(ColorRgba::rgb(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::PaletteRegistry;
    use crate::DisplayMode;

    fn encode_owor(width: u32, height: u32, timestamp_ms: u64, rgba: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(OWOR_HEADER_BYTES + rgba.len());
        buf.extend_from_slice(OWOR_MAGIC);
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&width.to_le_bytes());
        buf.extend_from_slice(&height.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&timestamp_ms.to_le_bytes());
        buf.extend_from_slice(rgba);
        buf
    }

    #[test]
    fn decode_owor_rgba8_frame_accepts_valid_and_rejects_corrupt() -> Result<(), &'static str> {
        let pixels = vec![255u8; 4 * 2 * 4];
        let raw = encode_owor(4, 2, 12345, &pixels);
        let decoded = decode_owor_rgba8_frame(&raw).ok_or("valid OWOR frame")?;
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 2);
        assert_eq!(decoded.timestamp_ms, 12345);
        assert_eq!(decoded.rgba.len(), 32);

        // Bad magic
        let mut bad_magic = raw.clone();
        bad_magic[0] = b'X';
        assert!(decode_owor_rgba8_frame(&bad_magic).is_none());

        // Truncated payload
        assert!(decode_owor_rgba8_frame(&raw[..raw.len() - 1]).is_none());

        // Zero dimensions
        let zero = encode_owor(0, 2, 0, &[]);
        assert!(decode_owor_rgba8_frame(&zero).is_none());
        Ok(())
    }

    #[test]
    fn print_view_state_parses_payload_and_formats_helper_summary() -> Result<(), &'static str> {
        let payload = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 42,
            "nozzle_c": 220.0,
            "nozzle_target_c": 220.0,
            "bed_c": 60.0,
            "bed_target_c": 60.0,
            "active_job": "benchy.3mf",
            "ams": [
                {"slot": 1, "material": "PLA", "color": "#FF5500"},
                {"slot": 2, "material": "PETG", "color": "#00AAFF"}
            ]
        });
        let obj = payload.as_object().ok_or("payload must be a JSON object")?;
        let view = PrintViewState::from_state_payload(obj).ok_or("valid print state")?;
        assert_eq!(view.session_id(), "print:x1c-lab");
        assert_eq!(
            view.helper_summary(),
            "print_device=Bambu X1C (printing) ams=[1:PLA(#FF5500),2:PETG(#00AAFF)] active_job=benchy.3mf"
        );
        Ok(())
    }

    #[test]
    fn extract_print_device_id_resolves_payload_and_key_variants() -> Result<(), &'static str> {
        let with_id = json!({ "device_id": "h2c-desk" });
        let with_id_obj = with_id.as_object().ok_or("object")?;
        let blank_id = json!({ "device_id": "   " });
        let blank_obj = blank_id.as_object().ok_or("object")?;

        assert_eq!(
            extract_print_device_id("print.x1c-lab", None).as_deref(),
            Some("x1c-lab")
        );
        assert_eq!(
            extract_print_device_id("print.x1c-lab", Some(with_id_obj)).as_deref(),
            Some("h2c-desk")
        );
        assert_eq!(
            extract_print_device_id("print.status", Some(with_id_obj)).as_deref(),
            Some("h2c-desk")
        );
        assert_eq!(
            extract_print_device_id("print.status.a1-mini", None).as_deref(),
            Some("a1-mini")
        );
        let blank_with_id = json!({ "device_id": "   ", "id": "a1-mini" });
        let blank_with_id_obj = blank_with_id.as_object().ok_or("object")?;
        let null_with_id = json!({ "device_id": null, "id": "p1s-lab" });
        let null_with_id_obj = null_with_id.as_object().ok_or("object")?;

        assert_eq!(
            extract_print_device_id("print.x1c-lab", Some(blank_obj)).as_deref(),
            Some("x1c-lab")
        );
        assert_eq!(
            extract_print_device_id("print.status", Some(blank_with_id_obj)).as_deref(),
            Some("a1-mini")
        );
        assert_eq!(
            extract_print_device_id("print.status", Some(null_with_id_obj)).as_deref(),
            Some("p1s-lab")
        );
        assert_eq!(extract_print_device_id("print.status", None), None);
        assert_eq!(extract_print_device_id("print.status ", None), None);
        assert_eq!(extract_print_device_id("print. status", None), None);
        assert_eq!(extract_print_device_id("print", None), None);
        Ok(())
    }

    #[test]
    fn append_print_center_scene_renders_sprite_in_boring_and_fun_and_offline_placeholder() {
        let reg = PaletteRegistry::new();
        let pane = Rect::new(300.0, 50.0, 800.0, 600.0);

        // 1. Offline placeholder (no camera frame)
        let boring_theme = reg.resolve(DisplayMode::Boring, "owo-dark", "cozy-desk", true);
        let mut scene_offline = RenderScene::new(
            1200,
            700,
            2.0,
            boring_theme.tokens.bg,
            boring_theme.skin.clone(),
            boring_theme.mode,
        );
        let mut hits = Vec::new();
        append_print_center_scene(pane, None, &boring_theme, &mut scene_offline, &mut hits);
        assert!(scene_offline
            .texts
            .iter()
            .any(|t| t.text == CAMERA_OFFLINE_PLACEHOLDER));
        assert!(scene_offline.sprites.is_empty());
        assert!(hits.iter().all(|h| h.kind.as_deref() != Some("button")));

        // 2. Live camera frame in both Boring and Fun modes
        let view = PrintViewState {
            device_name: "Bambu X1C".to_owned(),
            state: "printing".to_owned(),
            progress_pct: Some(65),
            nozzle_c: Some(215.0),
            bed_c: Some(60.0),
            ams: vec![PrintAmsSlot {
                slot: 1,
                material: "PLA".to_owned(),
                color_hex: "#FF0000".to_owned(),
                color: ColorRgba::rgb(255, 0, 0),
                remaining_pct: Some(80),
            }],
            camera_frame: Some(PrintCameraFrame {
                width: 16,
                height: 9,
                timestamp_ms: 1,
                rgba: Arc::new(vec![128u8; 16 * 9 * 4]),
            }),
            ..PrintViewState::default()
        };

        for mode in [DisplayMode::Boring, DisplayMode::Fun] {
            let theme = reg.resolve(mode, "owo-dark", "cozy-desk", true);
            let mut scene = RenderScene::new(
                1200,
                700,
                2.0,
                theme.tokens.bg,
                theme.skin.clone(),
                theme.mode,
            );
            let mut mode_hits = Vec::new();
            append_print_center_scene(pane, Some(&view), &theme, &mut scene, &mut mode_hits);
            assert!(
                scene.sprites.iter().any(|s| s.id == "print_camera_frame"),
                "expected print_camera_frame sprite in {mode:?} mode"
            );
            assert!(scene.quads.iter().any(|q| q.id == "print_progress_fill"));
            assert!(scene.quads.iter().any(|q| q.id == "print_ams_swatch_1"));
            assert!(scene.texts.iter().any(|t| t.id == "print_telemetry_temps"));
        }
    }

    #[test]
    fn print_shm_receiver_poll_frame_status_distinguishes_unchanged_valid_and_malformed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Seek as _, SeekFrom, Write as _};
        use std::os::unix::fs::PermissionsExt as _;

        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!("o458u-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let _guard = DirGuard(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let (writer, fd) = ShmRegion::create_unlinked(&dir, 4_096)?;

        let mut rx = PrintShmReceiver::new();
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Unchanged);
        rx.attach_shm_fd(&fd)?;
        assert!(rx.is_attached());
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Unchanged);

        let rgba = vec![0xABu8; 4 * 2 * 4];
        let valid = encode_owor(4, 2, 77_001, &rgba);
        writer.write_slot(&valid, 0)?;

        match rx.poll_frame_status() {
            PrintShmPoll::Frame(frame) => {
                assert_eq!(frame.width, 4);
                assert_eq!(frame.height, 2);
                assert_eq!(frame.timestamp_ms, 77_001);
                assert_eq!(frame.rgba.as_slice(), rgba.as_slice());
            }
            other => return Err(format!("expected valid OWOR frame, got {other:?}").into()),
        }
        // Same seqlock seq must not re-decode.
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Unchanged);

        // Corrupt OWOR payload must report Malformed (fail closed).
        writer.write_slot(b"BAD!corrupt_payload", 0)?;
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Malformed);

        // Corrupt SHM seqlock header (`payload_len > capacity`) must also fail closed as Malformed.
        let mut raw_file = std::fs::File::from(fd);
        raw_file.seek(SeekFrom::Start(0))?;
        let mut bad_hdr = [0u8; 16];
        bad_hdr[0..8].copy_from_slice(&100u64.to_le_bytes()); // even seq != last_seq
        bad_hdr[8..12].copy_from_slice(&999_999u32.to_le_bytes()); // payload_len > 4096
        raw_file.write_all(&bad_hdr)?;
        drop(raw_file);
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Malformed);

        rx.detach();
        assert!(!rx.is_attached());
        assert_eq!(rx.scratch.capacity(), 0);
        assert_eq!(rx.poll_frame_status(), PrintShmPoll::Unchanged);
        Ok(())
    }
}
