//! Canonical cross-product projection contracts for `print.status`, `mux.stage`,
//! and camera SHM/OWOR frame caps (`OwO-Workshop/owo-core#588`).
//!
//! Product-internal domain types stay in their owning crates (`CHARTER.md` §3/§10).
//! This module owns only genuine `>= 2`-product wire shapes.

use serde_json::{Map, Value, json};

use crate::MAX_STATE_PAYLOAD_BYTES;
use crate::owor::{MAX_OWOR_FRAMEBUFFER_BYTES, OWOR_HEADER_BYTES};
use crate::stream::{MAX_SHM_BYTES, SHM_HEADER_BYTES};

/// Canonical `print.status` / `mux.stage` StateTable payload budget (`4 KiB`).
pub const PRINT_STATUS_MAX_BYTES: usize = MAX_STATE_PAYLOAD_BYTES;

/// Default decoded camera frame size (`16 MiB`, 720p/1080p RGBA8).
pub const DEFAULT_CAMERA_FRAME_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Maximum legal camera frame payload: the OWOR RGBA8 framebuffer cap (`32 MiB`).
pub const MAX_CAMERA_FRAME_BYTES: usize = MAX_OWOR_FRAMEBUFFER_BYTES;

/// SHM mapping size Mux requests for a Print camera stream, including seqlock + OWOR headers.
pub const PRINT_CAMERA_SHM_REQUEST_BYTES: usize =
    SHM_HEADER_BYTES + OWOR_HEADER_BYTES + MAX_CAMERA_FRAME_BYTES;

const _: () = assert!(DEFAULT_CAMERA_FRAME_MAX_BYTES <= MAX_CAMERA_FRAME_BYTES);
const _: () = assert!(PRINT_CAMERA_SHM_REQUEST_BYTES <= MAX_SHM_BYTES);
const _: () =
    assert!(SHM_HEADER_BYTES + OWOR_HEADER_BYTES + MAX_CAMERA_FRAME_BYTES <= MAX_SHM_BYTES);

/// One AMS filament slot on the `print.status` wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintStatusAmsSlot {
    /// 1-based slot index.
    pub slot: u8,
    /// Filament material label.
    pub material: String,
    /// `#RRGGBB` color.
    pub color: String,
    /// Remaining filament percent when known.
    pub remaining_pct: Option<u8>,
}

/// One HMS alert on the `print.status` wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintStatusHmsAlert {
    /// Canonical `XXXX-XXXX-XXXX-XXXX` code.
    pub code: String,
    /// Severity label (`serious`, `fatal`, ...).
    pub severity: String,
    /// Optional human-readable message; shed first under the 4 KiB budget.
    pub message: Option<String>,
}

/// Typed `print.status` projection shared by `owo-print` and `owo-mux`.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintStatusProjection {
    /// Printer device id.
    pub device_id: String,
    /// Display name.
    pub device_name: String,
    /// Coarse state (`printing`, `paused`, `offline`, ...).
    pub state: String,
    /// Optional finer stage label.
    pub stage: Option<String>,
    /// Progress percent `0..=100`.
    pub progress_pct: Option<u8>,
    /// Current layer.
    pub layer_current: Option<u32>,
    /// Total layers.
    pub layer_total: Option<u32>,
    /// Remaining minutes.
    pub remaining_mins: Option<u32>,
    /// Nozzle temperature C.
    pub nozzle_c: Option<f32>,
    /// Nozzle target C.
    pub nozzle_target_c: Option<f32>,
    /// Bed temperature C.
    pub bed_c: Option<f32>,
    /// Bed target C.
    pub bed_target_c: Option<f32>,
    /// Active job name.
    pub active_job: Option<String>,
    /// AMS slots (max 16).
    pub ams: Vec<PrintStatusAmsSlot>,
    /// Non-zero printer error as 8-digit uppercase hex.
    pub print_error: Option<String>,
    /// HMS alerts.
    pub hms_alerts: Vec<PrintStatusHmsAlert>,
}

impl Default for PrintStatusProjection {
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
            print_error: None,
            hms_alerts: Vec::new(),
        }
    }
}

