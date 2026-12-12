//! Tab-less `Cmd+M` System Monitor & `Cmd+M x2` Control-Plane Wire Inspector
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §7).
//!
//! Strictly **tab-less** (`has_tab_bar() == false`): `Cmd+M` enters Monitor view and
//! `Cmd+M x2` promotes directly to Wire Inspector with ZERO System/Wire tab bar at the top.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::MonitorOverlay;
use crate::palette::ResolvedTheme;
use crate::render_target::SceneQuad;

/// Maximum retained wire frames in the viewer's bounded replay ring.
pub const MAX_WIRE_FRAMES: usize = 256;

/// Single daemon health entry displayed in the `Cmd+M` System Monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonHealthRow {
    pub name: String,
    pub online: bool,
    pub cpu_pct: f32,
    pub mem_mb: u32,
}

/// System resource & daemon fleet telemetry snapshot for the `Cmd+M` Monitor view.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorSnapshot {
    pub cpu_cores: Vec<u8>,
    pub ram_active_gb: f32,
    pub ram_wired_gb: f32,
    pub ram_cached_gb: f32,
    pub ram_total_gb: f32,
    pub ssd_used_pct: u8,
    pub daemons: Vec<DaemonHealthRow>,
}

impl MonitorSnapshot {
    /// Default 100% Boring baseline snapshot (`owod` 0.0% idle, `owo-buddyd` exited / 0 MB).
    #[must_use]
    pub fn default_boring() -> Self {
        Self {
            cpu_cores: vec![24, 14, 31, 12, 19, 8, 22, 14],
            ram_active_gb: 11.8,
            ram_wired_gb: 5.2,
            ram_cached_gb: 5.4,
            ram_total_gb: 64.0,
            ssd_used_pct: 62,
            daemons: vec![
                DaemonHealthRow {
                    name: "owod".into(),
                    online: true,
                    cpu_pct: 0.0,
                    mem_mb: 11,
                },
                DaemonHealthRow {
                    name: "owo-ptyd".into(),
                    online: true,
                    cpu_pct: 0.6,
                    mem_mb: 24,
                },
                DaemonHealthRow {
                    name: "owo-authd".into(),
                    online: true,
                    cpu_pct: 0.1,
                    mem_mb: 14,
                },
                DaemonHealthRow {
                    name: "owo-buddyd".into(),
                    online: false,
                    cpu_pct: 0.0,
                    mem_mb: 0,
                },
                DaemonHealthRow {
                    name: "owo-hw-broker".into(),
                    online: true,
                    cpu_pct: 0.2,
                    mem_mb: 18,
                },
            ],
        }
    }
}

/// Single control-plane frame observed in the `Cmd+M x2` Wire Inspector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireFrame {
    pub seq: u64,
    pub ts_ms: u64,
    pub src: String,
    pub dst: String,
    pub method: String,
    pub latency_us: u32,
    pub bytes: usize,
    pub payload: Value,
}

/// Pure deterministic time-travel state computed by `replay_step(state, frame)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    pub seq: u64,
    pub mode: String,
    pub config_rev: u64,
    pub active_session: String,
    pub last_method: String,
    pub frame_count: usize,
}

impl Default for ReplaySummary {
    fn default() -> Self {
        Self {
            seq: 0,
            mode: "clean-studio".into(),
            config_rev: 0,
            active_session: "mux-dev".into(),
            last_method: "none".into(),
            frame_count: 0,
        }
    }
}

/// Pure reducer `step(state, event)` matching `owo replay` (`CHARTER.md` §7).
#[must_use]
pub fn replay_step(mut state: ReplaySummary, frame: &WireFrame) -> ReplaySummary {
    state.seq = frame.seq;
    state.last_method.clone_from(&frame.method);
    state.frame_count = state.frame_count.saturating_add(1);
    if let Some(obj) = frame.payload.as_object() {
        if frame.method == "hello" || frame.method == "config.set" {
            if let Some(mode) = obj
                .get("display_mode")
                .or_else(|| obj.get("mode"))
                .and_then(Value::as_str)
            {
                state.mode = mode.to_owned();
            }
        }
        if let Some(rev) = obj.get("config_rev").and_then(Value::as_u64) {
            state.config_rev = rev;
        }
        if let Some(sess) = obj.get("session").and_then(Value::as_str) {
            state.active_session = sess.to_owned();
        }
    }
    state
}

