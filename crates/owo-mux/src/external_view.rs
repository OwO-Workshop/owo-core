//! Generic docked `SessionKind::ExternalApp` center-pane backdrop, `30px` telemetry strip,
//! `osrs.session` / external-app `StateTable` projection, and `mux.stage` multi-monitor
//! Cocoa-to-AWT logical coordinate conversion (`OwO-Workshop/owo-core#553`).

use owo_ctl::{LayoutRect, MAX_STATE_PAYLOAD_BYTES};
use serde_json::{json, Map, Value};

use crate::palette::ResolvedTheme;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL,
};
use crate::terminal_pane::{main_frame_rect, telemetry_frame_rect};

/// Maximum JSON payload size accepted for external-app `StateTable` deltas (`4 KiB`).
pub const EXTERNAL_STATE_MAX_BYTES: usize = MAX_STATE_PAYLOAD_BYTES;

/// Maximum simultaneous external-app session views tracked in `owo-mux`.
pub const MAX_EXTERNAL_VIEWS: usize = 32;

/// Hit-test ID for the docked external-app center-pane stage backdrop.
pub const EXTERNAL_VIEWPORT_HIT_ID: &str = "external_viewport";

/// Canonical `owod` `StateTable` key published by `owo-mux` for docked stage bounds.
pub const MUX_STAGE_STATE_KEY: &str = "mux.stage";

/// Canonical coordinate space identifier for Java AWT / CoreGraphics top-left logical points.
pub const COORD_SPACE_TOP_LEFT_LOGICAL: &str = "top_left_logical";

/// Canonical `owod` `StateTable` key published by `owo-osrsd`.
pub const OSRS_SESSION_STATE_KEY: &str = "osrs.session";

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c == ' ' || (!c.is_control() && c != '\u{7f}'))
        .collect();
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

fn payload_non_empty_str<'a>(payload: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Top-left logical screen rectangle (Java AWT / CoreGraphics global coordinate space).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StageRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Bottom-left Cocoa global screen rectangle (`NSWindow.convertRectToScreen:`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CocoaRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn round_clamp_i32(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Converts a Cocoa global bottom-left logical rectangle into Java AWT / CoreGraphics top-left
/// logical screen coordinates using `primary_screen_height` (`NSScreen.screens[0].frame.size.height`,
/// NEVER `[window screen]`).
///
/// Works identically across primary, secondary-right, secondary-above (negative `y`),
/// secondary-below, and mixed-DPI multi-monitor topologies because both Cocoa screen coordinates
/// and Java AWT `Frame.setBounds` operate in logical points.
#[must_use]
pub fn cocoa_rect_to_top_left_logical(cocoa: CocoaRect, primary_screen_height: f64) -> StageRect {
    if !cocoa.x.is_finite()
        || !cocoa.y.is_finite()
        || !cocoa.width.is_finite()
        || !cocoa.height.is_finite()
        || !primary_screen_height.is_finite()
    {
        return StageRect::default();
    }
    let width_f = cocoa.width.max(0.0);
    let height_f = cocoa.height.max(0.0);
    let top_left_y = primary_screen_height - (cocoa.y + height_f);
    StageRect {
        x: round_clamp_i32(cocoa.x),
        y: round_clamp_i32(top_left_y),
        width: round_clamp_i32(width_f).max(0),
        height: round_clamp_i32(height_f).max(0),
    }
}

/// Converts a top-left logical `OwoMuxView` rectangle into a Cocoa bottom-left screen rectangle
/// given the view height and the content view's bottom-left Cocoa screen origin.
#[must_use]
pub fn view_rect_to_cocoa_screen_rect(
    view_top_left: Rect,
    view_height: f64,
    content_screen_origin: (f64, f64),
) -> CocoaRect {
    if !view_top_left.x.is_finite()
        || !view_top_left.y.is_finite()
        || !view_top_left.width.is_finite()
        || !view_top_left.height.is_finite()
        || !view_height.is_finite()
        || !content_screen_origin.0.is_finite()
        || !content_screen_origin.1.is_finite()
    {
        return CocoaRect::default();
    }
    let width = view_top_left.width.max(0.0);
    let height = view_top_left.height.max(0.0);
    let view_bottom_y = view_height - (view_top_left.y + height);
    CocoaRect {
        x: content_screen_origin.0 + view_top_left.x,
        y: content_screen_origin.1 + view_bottom_y,
        width,
        height,
    }
}

