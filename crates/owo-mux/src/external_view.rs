//! Generic docked `SessionKind::ExternalApp` center-pane backdrop, `30px` telemetry strip,
//! `osrs.session` / external-app `StateTable` projection, and `mux.stage` multi-monitor
//! Cocoa-to-AWT logical coordinate conversion (`OwO-Workshop/owo-core#553`).

use owo_ctl::{is_valid_service_id, LayoutRect, MAX_STATE_PAYLOAD_BYTES};
use serde_json::{Map, Value};

use crate::palette::ResolvedTheme;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL,
};
use crate::terminal_surface::{main_frame_rect, telemetry_frame_rect};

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

/// Converts a top-left logical `OwoMuxView` stage rectangle into a bottom-left `NSView`
/// coordinate rectangle without IME caret clamping (returns `None` on non-finite or zero-area
/// rects so `StageDockController` cleanly releases docking instead of docking to a `1x1` box).
#[must_use]
pub fn stage_rect_to_cocoa_view_rect(rect: Rect, view_height: f64) -> Option<CocoaRect> {
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
        || !view_height.is_finite()
        || rect.width <= 0.0
        || rect.height <= 0.0
    {
        return None;
    }
    Some(CocoaRect {
        x: rect.x,
        y: view_height - (rect.y + rect.height),
        width: rect.width,
        height: rect.height,
    })
}

/// Converts a top-left logical `OwoMuxView` rectangle into a Cocoa bottom-left screen rectangle
/// given the view height and the content view's bottom-left Cocoa screen origin.
#[must_use]
pub fn view_rect_to_cocoa_screen_rect(
    view_top_left: Rect,
    view_height: f64,
    content_screen_origin: (f64, f64),
) -> CocoaRect {
    if !content_screen_origin.0.is_finite() || !content_screen_origin.1.is_finite() {
        return CocoaRect::default();
    }
    let Some(view_rect) = stage_rect_to_cocoa_view_rect(view_top_left, view_height) else {
        return CocoaRect::default();
    };
    CocoaRect {
        x: content_screen_origin.0 + view_rect.x,
        y: content_screen_origin.1 + view_rect.y,
        width: view_rect.width,
        height: view_rect.height,
    }
}

/// Host window telemetry supplied by macOS AppKit (`main.rs`) for coalesced `mux.stage` publishing.
///
/// When `content_screen_origin` and `view_size` are populated (live AppKit window), `MuxRuntime`
/// computes `stage_rect` dynamically from `shell.stage_pane_rect(view_size)` so right-panel
/// toggles (keyboard, mouse, workspace restore, or `mux.inject`) always emit fresh bounds with
/// zero per-keystroke AppKit queries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowStageTelemetry {
    pub stage_rect: StageRect,
    pub content_screen_origin: Option<(f64, f64)>,
    pub view_size: Option<(u32, u32)>,
    pub view_height: f64,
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
            content_screen_origin: None,
            view_size: None,
            view_height: 0.0,
            mux_visible: true,
            window_is_key: false,
            frontmost_pid: None,
            native_fullscreen: false,
            backing_scale: 1.0,
            primary_screen_height: 0,
        }
    }
}

impl WindowStageTelemetry {
    /// Resolves the active stage [`StageRect`] in Java AWT top-left logical coordinates, deriving
    /// it dynamically from `stage_view_rect` whenever live content-view screen geometry is present.
    #[must_use]
    pub fn resolved_stage_rect(&self, stage_view_rect: Option<Rect>) -> StageRect {
        if let (Some(origin), Some(view_rect)) = (self.content_screen_origin, stage_view_rect) {
            if self.primary_screen_height > 0 && self.view_height.is_finite() && self.view_height > 0.0
            {
                let cocoa = view_rect_to_cocoa_screen_rect(view_rect, self.view_height, origin);
                return cocoa_rect_to_top_left_logical(
                    cocoa,
                    f64::from(self.primary_screen_height),
                );
            }
        }
        self.stage_rect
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
        }
    }
}