fn is_sensitive_field_name(name: &str) -> bool {
    let norm = name.to_ascii_lowercase().replace('-', "_");
    norm.contains("token")
        || norm.contains("password")
        || norm.contains("passwd")
        || norm.contains("passphrase")
        || norm.contains("secret")
        || norm.contains("authorization")
        || norm.contains("credential")
        || norm.contains("cookie")
        || norm.contains("bearer")
        || norm.contains("jwt")
        || norm.contains("apikey")
        || norm.ends_with("_key")
}

fn scrub_string_value(s: String) -> Value {
    if s.starts_with("keychain://") || s.starts_with("x-owo-secret-ref://") {
        return Value::String(s);
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || s.starts_with("ghp_")
        || s.starts_with("gho_")
        || s.starts_with("AKIA")
    {
        return Value::String("[REDACTED]".into());
    }
    Value::String(s)
}

/// Recursively scrubs sensitive JSON keys and raw credential strings so Wire Inspector
/// payloads never expose secrets while keeping benign config key names visible.
#[must_use]
pub fn scrub_wire_payload(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let sibling_key_sensitive = map
                .get("key")
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .is_some_and(is_sensitive_field_name);
            let mut clean = Map::with_capacity(map.len());
            for (k, v) in map {
                let redact_sibling = sibling_key_sensitive
                    && matches!(k.as_str(), "value" | "old_value" | "new_value");
                if is_sensitive_field_name(&k) || redact_sibling {
                    clean.insert(k, Value::String("[REDACTED]".into()));
                } else {
                    clean.insert(k, scrub_wire_payload(v));
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_wire_payload).collect()),
        Value::String(s) => scrub_string_value(s),
        other => other,
    }
}

/// Tab-less Monitor (`Cmd+M`) and Wire Inspector (`Cmd+M x2`) state.
#[derive(Debug, Clone)]
pub struct MonitorWireState {
    mode: MonitorOverlay,
    snapshot: MonitorSnapshot,
    wire_frames: Vec<WireFrame>,
    next_seq: u64,
    wire_filter: String,
    wire_paused: bool,
    selected_seq: Option<u64>,
    replay_seq: Option<u64>,
}

impl Default for MonitorWireState {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorWireState {
    #[must_use]
    pub fn new() -> Self {
        let mut state = Self {
            mode: MonitorOverlay::Closed,
            snapshot: MonitorSnapshot::default_boring(),
            wire_frames: Vec::new(),
            next_seq: 1,
            wire_filter: String::new(),
            wire_paused: false,
            selected_seq: None,
            replay_seq: None,
        };
        state.record_wire_frame(
            0,
            "owo-mux",
            "owod",
            "hello",
            28,
            96,
            json!({ "mode": "clean-studio", "protocol": "2.0.0" }),
        );
        state.record_wire_frame(
            1,
            "owo-mux",
            "owod",
            "stream.open",
            142,
            128,
            json!({ "service_id": "ptyd", "session": "mux-dev", "transport": "fd", "fd_kind": "socket" }),
        );
        state
    }

    /// Variant `#16` invariant: Monitor and Wire views are strictly tab-less (ZERO tab bar).
    #[must_use]
    pub const fn has_tab_bar(&self) -> bool {
        false
    }

    #[must_use]
    pub const fn mode(&self) -> MonitorOverlay {
        self.mode
    }

    #[must_use]
    pub const fn title(&self) -> &'static str {
        match self.mode {
            MonitorOverlay::Closed => "",
            MonitorOverlay::Monitor => "SYSTEM MONITOR",
            MonitorOverlay::WireInspector => "CONTROL PLANE WIRE",
        }
    }

    #[must_use]
    pub const fn snapshot(&self) -> &MonitorSnapshot {
        &self.snapshot
    }

    pub fn snapshot_mut(&mut self) -> &mut MonitorSnapshot {
        &mut self.snapshot
    }

    #[must_use]
    pub fn wire_frames(&self) -> &[WireFrame] {
        &self.wire_frames
    }