/// Host window telemetry supplied by macOS AppKit (`main.rs`) for coalesced `mux.stage` publishing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowStageTelemetry {
    pub stage_rect: StageRect,
    pub mux_visible: bool,
    pub window_is_key: bool,
    pub frontmost_pid: Option<u32>,
    pub native_fullscreen: bool,
    pub backing_scale: f64,
    pub primary_screen_height: i32,
}

impl Default for WindowStageTelemetry {
    fn default() -> Self {
        Self {
            stage_rect: StageRect::default(),
            mux_visible: true,
            window_is_key: false,
            frontmost_pid: None,
            native_fullscreen: false,
            backing_scale: 1.0,
            primary_screen_height: 0,
        }
    }
}

/// Computes `mux_frontmost` counting both `owo-mux` itself and the active external-app PID.
#[must_use]
pub fn compute_mux_frontmost(
    mux_pid: u32,
    active_external_pid: Option<u32>,
    frontmost_pid: Option<u32>,
    window_is_key: bool,
) -> bool {
    if let Some(front) = frontmost_pid.filter(|&p| p > 0) {
        if front == mux_pid {
            return true;
        }
        if let Some(ext_pid) = active_external_pid.filter(|&p| p > 0) {
            if front == ext_pid {
                return true;
            }
        }
        return false;
    }
    window_is_key
}

/// Coalesced `mux.stage` `StateTable` payload published by `owo-mux`.
#[derive(Debug, Clone)]
pub struct MuxStageSnapshot {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub active_session_id: String,
    pub active_service_id: Option<String>,
    pub mux_pid: u32,
    pub mux_visible: bool,
    pub mux_frontmost: bool,
    pub native_fullscreen: bool,
    pub modal_overlay_open: bool,
    pub backing_scale: f64,
    pub primary_screen_height: i32,
    pub coord_space: &'static str,
}

impl PartialEq for MuxStageSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.x == other.x
            && self.y == other.y
            && self.width == other.width
            && self.height == other.height
            && self.active_session_id == other.active_session_id
            && self.active_service_id == other.active_service_id
            && self.mux_pid == other.mux_pid
            && self.mux_visible == other.mux_visible
            && self.mux_frontmost == other.mux_frontmost
            && self.native_fullscreen == other.native_fullscreen
            && self.modal_overlay_open == other.modal_overlay_open
            && (self.backing_scale - other.backing_scale).abs() < 1e-4
            && self.primary_screen_height == other.primary_screen_height
            && self.coord_space == other.coord_space
    }
}

impl Eq for MuxStageSnapshot {}

impl MuxStageSnapshot {
    /// Builds a [`MuxStageSnapshot`] from host window telemetry and live shell state.
    #[must_use]
    pub fn build(
        window: WindowStageTelemetry,
        active_session_id: String,
        active_service_id: Option<String>,
        active_external_pid: Option<u32>,
        mux_pid: u32,
        modal_overlay_open: bool,
    ) -> Self {
        let backing_scale = if window.backing_scale.is_finite() && window.backing_scale > 0.0 {
            (window.backing_scale * 100.0).round() / 100.0
        } else {
            1.0
        };
        let mux_frontmost = compute_mux_frontmost(
            mux_pid,
            active_external_pid,
            window.frontmost_pid,
            window.window_is_key,
        );
        Self {
            x: window.stage_rect.x,
            y: window.stage_rect.y,
            width: window.stage_rect.width.max(0),
            height: window.stage_rect.height.max(0),
            active_session_id,
            active_service_id,
            mux_pid,
            mux_visible: window.mux_visible,
            mux_frontmost,
            native_fullscreen: window.native_fullscreen,
            modal_overlay_open,
            backing_scale,
            primary_screen_height: window.primary_screen_height.max(0),
            coord_space: COORD_SPACE_TOP_LEFT_LOGICAL,
        }
    }