impl PrintStatusProjection {
    /// Parses a `print.status` payload, accepting historical aliases on ingest.
    #[must_use]
    pub fn from_map(payload: &Map<String, Value>) -> Self {
        let mut view = Self::default();
        if let Some(id) =
            non_empty_str(payload, "device_id").or_else(|| non_empty_str(payload, "id"))
        {
            view.device_id = id.to_owned();
        }
        if let Some(name) = payload
            .get("device_name")
            .or_else(|| payload.get("name"))
            .or_else(|| payload.get("printer"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            view.device_name = name.to_owned();
        } else if view.device_name == "Printer" && view.device_id != "default" {
            view.device_name = view.device_id.clone();
        }
        if let Some(state) = payload
            .get("state")
            .or_else(|| payload.get("status"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            view.state = state.to_owned();
        }
        if let Some(stage) = payload.get("stage").and_then(Value::as_str) {
            let trimmed = stage.trim();
            view.stage = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(pct) = payload
            .get("progress_pct")
            .or_else(|| payload.get("progress"))
            .and_then(Value::as_u64)
        {
            view.progress_pct = Some(u8::try_from(pct.min(100)).unwrap_or(100));
        }
        view.layer_current = payload
            .get("layer_current")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        view.layer_total = payload
            .get("layer_total")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        view.remaining_mins = payload
            .get("remaining_mins")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        view.nozzle_c = payload
            .get("nozzle_c")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        view.nozzle_target_c = payload
            .get("nozzle_target_c")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        view.bed_c = payload
            .get("bed_c")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        view.bed_target_c = payload
            .get("bed_target_c")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        if let Some(job_val) = payload.get("active_job").or_else(|| payload.get("job")) {
            view.active_job = match job_val {
                Value::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                _ => None,
            };
        }
        if let Some(ams_arr) = payload.get("ams").and_then(Value::as_array) {
            for (idx, item) in ams_arr.iter().take(16).enumerate() {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let slot = obj
                    .get("slot")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(u8::try_from(idx + 1).unwrap_or(1));
                let material = obj
                    .get("material")
                    .or_else(|| obj.get("type"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("PLA")
                    .to_owned();
                let color = obj
                    .get("color")
                    .or_else(|| obj.get("color_hex"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("#CCCCCC")
                    .to_owned();
                let remaining_pct = obj
                    .get("remaining_pct")
                    .and_then(Value::as_u64)
                    .map(|v| u8::try_from(v.min(100)).unwrap_or(100));
                view.ams.push(PrintStatusAmsSlot {
                    slot,
                    material,
                    color,
                    remaining_pct,
                });
            }
        }
        view.print_error = payload
            .get("print_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(alerts) = payload.get("hms_alerts").and_then(Value::as_array) {
            for item in alerts.iter().take(16) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(code) = obj
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let severity = obj
                    .get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let message = obj
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                view.hms_alerts.push(PrintStatusHmsAlert {
                    code: code.to_owned(),
                    severity,
                    message,
                });
            }
        }
        view
    }

    /// Serializes the canonical `print.status` object and applies the 4 KiB shed order.
    #[must_use]
    pub fn to_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert(
            "device_id".to_owned(),
            Value::String(self.device_id.clone()),
        );
        map.insert(
            "device_name".to_owned(),
            Value::String(self.device_name.clone()),
        );
        map.insert("state".to_owned(), Value::String(self.state.clone()));
        if let Some(stage) = &self.stage {
            map.insert("stage".to_owned(), Value::String(stage.clone()));
        }
        if let Some(pct) = self.progress_pct {
            map.insert("progress_pct".to_owned(), json!(pct));
        }
        if let Some(cur) = self.layer_current {
            map.insert("layer_current".to_owned(), json!(cur));
        }
        if let Some(tot) = self.layer_total {
            map.insert("layer_total".to_owned(), json!(tot));
        }
        if let Some(rem) = self.remaining_mins {
            map.insert("remaining_mins".to_owned(), json!(rem));
        }
        if let Some(v) = self.nozzle_c.filter(|v| v.is_finite()) {
            map.insert("nozzle_c".to_owned(), json!(v));
        }
        if let Some(v) = self.nozzle_target_c.filter(|v| v.is_finite()) {
            map.insert("nozzle_target_c".to_owned(), json!(v));
        }
        if let Some(v) = self.bed_c.filter(|v| v.is_finite()) {
            map.insert("bed_c".to_owned(), json!(v));
        }
        if let Some(v) = self.bed_target_c.filter(|v| v.is_finite()) {
            map.insert("bed_target_c".to_owned(), json!(v));
        }
        if let Some(job) = &self.active_job {
            map.insert("active_job".to_owned(), Value::String(job.clone()));
        }
        let ams: Vec<Value> = self
            .ams
            .iter()
            .take(16)
            .map(|slot| {
                let mut obj = Map::new();
                obj.insert("slot".to_owned(), json!(slot.slot));
                obj.insert("material".to_owned(), Value::String(slot.material.clone()));
                obj.insert("color".to_owned(), Value::String(slot.color.clone()));
                if let Some(rem) = slot.remaining_pct {
                    obj.insert("remaining_pct".to_owned(), json!(rem));
                }
                Value::Object(obj)
            })
            .collect();
        map.insert("ams".to_owned(), Value::Array(ams));
        if let Some(code) = &self.print_error {
            map.insert("print_error".to_owned(), Value::String(code.clone()));
        }
        if !self.hms_alerts.is_empty() {
            let alerts: Vec<Value> = self
                .hms_alerts
                .iter()
                .take(16)
                .map(|alert| {
                    let mut obj = Map::new();
                    obj.insert("code".to_owned(), Value::String(alert.code.clone()));
                    obj.insert("severity".to_owned(), Value::String(alert.severity.clone()));
                    if let Some(msg) = &alert.message {
                        obj.insert("message".to_owned(), Value::String(msg.clone()));
                    }
                    Value::Object(obj)
                })
                .collect();
            map.insert("hms_alerts".to_owned(), Value::Array(alerts));
        }
        shed_print_status_budget(&mut map);
        map
    }
}

/// Progressive 4 KiB shedding: AMS, then HMS messages, then HMS alerts, then active_job.
/// `print_error` is preserved.
pub fn shed_print_status_budget(map: &mut Map<String, Value>) {
    if exceeds_print_status_budget(map) {
        map.insert("ams".to_owned(), Value::Array(Vec::new()));
        if exceeds_print_status_budget(map) {
            if let Some(Value::Array(alerts)) = map.get_mut("hms_alerts") {
                for entry in alerts.iter_mut() {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.remove("message");
                    }
                }
            }
            if exceeds_print_status_budget(map) {
                map.remove("hms_alerts");
                if exceeds_print_status_budget(map) {
                    map.remove("active_job");
                }
            }
        }
    }
}

fn exceeds_print_status_budget(map: &Map<String, Value>) -> bool {
    serde_json::to_vec(map).map_or(true, |v| v.len() > PRINT_STATUS_MAX_BYTES)
}

/// Canonical `mux.stage` projection. Duplicate alias keys are never emitted.
#[derive(Debug, Clone, PartialEq)]
pub struct MuxStageProjection {
    /// Stage origin X in `coord_space`.
    pub x: i32,
    /// Stage origin Y in `coord_space`.
    pub y: i32,
    /// Stage width.
    pub width: i32,
    /// Stage height.
    pub height: i32,
    /// Active Mux session id.
    pub active_session_id: String,
    /// Active product service id (`osrs`, ...).
    pub active_service_id: Option<String>,
    /// Whether docking is enabled.
    pub dock_enabled: bool,
    /// Mux process id.
    pub mux_pid: u32,
    /// Mux window visible.
    pub mux_visible: bool,
    /// Mux or docked external app is frontmost.
    pub mux_frontmost: bool,
    /// Native fullscreen.
    pub native_fullscreen: bool,
    /// Modal overlay open.
    pub modal_overlay_open: bool,
    /// Backing scale factor.
    pub backing_scale: f64,
    /// Primary screen height in logical points.
    pub primary_screen_height: i32,
    /// Coordinate space token.
    pub coord_space: String,
}

impl MuxStageProjection {
    /// Serializes one canonical key per field.
    #[must_use]
    pub fn to_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("x".to_owned(), Value::from(self.x));
        map.insert("y".to_owned(), Value::from(self.y));
        map.insert("width".to_owned(), Value::from(self.width));
        map.insert("height".to_owned(), Value::from(self.height));
        map.insert(
            "active_session_id".to_owned(),
            Value::String(self.active_session_id.clone()),
        );
        map.insert(
            "active_service_id".to_owned(),
            match &self.active_service_id {
                Some(svc) => Value::String(svc.clone()),
                None => Value::Null,
            },
        );
        map.insert("dock_enabled".to_owned(), Value::Bool(self.dock_enabled));
        map.insert("mux_pid".to_owned(), Value::from(self.mux_pid));
        map.insert("mux_visible".to_owned(), Value::Bool(self.mux_visible));
        map.insert("mux_frontmost".to_owned(), Value::Bool(self.mux_frontmost));
        map.insert(
            "native_fullscreen".to_owned(),
            Value::Bool(self.native_fullscreen),
        );
        map.insert(
            "modal_overlay_open".to_owned(),
            Value::Bool(self.modal_overlay_open),
        );
        map.insert("backing_scale".to_owned(), json!(self.backing_scale));
        map.insert(
            "primary_screen_height".to_owned(),
            Value::from(self.primary_screen_height),
        );
        map.insert(
            "coord_space".to_owned(),
            Value::String(self.coord_space.clone()),
        );
        map
    }

    /// Parses canonical keys, accepting retired aliases on ingest only.
    #[must_use]
    pub fn from_map(payload: &Map<String, Value>) -> Self {
        let active_service_id = payload
            .get("active_service_id")
            .or_else(|| payload.get("selected_service"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let primary_screen_height = payload
            .get("primary_screen_height")
            .or_else(|| payload.get("primary_display_height"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let coord_space = payload
            .get("coord_space")
            .or_else(|| payload.get("coordinate_system"))
            .and_then(Value::as_str)
            .unwrap_or("top_left_logical")
            .to_owned();
        Self {
            x: json_i32(payload, "x"),
            y: json_i32(payload, "y"),
            width: json_i32(payload, "width"),
            height: json_i32(payload, "height"),
            active_session_id: payload
                .get("active_session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            active_service_id,
            dock_enabled: payload
                .get("dock_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            mux_pid: payload
                .get("mux_pid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
            mux_visible: payload
                .get("mux_visible")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            mux_frontmost: payload
                .get("mux_frontmost")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            native_fullscreen: payload
                .get("native_fullscreen")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            modal_overlay_open: payload
                .get("modal_overlay_open")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            backing_scale: payload
                .get("backing_scale")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(1.0),
            primary_screen_height,
            coord_space,
        }
    }
}

fn non_empty_str<'a>(payload: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn json_i32(payload: &Map<String, Value>, field: &str) -> i32 {
    payload
        .get(field)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn print_status_round_trip_keeps_print_error_and_hms_alerts() -> Result<(), &'static str> {
        let payload = json!({
            "device_id": "h2c-lab",
            "device_name": "Bambu H2C",
            "state": "paused",
            "print_error": "05008051",
            "hms_alerts": [{
                "code": "0300-0100-0001-0007",
                "severity": "serious",
                "message": "HMS"
            }]
        });
        let parsed = PrintStatusProjection::from_map(payload.as_object().ok_or("object")?);
        assert_eq!(parsed.print_error.as_deref(), Some("05008051"));
        assert_eq!(parsed.hms_alerts.len(), 1);
        assert_eq!(parsed.hms_alerts[0].code, "0300-0100-0001-0007");
        let encoded = parsed.to_map();
        assert_eq!(encoded.get("print_error"), Some(&json!("05008051")));
        assert_eq!(
            encoded["hms_alerts"][0]["code"],
            json!("0300-0100-0001-0007")
        );
        let again = PrintStatusProjection::from_map(&encoded);
        assert_eq!(again.print_error, parsed.print_error);
        assert_eq!(again.hms_alerts, parsed.hms_alerts);
        Ok(())
    }

    #[test]
    fn mux_stage_emits_canonical_keys_once() {
        let snap = MuxStageProjection {
            x: 300,
            y: 120,
            width: 840,
            height: 620,
            active_session_id: "osrs:main".to_owned(),
            active_service_id: Some("osrs".to_owned()),
            dock_enabled: true,
            mux_pid: 1234,
            mux_visible: true,
            mux_frontmost: true,
            native_fullscreen: false,
            modal_overlay_open: false,
            backing_scale: 2.0,
            primary_screen_height: 982,
            coord_space: "top_left_logical".to_owned(),
        };
        let map = snap.to_map();
        assert_eq!(map.get("active_service_id"), Some(&json!("osrs")));
        assert_eq!(map.get("primary_screen_height"), Some(&json!(982)));
        assert_eq!(map.get("coord_space"), Some(&json!("top_left_logical")));
        assert!(map.get("selected_service").is_none());
        assert!(map.get("primary_display_height").is_none());
        assert!(map.get("coordinate_system").is_none());
        let parsed = MuxStageProjection::from_map(&map);
        assert_eq!(parsed.active_service_id.as_deref(), Some("osrs"));
        assert_eq!(parsed.primary_screen_height, 982);
        assert_eq!(parsed.coord_space, "top_left_logical");
    }

    #[test]
    fn camera_caps_fit_shm_and_owor() {
        const {
            assert!(MAX_CAMERA_FRAME_BYTES <= MAX_OWOR_FRAMEBUFFER_BYTES);
            assert!(PRINT_CAMERA_SHM_REQUEST_BYTES <= MAX_SHM_BYTES);
        }
        assert_eq!(MAX_CAMERA_FRAME_BYTES, 32 * 1024 * 1024);
    }
}