    #[must_use]
    pub fn wire_filter(&self) -> &str {
        &self.wire_filter
    }

    pub fn set_wire_filter(&mut self, query: impl Into<String>) {
        self.wire_filter = query.into();
    }

    pub fn pop_wire_filter_char(&mut self) {
        self.wire_filter.pop();
    }

    #[must_use]
    pub const fn wire_paused(&self) -> bool {
        self.wire_paused
    }

    pub fn toggle_wire_paused(&mut self) {
        self.wire_paused = !self.wire_paused;
    }

    #[must_use]
    pub const fn selected_seq(&self) -> Option<u64> {
        self.selected_seq
    }

    pub fn select_frame(&mut self, seq: u64) {
        self.selected_seq = Some(seq);
    }

    #[must_use]
    pub const fn replay_seq(&self) -> Option<u64> {
        self.replay_seq
    }

    /// Transitions `Closed -> Monitor -> WireInspector -> Closed` on `Cmd+M`,
    /// and promotes directly to `WireInspector` on rapid double-tap (`is_double == true`).
    pub fn on_cmd_m(&mut self, is_double: bool) -> MonitorOverlay {
        self.mode = if is_double {
            MonitorOverlay::WireInspector
        } else {
            self.mode.on_cmd_m()
        };
        self.mode
    }

    pub fn close(&mut self) {
        self.mode = MonitorOverlay::Closed;
    }

    /// Appends a scrubbed control-plane frame to the bounded wire ring.
    #[allow(clippy::too_many_arguments)]
    pub fn record_wire_frame(
        &mut self,
        ts_ms: u64,
        src: &str,
        dst: &str,
        method: &str,
        latency_us: u32,
        bytes: usize,
        payload: Value,
    ) {
        if self.wire_paused {
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.wire_frames.push(WireFrame {
            seq,
            ts_ms,
            src: src.to_owned(),
            dst: dst.to_owned(),
            method: method.to_owned(),
            latency_us,
            bytes,
            payload: scrub_wire_payload(payload),
        });
        if self.wire_frames.len() > MAX_WIRE_FRAMES {
            let overflow = self.wire_frames.len() - MAX_WIRE_FRAMES;
            self.wire_frames.drain(0..overflow);
            if let Some(first) = self.wire_frames.first().map(|f| f.seq) {
                if let Some(ref mut rseq) = self.replay_seq {
                    if *rseq < first {
                        *rseq = first;
                    }
                }
                if let Some(ref mut sseq) = self.selected_seq {
                    if *sseq < first {
                        *sseq = first;
                    }
                }
            }
        }
        if self.replay_seq.is_none() {
            self.selected_seq = Some(seq);
        }
    }

    #[must_use]
    pub fn filtered_frames(&self) -> Vec<&WireFrame> {
        let q = self.wire_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.wire_frames.iter().collect();
        }
        self.wire_frames
            .iter()
            .filter(|f| {
                f.method.to_ascii_lowercase().contains(&q)
                    || f.src.to_ascii_lowercase().contains(&q)
                    || f.dst.to_ascii_lowercase().contains(&q)
                    || f.seq.to_string().contains(&q)
            })
            .collect()
    }

    /// Returns `(p50_us, p99_us)` latency across recorded wire frames.
    #[must_use]
    pub fn latency_percentiles_us(&self) -> (u32, u32) {
        if self.wire_frames.is_empty() {
            return (0, 0);
        }
        let mut lats: Vec<u32> = self.wire_frames.iter().map(|f| f.latency_us).collect();
        lats.sort_unstable();
        let p50 = lats[lats.len() / 2];
        let p99_idx = ((lats.len() * 99) / 100).min(lats.len() - 1);
        let p99 = lats[p99_idx];
        (p50, p99)
    }

    /// Deterministic time-travel replay summary up to the active scrubber sequence.
    #[must_use]
    pub fn replay_summary(&self) -> ReplaySummary {
        let max_seq = self.wire_frames.last().map_or(0, |f| f.seq);
        let cutoff = self.replay_seq.unwrap_or(max_seq).min(max_seq);
        self.wire_frames
            .iter()
            .filter(|f| f.seq <= cutoff)
            .fold(ReplaySummary::default(), replay_step)
    }