    /// Serializes `mux.stage` to a `StateTable` JSON object compatible with both the canonical
    /// `owo-core` contract (`coord_space`, `primary_screen_height`, `active_service_id`, ...)
    /// and `owo-osrs`'s `StageSnapshot.java` (`selected_service`, `coordinate_system`,
    /// `primary_display_height`, `dock_enabled`).
    #[must_use]
    pub fn to_state_payload(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("x".to_owned(), Value::from(self.x));
        map.insert("y".to_owned(), Value::from(self.y));
        map.insert("width".to_owned(), Value::from(self.width));
        map.insert("height".to_owned(), Value::from(self.height));
        map.insert(
            "active_session_id".to_owned(),
            Value::String(self.active_session_id.clone()),
        );
        let svc_val = match &self.active_service_id {
            Some(svc) => Value::String(svc.clone()),
            None => Value::Null,
        };
        map.insert("active_service_id".to_owned(), svc_val.clone());
        map.insert("selected_service".to_owned(), svc_val);
        map.insert("dock_enabled".to_owned(), Value::Bool(true));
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
        map.insert("backing_scale".to_owned(), Value::from(self.backing_scale));
        map.insert(
            "primary_screen_height".to_owned(),
            Value::from(self.primary_screen_height),
        );
        map.insert(
            "primary_display_height".to_owned(),
            Value::from(self.primary_screen_height),
        );
        map.insert(
            "coord_space".to_owned(),
            Value::String(self.coord_space.to_owned()),
        );
        map.insert(
            "coordinate_system".to_owned(),
            Value::String(self.coord_space.to_owned()),
        );
        map
    }
}

/// Live external GUI app session projection hydrated from `StateTable` (e.g. `osrs.session`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAppViewState {
    pub session_id: String,
    pub service_id: String,
    pub title: String,
    pub pid: u32,
    pub running: bool,
    pub bridge_connected: bool,
    pub state: String,
    pub subtitle: String,
    pub needs_attention: bool,
    pub attention_reason: Option<String>,
    pub game_state: Option<String>,
    pub world: Option<u32>,
    pub docked: bool,
    pub updated_at_unix_ms: u64,
}

impl Default for ExternalAppViewState {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            service_id: String::new(),
            title: "External App".to_owned(),
            pid: 0,
            running: false,
            bridge_connected: false,
            state: "stopped".to_owned(),
            subtitle: String::new(),
            needs_attention: false,
            attention_reason: None,
            game_state: None,
            world: None,
            docked: false,
            updated_at_unix_ms: 0,
        }
    }
}

impl ExternalAppViewState {
    /// Parses a bounded (`<= 4 KiB`) external-app `StateTable` JSON payload (matching
    /// `owo-osrs` `OsrsSessionState`).
    #[must_use]
    pub fn from_state_payload(default_service_id: &str, payload: &Map<String, Value>) -> Option<Self> {
        let serialized_len = serde_json::to_vec(payload).ok()?.len();
        if serialized_len > EXTERNAL_STATE_MAX_BYTES {
            return None;
        }
        let service_id = payload_non_empty_str(payload, "service_id")
            .unwrap_or(default_service_id)
            .trim()
            .to_ascii_lowercase();
        if service_id.is_empty() {
            return None;
        }
        let mut view = Self {
            session_id: format!("{service_id}:main"),
            service_id,
            ..Self::default()
        };
        view.apply_payload(payload);
        Some(view)
    }