impl ExternalAppViewState {
    /// Parses a bounded (`<= 4 KiB`) external-app `StateTable` JSON payload (matching
    /// `owo-osrs` `OsrsSessionState`).
    ///
    /// Keeps the authenticated `owod` envelope `auth_service_id` authoritative (rejecting
    /// spoofed payload `service_id` mismatches fail-closed) and enforces a `"{service_id}:"`
    /// prefix on `session_id` so external deltas can never collide with PTY session IDs.
    #[must_use]
    pub fn from_state_payload(
        auth_service_id: &str,
        payload: &Map<String, Value>,
    ) -> Option<Self> {
        let serialized_len = serde_json::to_vec(payload).ok()?.len();
        if serialized_len > EXTERNAL_STATE_MAX_BYTES {
            return None;
        }
        let service_id = sanitize_single_line(&auth_service_id.trim().to_ascii_lowercase(), 64);
        if !is_valid_service_id(&service_id) {
            return None;
        }
        if let Some(claimed_svc) = payload_non_empty_str(payload, "service_id") {
            let clean_claimed = sanitize_single_line(&claimed_svc.to_ascii_lowercase(), 64);
            if clean_claimed != service_id {
                return None;
            }
        }
        let prefix = format!("{service_id}:");
        let session_id = match payload_non_empty_str(payload, "session_id")
            .map(|s| sanitize_single_line(s, 128))
            .filter(|s| !s.is_empty())
        {
            Some(clean) if clean.starts_with(&prefix) && clean.len() > prefix.len() => clean,
            Some(clean) => {
                let suffix = clean.trim_start_matches(':');
                if suffix.is_empty() {
                    format!("{prefix}main")
                } else {
                    sanitize_single_line(&format!("{prefix}{suffix}"), 128)
                }
            }
            None => format!("{prefix}main"),
        };

        let title = payload_non_empty_str(payload, "title")
            .or_else(|| payload_non_empty_str(payload, "name"))
            .map(|s| sanitize_single_line(s, 128))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "External App".to_owned());
        let pid = payload
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let running = payload
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bridge_connected = payload
            .get("bridge_connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let state = payload_non_empty_str(payload, "state")
            .or_else(|| payload_non_empty_str(payload, "status"))
            .map(|s| sanitize_single_line(&s.to_ascii_lowercase(), 64))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "stopped".to_owned());
        let subtitle = payload
            .get("subtitle")
            .and_then(Value::as_str)
            .map(|s| sanitize_single_line(s.trim(), 256))
            .unwrap_or_default();
        let needs_attention = payload
            .get("needs_attention")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let attention_reason = if needs_attention {
            payload
                .get("attention_reason")
                .and_then(Value::as_str)
                .map(|s| sanitize_single_line(s.trim(), 256))
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let game_state = payload
            .get("game_state")
            .and_then(Value::as_str)
            .map(|s| sanitize_single_line(s.trim(), 64))
            .filter(|s| !s.is_empty());
        let world = payload
            .get("world")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let docked = payload
            .get("docked")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        Some(Self {
            session_id,
            service_id,
            title,
            pid,
            running,
            bridge_connected,
            state,
            subtitle,
            needs_attention,
            attention_reason,
            game_state,
            world,
            docked,
        })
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

    /// Returns `true` when the external app process/bridge is live or transitioning (so `⌘N×2`
    /// should focus the existing tile rather than retrying launch on an `error` tile).
    #[must_use]
    pub fn is_focusable_running(&self) -> bool {
        self.running
            || self.bridge_connected
            || matches!(
                self.state.trim().to_ascii_lowercase().as_str(),
                "launching" | "running" | "stopping"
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
    use serde_json::json;

    #[test]
    fn stage_rect_to_cocoa_view_rect_preserves_zero_area_and_rejects_non_finite() {
        assert_eq!(stage_rect_to_cocoa_view_rect(Rect::new(10.0, 20.0, 0.0, 400.0), 800.0), None);
        assert_eq!(stage_rect_to_cocoa_view_rect(Rect::new(10.0, 20.0, 400.0, 0.0), 800.0), None);
        assert_eq!(
            stage_rect_to_cocoa_view_rect(Rect::new(f64::NAN, 20.0, 400.0, 300.0), 800.0),
            None
        );
        // Zero-area stage rect converts cleanly to 0x0 StageRect (allowing StageDockController release).
        let zero_cocoa =
            view_rect_to_cocoa_screen_rect(Rect::new(280.0, 48.0, 0.0, 0.0), 760.0, (100.0, 60.0));
        assert_eq!(zero_cocoa.width, 0.0);
        assert_eq!(zero_cocoa.height, 0.0);
    }

    #[test]
    fn external_payload_enforces_authenticated_service_id_and_session_prefix(
    ) -> Result<(), &'static str> {
        let spoofed = json!({
            "session_id": "pty-1",
            "service_id": "other",
            "running": true,
            "state": "running",
        });
        assert!(
            ExternalAppViewState::from_state_payload(
                "osrs",
                spoofed.as_object().ok_or("obj")?,
            )
            .is_none(),
            "mismatched payload service_id must be rejected fail-closed"
        );

        let unprefixed = json!({
            "session_id": "pty-1",
            "service_id": "osrs",
            "running": true,
            "state": "running",
        });
        let view = ExternalAppViewState::from_state_payload(
            "osrs",
            unprefixed.as_object().ok_or("obj")?,
        )
        .ok_or("valid view")?;
        assert_eq!(view.session_id, "osrs:pty-1");
        Ok(())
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
                ..WindowStageTelemetry::default()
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