    pub fn scrub_prev(&mut self) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let cur = self.replay_seq.unwrap_or(last);
        let next = cur.saturating_sub(1).max(first);
        self.replay_seq = Some(next);
        self.selected_seq = Some(next);
    }

    pub fn scrub_next(&mut self) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let cur = self.replay_seq.unwrap_or(last).max(first);
        let next = cur.saturating_add(1).clamp(first, last);
        if next >= last {
            self.replay_seq = None;
        } else {
            self.replay_seq = Some(next);
        }
        self.selected_seq = Some(next);
    }

    pub fn scrub_to(&mut self, seq: u64) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let clamped = seq.clamp(first, last);
        self.replay_seq = if clamped >= last { None } else { Some(clamped) };
        self.selected_seq = Some(clamped);
    }

    pub fn resume_live(&mut self) {
        self.replay_seq = None;
        self.selected_seq = self.wire_frames.last().map(|f| f.seq);
    }

    /// Renders the tab-less Monitor (`Cmd+M`) or Wire Inspector (`Cmd+M x2`) inside the
    /// `316px` right panel bounds with strictly ZERO System/Wire tab bar at the top.
    #[must_use]
    pub fn build_panel_quads(
        &self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        theme: &ResolvedTheme,
    ) -> Vec<SceneQuad> {
        let t = &theme.tokens;
        let pad = 10.0;
        let inner_w = (w - pad * 2.0).max(24.0);

        match self.mode {
            MonitorOverlay::Closed => Vec::new(),
            MonitorOverlay::Monitor => {
                let mut quads = vec![
                    SceneQuad::new("monitor_view", "monitor_view", x + 2.0, y + 2.0, w - 4.0, h - 4.0, t.panel),
                    // Tab-less header bar (title only, ZERO System/Wire tabs)
                    SceneQuad::new(
                        "monitor_header",
                        "decoration",
                        x + pad,
                        y + pad,
                        inner_w,
                        24.0,
                        t.panel_2,
                    ),
                    SceneQuad::new(
                        "monitor_title_accent",
                        "decoration",
                        x + pad + 8.0,
                        y + pad + 9.0,
                        108.0,
                        6.0,
                        t.accent,
                    ),
                ];

                // CPU per-core bar chart
                let cores_top = y + 44.0;
                let cores_h = 64.0;
                quads.push(SceneQuad::new(
                    "monitor_cpu_box",
                    "decoration",
                    x + pad,
                    cores_top,
                    inner_w,
                    cores_h,
                    t.surface,
                ));
                let n = self.snapshot.cpu_cores.len().max(1);
                let gap = 4.0;
                let bw = (((inner_w - 16.0) - gap * (n as f64 - 1.0)) / (n as f64)).max(6.0);
                for (idx, &pct) in self.snapshot.cpu_cores.iter().enumerate() {
                    let frac = (f64::from(pct.min(100)) / 100.0).max(0.08);
                    let bh = (cores_h - 16.0) * frac;
                    let bx = x + pad + 8.0 + (idx as f64) * (bw + gap);
                    let by = cores_top + cores_h - 8.0 - bh;
                    quads.push(SceneQuad::new(
                        format!("monitor_core_{idx}"),
                        "decoration",
                        bx,
                        by,
                        bw,
                        bh,
                        if pct >= 75 { t.warn } else { t.ok },
                    ));
                }

                // Segmented RAM bar (sanitized against non-finite/negative values; never overflows track)
                let ram_top = cores_top + cores_h + 12.0;
                let clean_gb = |v: f32| if v.is_finite() && v > 0.0 { f64::from(v) } else { 0.0 };
                let ram_total = clean_gb(self.snapshot.ram_total_gb).max(1.0);
                let active_w = (inner_w * (clean_gb(self.snapshot.ram_active_gb) / ram_total))
                    .clamp(0.0, inner_w);
                let wired_w = (inner_w * (clean_gb(self.snapshot.ram_wired_gb) / ram_total))
                    .clamp(0.0, (inner_w - active_w).max(0.0));
                let cached_w = (inner_w * (clean_gb(self.snapshot.ram_cached_gb) / ram_total))
                    .clamp(0.0, (inner_w - active_w - wired_w).max(0.0));
                quads.push(SceneQuad::new(
                    "monitor_ram_track",
                    "decoration",
                    x + pad,
                    ram_top,
                    inner_w,
                    12.0,
                    t.surface,
                ));
                if active_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_active",
                        "decoration",
                        x + pad,
                        ram_top,
                        active_w,
                        12.0,
                        t.accent,
                    ));
                }
                if wired_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_wired",
                        "decoration",
                        x + pad + active_w,
                        ram_top,
                        wired_w,
                        12.0,
                        t.warn,
                    ));
                }
                if cached_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_cached",
                        "decoration",
                        x + pad + active_w + wired_w,
                        ram_top,
                        cached_w,
                        12.0,
                        t.ok,
                    ));
                }

                // Daemon fleet health rows
                let mut row_y = ram_top + 26.0;
                for daemon in &self.snapshot.daemons {
                    if row_y + 24.0 > y + h - 10.0 {
                        break;
                    }
                    quads.push(SceneQuad::new(
                        format!("monitor_daemon_{}", daemon.name),
                        "decoration",
                        x + pad,
                        row_y,
                        inner_w,
                        22.0,
                        t.panel_2,
                    ));
                    quads.push(SceneQuad::new(
                        format!("monitor_daemon_pip_{}", daemon.name),
                        "decoration",
                        x + pad + 8.0,
                        row_y + 7.0,
                        7.0,
                        7.0,
                        if daemon.online { t.ok } else { t.idle },
                    ));
                    row_y += 28.0;
                }
                quads
            }
            MonitorOverlay::WireInspector => {
                let mut quads = vec![
                    SceneQuad::new(
                        "wire_inspector",
                        "wire_inspector",
                        x + 2.0,
                        y + 2.0,
                        w - 4.0,
                        h - 4.0,
                        t.panel,
                    ),
                    // Tab-less Wire Inspector header (ZERO System/Wire tabs)
                    SceneQuad::new(
                        "wire_header",
                        "decoration",
                        x + pad,
                        y + pad,
                        inner_w,
                        24.0,
                        t.panel_2,
                    ),
                    SceneQuad::new(
                        "wire_title_accent",
                        "decoration",
                        x + pad + 8.0,
                        y + pad + 9.0,
                        132.0,
                        6.0,
                        t.accent_2,
                    ),
                    // Filter bar
                    SceneQuad::new(
                        "wire_filter_input",
                        "wire_filter",
                        x + pad,
                        y + 42.0,
                        inner_w,
                        24.0,
                        t.term_bg,
                    ),
                ];

                // Filtered frame rows
                let frames = self.filtered_frames();
                let mut row_y = y + 74.0;
                let max_list_y = (y + h - 120.0).max(row_y + 24.0);
                for frame in frames.iter().rev().take(12) {
                    if row_y + 22.0 > max_list_y {
                        break;
                    }
                    let selected = self.selected_seq == Some(frame.seq);
                    quads.push(SceneQuad::new(
                        format!("wire_row_{}", frame.seq),
                        "wire_row",
                        x + pad,
                        row_y,
                        inner_w,
                        20.0,
                        if selected { t.panel_2 } else { t.term_bg },
                    ));
                    quads.push(SceneQuad::new(
                        format!("wire_row_seq_{}", frame.seq),
                        "decoration",
                        x + pad + 6.0,
                        row_y + 7.0,
                        24.0,
                        6.0,
                        t.accent,
                    ));
                    row_y += 24.0;
                }

                // Deterministic replay scrubber bar at bottom of panel
                let replay_y = (y + h - 76.0).max(row_y + 8.0);
                quads.push(SceneQuad::new(
                    "wire_replay_bar",
                    "wire_replay",
                    x + pad,
                    replay_y,
                    inner_w,
                    64.0,
                    t.panel_2,
                ));
                quads.push(SceneQuad::new(
                    "wire_replay_track",
                    "decoration",
                    x + pad + 10.0,
                    replay_y + 34.0,
                    (inner_w - 20.0).max(12.0),
                    6.0,
                    t.surface,
                ));
                quads
            }
        }
    }
}