    /// Applies an incremental or full `osrs.session` (or generic external-app) `StateTable` payload.
    pub fn apply_payload(&mut self, payload: &Map<String, Value>) {
        if let Some(sid) = payload_non_empty_str(payload, "session_id") {
            self.session_id = sanitize_single_line(sid, 128);
        }
        if let Some(svc) = payload_non_empty_str(payload, "service_id") {
            self.service_id = sanitize_single_line(&svc.to_ascii_lowercase(), 64);
        }
        if let Some(title) = payload_non_empty_str(payload, "title")
            .or_else(|| payload_non_empty_str(payload, "name"))
        {
            self.title = sanitize_single_line(title, 128);
        }
        if let Some(pid) = payload
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        {
            self.pid = pid;
        }
        if let Some(running) = payload.get("running").and_then(Value::as_bool) {
            self.running = running;
        }
        if let Some(connected) = payload.get("bridge_connected").and_then(Value::as_bool) {
            self.bridge_connected = connected;
        }
        if let Some(state) = payload_non_empty_str(payload, "state")
            .or_else(|| payload_non_empty_str(payload, "status"))
        {
            self.state = sanitize_single_line(&state.to_ascii_lowercase(), 64);
        }
        if let Some(sub_val) = payload.get("subtitle") {
            self.subtitle = match sub_val {
                Value::String(s) => sanitize_single_line(s.trim(), 256),
                Value::Null => String::new(),
                _ => self.subtitle.clone(),
            };
        }
        if let Some(attn) = payload.get("needs_attention").and_then(Value::as_bool) {
            self.needs_attention = attn;
        }
        if let Some(reason_val) = payload.get("attention_reason") {
            self.attention_reason = match reason_val {
                Value::String(s) => {
                    let clean = sanitize_single_line(s.trim(), 256);
                    (!clean.is_empty()).then_some(clean)
                }
                Value::Null => None,
                _ => self.attention_reason.clone(),
            };
        }
        if !self.needs_attention {
            self.attention_reason = None;
        }
        if let Some(gs_val) = payload.get("game_state") {
            self.game_state = match gs_val {
                Value::String(s) => {
                    let clean = sanitize_single_line(s.trim(), 64);
                    (!clean.is_empty()).then_some(clean)
                }
                Value::Null => None,
                _ => self.game_state.clone(),
            };
        }
        if let Some(world_val) = payload.get("world") {
            self.world = match world_val {
                Value::Number(n) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
                Value::Null => None,
                _ => self.world,
            };
        }
        if let Some(docked) = payload.get("docked").and_then(Value::as_bool) {
            self.docked = docked;
        }
        if let Some(ts) = payload.get("updated_at_unix_ms").and_then(Value::as_u64) {
            self.updated_at_unix_ms = ts;
        }
    }

    /// Returns `true` when this external app has an active or attention-worthy session tile.
    #[must_use]
    pub fn is_live_tile(&self) -> bool {
        self.running
            || self.bridge_connected
            || matches!(
                self.state.trim().to_ascii_lowercase().as_str(),
                "launching" | "running" | "stopping" | "error" | "attn" | "needs_attention"
            )
    }

    /// Returns the left-rail status string (`"error"`, `"attn"`, or lifecycle state).
    #[must_use]
    pub fn rail_state_tag(&self) -> &str {
        if self.state.eq_ignore_ascii_case("error") || self.state.eq_ignore_ascii_case("failed") {
            "error"
        } else if self.needs_attention {
            "attn"
        } else if !self.state.is_empty() {
            self.state.as_str()
        } else if self.running {
            "running"
        } else {
            "stopped"
        }
    }

    /// Returns the subtitle shown in the `<host> · <workspace>` left-rail tile.
    #[must_use]
    pub fn rail_subtitle(&self) -> String {
        if !self.subtitle.is_empty() {
            return self.subtitle.clone();
        }
        if let Some(ref reason) = self.attention_reason {
            return reason.clone();
        }
        if let Some(world) = self.world {
            return format!("World {world}");
        }
        self.rail_state_tag().to_owned()
    }

    /// Compact single-line summary for the right-hand helper workspace summary.
    #[must_use]
    pub fn helper_summary(&self) -> String {
        let mut parts = vec![format!(
            "external_app={} ({}) state={}",
            self.service_id, self.title, self.state
        )];
        if self.pid > 0 {
            parts.push(format!("pid={}", self.pid));
        }
        if let Some(world) = self.world {
            parts.push(format!("world={world}"));
        }
        if let Some(ref gs) = self.game_state {
            parts.push(format!("game_state={gs}"));
        }
        if self.docked {
            parts.push("docked=true".to_owned());
        }
        if self.needs_attention {
            parts.push("needs_attention=true".to_owned());
        }
        parts.join(" ")
    }

    /// Compact JSON representation for `buddy` `workspace_context`.
    #[must_use]
    pub fn helper_context_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "service_id": self.service_id,
            "title": self.title,
            "pid": self.pid,
            "running": self.running,
            "bridge_connected": self.bridge_connected,
            "state": self.state,
            "subtitle": self.subtitle,
            "needs_attention": self.needs_attention,
            "attention_reason": self.attention_reason,
            "game_state": self.game_state,
            "world": self.world,
            "docked": self.docked,
        })
    }
}

/// Appends the biome-matched `SessionKind::ExternalApp` center-pane backdrop and `30px` bottom
/// telemetry strip (`SceneQuad` + `SceneText` only; zero buttons, zero menus, zero forms).
pub fn append_external_center_scene(
    pane: Rect,
    view: Option<&ExternalAppViewState>,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let main_rect = main_frame_rect(pane);
    let tele_rect = telemetry_frame_rect(pane);

    // 1. Clean biome-matched stage backdrop (the docked external window floats directly over this rect).
    if main_rect.width > 0.0 && main_rect.height > 0.0 {
        hit_rects.push(LayoutRect {
            id: EXTERNAL_VIEWPORT_HIT_ID.to_owned(),
            kind: Some("viewport".to_owned()),
            x: main_rect.x,
            y: main_rect.y,
            width: main_rect.width,
            height: main_rect.height,
            extra: Default::default(),
        });
        scene.push_quad(
            SceneQuad::new(
                "external_viewport_bg",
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

        let (headline, detail, headline_color) = match view {
            Some(v) if v.state.eq_ignore_ascii_case("error") => (
                format!("{} — Launch Error", v.title),
                v.attention_reason
                    .clone()
                    .or_else(|| (!v.subtitle.is_empty()).then(|| v.subtitle.clone()))
                    .unwrap_or_else(|| "External app reported an error".to_owned()),
                theme.tokens.err,
            ),
            Some(v) if v.state.eq_ignore_ascii_case("launching") => (
                format!("Launching {}…", v.title),
                if v.subtitle.is_empty() {
                    "Waiting for external window to dock into stage".to_owned()
                } else {
                    v.subtitle.clone()
                },
                theme.tokens.accent,
            ),
            Some(v) if v.state.eq_ignore_ascii_case("stopping") => (
                format!("Closing {}…", v.title),
                v.subtitle.clone(),
                theme.tokens.muted,
            ),
            Some(v) if v.docked => (
                v.title.clone(),
                "Docked · Click stage to focus external window".to_owned(),
                theme.tokens.muted,
            ),
            Some(v) if v.running => (
                v.title.clone(),
                if v.bridge_connected {
                    "Running · Click stage to bring external window to front".to_owned()
                } else {
                    "Running · Waiting for bridge docking sync".to_owned()
                },
                theme.tokens.muted,
            ),
            Some(v) => (
                v.title.clone(),
                "External app stopped — press ⌘N×2 to launch".to_owned(),
                theme.tokens.muted,
            ),
            None => (
                "External App".to_owned(),
                "Waiting for external app session state".to_owned(),
                theme.tokens.muted,
            ),
        };

        let center_y = main_rect.y + (main_rect.height * 0.5) - 18.0;
        scene.push_text(
            SceneText::new(
                "external_viewport_title",
                Rect::new(main_rect.x + 16.0, center_y, (main_rect.width - 32.0).max(0.0), 20.0),
                &headline,
                13.0,
                true,
                headline_color,
                TextAlign::Center,
            )
            .with_z_layer(Z_PANEL),
        );
        if !detail.is_empty() {
            scene.push_text(
                SceneText::new(
                    "external_viewport_detail",
                    Rect::new(
                        main_rect.x + 16.0,
                        center_y + 22.0,
                        (main_rect.width - 32.0).max(0.0),
                        18.0,
                    ),
                    &detail,
                    11.0,
                    false,
                    theme.tokens.muted,
                    TextAlign::Center,
                )
                .with_z_layer(Z_PANEL),
            );
        }
    }

    // 2. 30px bottom telemetry strip matching the active minimal/pixel biome.
    if tele_rect.width > 0.0 && tele_rect.height > 0.0 {
        scene.push_quad(
            SceneQuad::new(
                "external_telemetry_bg",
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

        let service_label = view
            .map(|v| v.service_id.to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "APP".to_owned());
        let service_w = (service_label.chars().count() as f64 * 7.0).max(36.0);
        scene.push_text(
            SceneText::new(
                "external_telemetry_service",
                Rect::new(cursor_x, tele_rect.y, service_w, tele_rect.height),
                &service_label,
                11.0,
                true,
                theme.tokens.text,
                TextAlign::Left,
            )
            .with_z_layer(Z_PANEL),
        );
        cursor_x += service_w + 10.0;

        let (status_label, status_color): (&str, ColorRgba) = match view {
            Some(v) if v.state.eq_ignore_ascii_case("error") => ("ERROR", theme.tokens.err),
            Some(v) if v.needs_attention => ("ATTN", theme.tokens.warn),
            Some(v) if v.docked => ("DOCKED", theme.tokens.ok),
            Some(v) if v.state.eq_ignore_ascii_case("launching") => {
                ("LAUNCHING", theme.tokens.accent)
            }
            Some(v) if v.state.eq_ignore_ascii_case("stopping") => ("STOPPING", theme.tokens.muted),
            Some(v) if v.running => ("RUNNING", theme.tokens.ok),
            _ => ("STOPPED", theme.tokens.muted),
        };
        let status_w = (status_label.chars().count() as f64 * 6.8).max(48.0);
        if cursor_x + status_w < tele_rect.right() - 8.0 {
            scene.push_text(
                SceneText::new(
                    "external_telemetry_status",
                    Rect::new(cursor_x, tele_rect.y, status_w, tele_rect.height),
                    status_label,
                    11.0,
                    true,
                    status_color,
                    TextAlign::Left,
                )
                .with_z_layer(Z_PANEL),
            );
            cursor_x += status_w + 12.0;
        }

        if let Some(v) = view {
            let mut meta_parts = Vec::new();
            if let Some(world) = v.world {
                meta_parts.push(format!("W{world}"));
            }
            if let Some(ref gs) = v.game_state {
                meta_parts.push(gs.clone());
            }
            if let Some(ref reason) = v.attention_reason {
                meta_parts.push(reason.clone());
            } else if !v.subtitle.is_empty() {
                meta_parts.push(v.subtitle.clone());
            }
            let right_reserve = if v.pid > 0 { 84.0 } else { 10.0 };
            let avail_w = (tele_rect.right() - right_reserve - cursor_x).max(0.0);
            if !meta_parts.is_empty() && avail_w >= 48.0 {
                let meta_str = meta_parts.join(" · ");
                scene.push_text(
                    SceneText::new(
                        "external_telemetry_meta",
                        Rect::new(cursor_x, tele_rect.y, avail_w, tele_rect.height),
                        &meta_str,
                        11.0,
                        false,
                        theme.tokens.muted,
                        TextAlign::Left,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }

            if v.pid > 0 && tele_rect.width >= 180.0 {
                let pid_label = format!("PID {}", v.pid);
                scene.push_text(
                    SceneText::new(
                        "external_telemetry_pid",
                        Rect::new(tele_rect.right() - 80.0, tele_rect.y, 70.0, tele_rect.height),
                        &pid_label,
                        10.5,
                        false,
                        theme.tokens.muted,
                        TextAlign::Right,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::PaletteRegistry;
    use owo_packs::ChromeStyle;

    #[test]
    fn cocoa_to_top_left_logical_handles_all_five_display_topologies() {
        // 1. Primary monitor (1440 x 900): stage 80pt below top, height 600 -> Cocoa y = 900 - 80 - 600 = 220.
        let primary = cocoa_rect_to_top_left_logical(
            CocoaRect {
                x: 280.0,
                y: 220.0,
                width: 900.0,
                height: 600.0,
            },
            900.0,
        );
        assert_eq!(
            primary,
            StageRect {
                x: 280,
                y: 80,
                width: 900,
                height: 600
            }
        );

        // 2. Secondary monitor to the right (primary 1440x900, right 2560x1440 aligned at top -> Cocoa origin y=-540).
        let right = cocoa_rect_to_top_left_logical(
            CocoaRect {
                x: 1700.0,
                y: 120.0,
                width: 1000.0,
                height: 700.0,
            },
            900.0,
        );
        assert_eq!(
            right,
            StageRect {
                x: 1700,
                y: 80,
                width: 1000,
                height: 700
            }
        );

        // 3. Secondary monitor ABOVE primary (primary 1440x900, upper 1920x1080 at Cocoa y in [900..1980]) -> negative y!
        let above = cocoa_rect_to_top_left_logical(
            CocoaRect {
                x: 200.0,
                y: 1100.0,
                width: 800.0,
                height: 600.0,
            },
            900.0,
        );
        assert_eq!(
            above,
            StageRect {
                x: 200,
                y: -800,
                width: 800,
                height: 600
            }
        );

        // 4. Secondary monitor BELOW primary (primary 1440x900, lower 1920x1080 at Cocoa y in [-1080..0]).
        let below = cocoa_rect_to_top_left_logical(
            CocoaRect {
                x: 100.0,
                y: -700.0,
                width: 800.0,
                height: 500.0,
            },
            900.0,
        );
        assert_eq!(
            below,
            StageRect {
                x: 100,
                y: 1100,
                width: 800,
                height: 500
            }
        );

        // 5. Mixed DPI (primary Retina 2.0x logical 1512x982, secondary 1.0x logical 2560x1440 on right).
        // Cocoa and Java AWT both use logical points; primary_screen_height (982) converts cleanly regardless of scale.
        let mixed_dpi_rect = cocoa_rect_to_top_left_logical(
            CocoaRect {
                x: 1800.0,
                y: 182.0,
                width: 960.0,
                height: 700.0,
            },
            982.0,
        );
        let snap = MuxStageSnapshot::build(
            WindowStageTelemetry {
                stage_rect: mixed_dpi_rect,
                mux_visible: true,
                window_is_key: true,
                frontmost_pid: Some(4242),
                native_fullscreen: false,
                backing_scale: 1.0,
                primary_screen_height: 982,
            },
            "osrs:main".to_owned(),
            Some("osrs".to_owned()),
            Some(9999),
            4242,
            false,
        );
        assert_eq!(snap.x, 1800);
        assert_eq!(snap.y, 100);
        assert_eq!(snap.width, 960);
        assert_eq!(snap.height, 700);
        assert_eq!(snap.backing_scale, 1.0);
        assert_eq!(snap.primary_screen_height, 982);
        assert_eq!(snap.coord_space, "top_left_logical");
    }

    #[test]
    fn mux_stage_payload_matches_core_and_stage_snapshot_java_contract() {
        let snap = MuxStageSnapshot::build(
            WindowStageTelemetry {
                stage_rect: StageRect {
                    x: 300,
                    y: 120,
                    width: 840,
                    height: 620,
                },
                mux_visible: true,
                window_is_key: false,
                frontmost_pid: Some(7777),
                native_fullscreen: false,
                backing_scale: 2.0,
                primary_screen_height: 982,
            },
            "osrs:main".to_owned(),
            Some("osrs".to_owned()),
            Some(7777),
            1234,
            false,
        );
        assert!(
            snap.mux_frontmost,
            "active external app PID must count toward mux_frontmost"
        );
        let map = snap.to_state_payload();
        assert_eq!(map["x"], json!(300));
        assert_eq!(map["y"], json!(120));
        assert_eq!(map["width"], json!(840));
        assert_eq!(map["height"], json!(620));
        assert_eq!(map["active_session_id"], json!("osrs:main"));
        assert_eq!(map["active_service_id"], json!("osrs"));
        assert_eq!(map["selected_service"], json!("osrs"));
        assert_eq!(map["dock_enabled"], json!(true));
        assert_eq!(map["mux_pid"], json!(1234));
        assert_eq!(map["mux_visible"], json!(true));
        assert_eq!(map["mux_frontmost"], json!(true));
        assert_eq!(map["native_fullscreen"], json!(false));
        assert_eq!(map["modal_overlay_open"], json!(false));
        assert_eq!(map["backing_scale"], json!(2.0));
        assert_eq!(map["primary_screen_height"], json!(982));
        assert_eq!(map["primary_display_height"], json!(982));
        assert_eq!(map["coord_space"], json!("top_left_logical"));
        assert_eq!(map["coordinate_system"], json!("top_left_logical"));
    }

    #[test]
    fn external_app_view_hydrates_osrs_session_and_renders_backdrop_with_30px_strip(
    ) -> Result<(), &'static str> {
        let payload = json!({
            "session_id": "osrs:main",
            "title": "Old School RuneScape",
            "service_id": "osrs",
            "pid": 54321,
            "running": true,
            "bridge_connected": true,
            "state": "running",
            "subtitle": "World 330 - GE",
            "needs_attention": true,
            "attention_reason": "Idle notification",
            "game_state": "LOGGED_IN",
            "world": 330,
            "docked": true,
            "updated_at_unix_ms": 1_700_000_000_000u64,
        });
        let obj = payload.as_object().ok_or("expected json object")?;
        let view = ExternalAppViewState::from_state_payload("osrs", obj)
            .ok_or("expected valid osrs payload")?;
        assert_eq!(view.session_id, "osrs:main");
        assert_eq!(view.service_id, "osrs");
        assert_eq!(view.pid, 54321);
        assert!(view.is_live_tile());
        assert_eq!(view.rail_state_tag(), "attn");

        let reg = PaletteRegistry::new();
        let pane = Rect::new(280.0, 48.0, 860.0, 650.0);
        for style in [ChromeStyle::Minimal, ChromeStyle::Pixel] {
            let mut theme = reg.resolve("slate-dark");
            theme.chrome_style = style;
            let mut scene = RenderScene::new(
                1200,
                760,
                2.0,
                theme.tokens.bg,
                theme.skin.clone(),
                theme.chrome_style,
            );
            let mut hits = Vec::new();
            append_external_center_scene(pane, Some(&view), &theme, &mut scene, &mut hits);
            assert!(
                hits.iter().any(|r| r.id == EXTERNAL_VIEWPORT_HIT_ID),
                "external_viewport hit rect missing for style {style:?}"
            );
            assert!(
                scene
                    .quads
                    .iter()
                    .any(|q| q.id == "external_telemetry_bg" && (q.height - 30.0).abs() < 0.01),
                "30px telemetry strip missing for style {style:?}"
            );
            assert!(
                scene
                    .texts
                    .iter()
                    .any(|t| t.id == "external_telemetry_status" && t.text == "ATTN"),
                "ATTN badge missing for style {style:?}"
            );
        }
        Ok(())
    }
}
