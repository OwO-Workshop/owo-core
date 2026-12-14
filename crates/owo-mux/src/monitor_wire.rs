//! Tab-less `Cmd+M` System Monitor & `Cmd+M x2` Control-Plane Wire Inspector
//! (`OwO-Workshop/owo-core-v2#10`, `#64`, `#76`, `CHARTER.md` §7).
//!
//! Strictly **tab-less** (`has_tab_bar() == false`): `Cmd+M` enters Monitor view and
//! `Cmd+M x2` promotes directly to Wire Inspector with ZERO System/Wire tab bar at the top.
//! In Fun mode, both modals render `.v16-frame` at `Z_MODAL` over `Z_MODAL_SCRIM` with
//! per-biome overgrowth ornaments at `Z_MODAL_ORNAMENT`.

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::biome_art;
use crate::palette::ResolvedTheme;
use crate::px_icon::PxIcon;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_MODAL, Z_MODAL_SCRIM,
};
use crate::right_panel::push_px_icon_themed;
use crate::{DisplayMode, MonitorOverlay};

/// Maximum retained wire frames in the viewer's bounded replay ring.
pub const MAX_WIRE_FRAMES: usize = 256;

/// Maximum rows rendered in the Wire Inspector frame table viewport at once.
pub const WIRE_TABLE_VISIBLE_ROWS: usize = 6;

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
    pub sys_ssd_used_gb: f32,
    pub sys_ssd_total_gb: f32,
    pub ext_ssd_used_gb: f32,
    pub ext_ssd_total_tb: f32,
    pub ext_ssd_label: Option<String>,
    pub has_agent_telemetry: bool,
    pub session_label: String,
    pub ctx_pct: Option<u8>,
    pub pace_5h_pct: Option<u8>,
    pub pace_7d_pct: Option<u8>,
    pub pace_delta_pct: Option<i16>,
    pub pace_5h_reset: Option<String>,
    pub pace_7d_reset: Option<String>,
    pub daemons: Vec<DaemonHealthRow>,
}

impl MonitorSnapshot {
    /// Default Variant `#16` baseline snapshot with 8 per-core loads, 64 GB RAM breakdown,
    /// External + System SSD metrics, Agent Context/Pace, and all 7 OwO v2 daemons online.
    #[must_use]
    pub fn default_boring() -> Self {
        Self {
            cpu_cores: vec![24, 14, 31, 12, 19, 8, 22, 14],
            ram_active_gb: 11.8,
            ram_wired_gb: 5.2,
            ram_cached_gb: 5.4,
            ram_total_gb: 64.0,
            ssd_used_pct: 65,
            sys_ssd_used_gb: 148.0,
            sys_ssd_total_gb: 228.0,
            ext_ssd_used_gb: 612.0,
            ext_ssd_total_tb: 1.8,
            ext_ssd_label: None,
            has_agent_telemetry: true,
            session_label: "OWO-MUX · CLAUDE".into(),
            ctx_pct: Some(34),
            pace_5h_pct: Some(28),
            pace_7d_pct: Some(46),
            pace_delta_pct: None,
            pace_5h_reset: Some("reset 2h 14m".into()),
            pace_7d_reset: Some("reset 4d 11h".into()),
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
                    online: true,
                    cpu_pct: 0.4,
                    mem_mb: 14,
                },
                DaemonHealthRow {
                    name: "owo-hw-broker".into(),
                    online: true,
                    cpu_pct: 0.2,
                    mem_mb: 18,
                },
                DaemonHealthRow {
                    name: "owo-speak".into(),
                    online: true,
                    cpu_pct: 0.8,
                    mem_mb: 64,
                },
                DaemonHealthRow {
                    name: "owo-macros".into(),
                    online: true,
                    cpu_pct: 0.3,
                    mem_mb: 19,
                },
            ],
        }
    }

    /// Truthful empty live snapshot (`OwO-Workshop/owo-core-v2#95`, Pillar 6):
    /// zero fabricated agent percentages, zero fake daemon online/memory metrics.
    #[must_use]
    pub fn empty_live() -> Self {
        Self {
            cpu_cores: Vec::new(),
            ram_active_gb: 0.0,
            ram_wired_gb: 0.0,
            ram_cached_gb: 0.0,
            ram_total_gb: 0.0,
            ssd_used_pct: 0,
            sys_ssd_used_gb: 0.0,
            sys_ssd_total_gb: 0.0,
            ext_ssd_used_gb: 0.0,
            ext_ssd_total_tb: 0.0,
            ext_ssd_label: None,
            has_agent_telemetry: false,
            session_label: String::new(),
            ctx_pct: None,
            pace_5h_pct: None,
            pace_7d_pct: None,
            pace_delta_pct: None,
            pace_5h_reset: None,
            pace_7d_reset: None,
            daemons: crate::live_data::CANONICAL_DAEMONS
                .iter()
                .map(|(_, display)| DaemonHealthRow {
                    name: (*display).to_owned(),
                    online: false,
                    cpu_pct: 0.0,
                    mem_mb: 0,
                })
                .collect(),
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
    pub link_state: String,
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
            link_state: "connected".into(),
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
        if frame.method == "hello"
            || frame.method == "hello.peer"
            || frame.method == "config.get"
            || frame.method == "config.set"
        {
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
        if let Some(link) = obj.get("link_state").and_then(Value::as_str) {
            state.link_state = link.to_owned();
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
    wire_scroll_offset: usize,
    selected_seq: Option<u64>,
    replay_seq: Option<u64>,
    live_mode: bool,
    active_pty_session: Option<String>,
    active_pty_fd: Option<i32>,
    shm_attached: bool,
    pub reduce_motion: bool,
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
            next_seq: 101,
            wire_filter: String::new(),
            wire_paused: false,
            wire_scroll_offset: 0,
            selected_seq: None,
            replay_seq: None,
            live_mode: false,
            active_pty_session: None,
            active_pty_fd: None,
            shm_attached: false,
            reduce_motion: false,
        };
        state.record_wire_frame(
            24_841_102,
            "owo-mux",
            "owod",
            "hello.peer",
            118,
            196,
            json!({ "proto": "owo-ctl/2.0", "auth": "LOCAL_PEERTOKEN", "mode": "clean-studio", "token": "ghp_audit_placeholder" }),
        );
        state.record_wire_frame(
            24_841_148,
            "owo-mux",
            "owod",
            "config.get",
            84,
            312,
            json!({ "db": "~/.owo/db/owo.db", "config_rev": 42, "mode": "clean-studio" }),
        );
        state.record_wire_frame(
            24_841_210,
            "owo-authd",
            "owod",
            "auth.status",
            242,
            540,
            json!({ "gh": "cde(fresh)", "aws": "prod(expiring)", "secret_ref": "x-owo-secret-ref://owo-authd/default" }),
        );
        state.record_wire_frame(
            24_841_405,
            "owo-ptyd",
            "owo-mux",
            "pty.attach_fd",
            194,
            128,
            json!({ "session": "mux-dev", "transport": "SCM_RIGHTS socketpair", "fd": 14, "rtt_ms": 0.24 }),
        );
        state.record_wire_frame(
            24_841_812,
            "owo-buddyd",
            "owo-mux",
            "buddy.state",
            156,
            224,
            json!({ "brain": "code", "rss_mb": 14, "sprite": "owo_bot", "pose": "waving" }),
        );
        state.record_wire_frame(
            24_842_044,
            "owo-hw-broker",
            "owo-terminal",
            "hw.frame_rgb565",
            620,
            4096,
            json!({ "vid": "0x303A", "panel": "600x450 QSPI AMOLED", "settle_ms": 250 }),
        );
        state.record_wire_frame(
            24_842_310,
            "owo-ptyd",
            "owo-mux",
            "link.degraded",
            310,
            184,
            json!({ "session": "mux-dev", "host": "aws-ssm", "link_state": "disconnected", "scrollback": "preserved" }),
        );
        state.record_wire_frame(
            24_842_688,
            "owo-speak",
            "owo-mux",
            "speak.rms_shm",
            62,
            96,
            json!({ "transport": "SCM_RIGHTS 4KiB shm", "encrypt": false, "storage": "0600-sqlite" }),
        );
        state
    }

    /// Creates a truthful live Monitor / Wire Inspector state (`OwO-Workshop/owo-core-v2#95`):
    /// starts with ZERO synthetic wire frames, ZERO fabricated daemon/agent metrics, and real
    /// live PTY fd / SHM attachment status.
    #[must_use]
    pub fn new_live() -> Self {
        Self {
            mode: MonitorOverlay::Closed,
            snapshot: MonitorSnapshot::empty_live(),
            wire_frames: Vec::new(),
            next_seq: 1,
            wire_filter: String::new(),
            wire_paused: false,
            wire_scroll_offset: 0,
            selected_seq: None,
            replay_seq: None,
            live_mode: true,
            active_pty_session: None,
            active_pty_fd: None,
            shm_attached: false,
            reduce_motion: false,
        }
    }

    /// Updates the live SCM_RIGHTS footer strip with the real active PTY session/fd and SHM state.
    pub fn set_live_scm_info(
        &mut self,
        session_id: Option<String>,
        pty_fd: Option<i32>,
        shm_attached: bool,
    ) {
        self.active_pty_session = session_id;
        self.active_pty_fd = pty_fd;
        self.shm_attached = shm_attached;
    }

    /// Updates only the active PTY session and file descriptor without clobbering SHM state.
    pub fn set_live_pty_info(&mut self, session_id: Option<String>, pty_fd: Option<i32>) {
        self.active_pty_session = session_id;
        self.active_pty_fd = pty_fd;
    }

    /// Updates only the live Buddy SHM attachment flag without clobbering PTY fd info.
    pub fn set_live_shm_attached(&mut self, attached: bool) {
        self.shm_attached = attached;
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
        self.wire_scroll_offset = self
            .wire_scroll_offset
            .min(self.max_wire_scroll_offset());
    }

    pub fn pop_wire_filter_char(&mut self) {
        self.wire_filter.pop();
        self.wire_scroll_offset = self
            .wire_scroll_offset
            .min(self.max_wire_scroll_offset());
    }

    /// Current top-row scroll offset into the newest-first Wire Inspector frame table.
    #[must_use]
    pub const fn wire_scroll_offset(&self) -> usize {
        self.wire_scroll_offset
    }

    /// Maximum valid scroll offset for the current filtered frame list.
    #[must_use]
    pub fn max_wire_scroll_offset(&self) -> usize {
        self.filtered_frames()
            .len()
            .saturating_sub(WIRE_TABLE_VISIBLE_ROWS)
    }

    /// Scrolls the Wire Inspector frame table by `delta` rows (`+` toward older frames, `-`
    /// toward newest), clamping cleanly to `0..=max_wire_scroll_offset()`.
    pub fn scroll_wire_frames_by(&mut self, delta: isize) -> usize {
        let max_off = self.max_wire_scroll_offset();
        let next = (self.wire_scroll_offset as isize)
            .saturating_add(delta)
            .clamp(0, max_off as isize) as usize;
        self.wire_scroll_offset = next;
        next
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
        self.wire_scroll_offset = 0;
    }

    /// Flips intra-menu between `System Monitor` and `Control Plane Wire` when either is open.
    pub fn flip_overlay_mode(&mut self) -> MonitorOverlay {
        self.mode = match self.mode {
            MonitorOverlay::Monitor => MonitorOverlay::WireInspector,
            MonitorOverlay::WireInspector => MonitorOverlay::Monitor,
            MonitorOverlay::Closed => MonitorOverlay::Closed,
        };
        self.mode
    }

    /// Moves the selected Wire Inspector frame cursor by `delta` across filtered frames.
    pub fn step_selected_frame(&mut self, delta: isize) -> Option<u64> {
        let seqs: Vec<u64> = self.filtered_frames().into_iter().map(|f| f.seq).collect();
        if seqs.is_empty() {
            return None;
        }
        let cur = self
            .selected_seq
            .and_then(|s| seqs.iter().position(|&q| q == s))
            .unwrap_or(seqs.len() - 1) as isize;
        let next_idx = (cur + delta).rem_euclid(seqs.len() as isize) as usize;
        let seq = seqs[next_idx];
        self.selected_seq = Some(seq);
        Some(seq)
    }

    /// Appends a scrubbed control-plane frame to the bounded wire ring.
    // Why: public 8-arg wire-recorder signature preserved for shell.rs compatibility.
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

    /// Converts a live `owod` `log.record` notification (including `metric.<name>` debug timings
    /// carrying `payload.duration_us`) into a scrubbed [`WireFrame`] entry.
    pub fn ingest_log_record(&mut self, record: &Map<String, Value>) {
        if self.wire_paused {
            return;
        }
        let obj = if record.contains_key("message") || record.contains_key("service") {
            record
        } else {
            record
                .get("record")
                .or_else(|| record.get("data"))
                .and_then(Value::as_object)
                .unwrap_or(record)
        };
        let ts_ms = obj.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
        let src = obj
            .get("service")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("owod");
        let dst = if src == "owod" { "owo-mux" } else { "owod" };
        let method = obj
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("log.record");
        let latency_us = extract_duration_us(obj);
        let payload_val = Value::Object(obj.clone());
        let bytes = serde_json::to_vec(&payload_val).map_or(0, |buf| buf.len());
        self.record_wire_frame(ts_ms, src, dst, method, latency_us, bytes, payload_val);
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
        let mut init = ReplaySummary::default();
        if self.live_mode {
            init.active_session = self
                .active_pty_session
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_owned();
        }
        self.wire_frames
            .iter()
            .filter(|f| f.seq <= cutoff)
            .fold(init, replay_step)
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

    /// Scrubs the replay cursor to a normalized fraction in `0.0..=1.0` across recorded frames.
    pub fn scrub_to_fraction(&mut self, frac: f64) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let f = if frac.is_finite() {
            frac.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let span = last.saturating_sub(first);
        let offset = ((span as f64) * f).round().clamp(0.0, span as f64) as u64;
        self.scrub_to(first.saturating_add(offset));
    }

    pub fn resume_live(&mut self) {
        self.replay_seq = None;
        self.selected_seq = self.wire_frames.last().map(|f| f.seq);
    }

    /// Appends the biome-overgrown `680px` tab-less System Monitor (`Cmd+M`) or Control Plane Wire
    /// (`Cmd+M x2`) modal at `Z_MODAL_SCRIM` / `Z_MODAL` / `Z_MODAL_ORNAMENT`.
    pub fn append_modal_scene(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if self.mode == MonitorOverlay::Closed
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w < 120.0
            || viewport_h < 120.0
        {
            return;
        }
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;

        let modal_w = (viewport_w * 0.94).min(680.0).min(viewport_w);
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let desired_h: f64 = if self.mode == MonitorOverlay::Monitor {
            578.0
        } else {
            620.0
        };
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(120.0));
        if modal_w < 120.0 || modal_h < 120.0 {
            return;
        }
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "monitor_scrim",
                "scrim",
                0.0,
                0.0,
                viewport_w,
                viewport_h,
                modal_scrim_color(theme),
            )
            .with_z_layer(Z_MODAL_SCRIM),
        );

        let modal_border = if is_fun { t.accent } else { t.border };
        let modal_quad = SceneQuad::v16_modal_frame(
            "monitor_modal",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_fun,
        );
        hit_rects.push(modal_quad.to_layout_rect());
        scene.push_quad(modal_quad);

        // Tab-less header bar (strictly ZERO System/Wire tabs)
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "monitor_modal_header",
                "decoration",
                mx + 2.0,
                my + 2.0,
                (modal_w - 4.0).max(12.0),
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "monitor_modal_header_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                (modal_w - 4.0).max(12.0),
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.mode,
            "monitor_modal_icon",
            PxIcon::Hardware,
            Rect::new(mx + 14.0, my + 14.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "monitor_modal_title".into(),
            x: mx + 32.0,
            y: my + 10.0,
            width: (modal_w - 76.0).max(24.0),
            height: 20.0,
            text: self.title().to_owned(),
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close_quad = SceneQuad::new(
            "monitor_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close_quad.to_layout_rect());
        scene.push_quad(close_quad);
        push_px_icon_themed(
            scene,
            theme.mode,
            "monitor_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.text),
            Z_MODAL,
        );

        let mut sink = ModalSink {
            theme,
            scene,
            hit_rects,
        };
        let body_x = mx + 14.0;
        let body_y = my + hdr_h + 12.0;
        let body_w = (modal_w - 28.0).max(60.0);
        let body_max_y = my + modal_h - 12.0;

        match self.mode {
            MonitorOverlay::Closed => {}
            MonitorOverlay::Monitor => {
                self.append_monitor_modal_body(body_x, body_y, body_w, body_max_y, &mut sink);
            }
            MonitorOverlay::WireInspector => {
                self.append_wire_modal_body(body_x, body_y, body_w, body_max_y, &mut sink);
            }
        }

        if is_fun {
            biome_art::append_modal_ornaments(
                scene,
                &theme.palette_id,
                modal_rect,
                scene.frame_time_ms,
                self.reduce_motion,
            );
        }
    }

    fn append_monitor_modal_body(
        &self,
        bx: f64,
        mut cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) {
        cy = self.append_compute_memory_section(bx, cy, bw, max_y, sink);
        cy = self.append_pace_section(bx, cy, bw, max_y, sink);
        self.append_fleet_section(bx, cy, bw, max_y, sink);
    }

    fn append_compute_memory_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let comp_h = 194.0;
        if cy + comp_h > max_y {
            return cy;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_compute_sec",
                "decoration",
                bx,
                cy,
                bw,
                comp_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let avg_cpu = if self.snapshot.cpu_cores.is_empty() {
            0
        } else {
            let sum: usize = self
                .snapshot
                .cpu_cores
                .iter()
                .map(|&c| usize::from(c))
                .sum();
            sum / self.snapshot.cpu_cores.len()
        };
        let content_y = append_modal_section_header(
            sink,
            "monitor_compute",
            bx + 10.0,
            cy + 7.0,
            (bw - 20.0).max(24.0),
            "COMPUTE & MEMORY",
            &format!("CPU {avg_cpu}% | {} CORES", self.snapshot.cpu_cores.len()),
        );

        // Per-core vertical bar boxes C0..CN (up to 16 cores on Apple Silicon; 28px track)
        let cores_x = bx + 10.0;
        let cores_w = (bw - 20.0).max(24.0);
        let track_h = 28.0;
        let track_fill = subtle_track_bg(sink.theme);
        if self.snapshot.cpu_cores.is_empty() {
            sink.scene.push_text(SceneText {
                id: "monitor_modal_cores_empty".into(),
                x: cores_x,
                y: content_y + 6.0,
                width: cores_w,
                height: 16.0,
                text: "Sampling per-core CPU telemetry...".into(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        } else {
            let n = self.snapshot.cpu_cores.len().clamp(1, 16);
            let gap = if n > 8 {
                4.0
            } else {
                6.0_f64.min(cores_w * 0.025)
            };
            let bar_w = ((cores_w - gap * (n as f64 - 1.0)) / (n as f64)).max(4.0);
            for (idx, &pct) in self.snapshot.cpu_cores.iter().take(16).enumerate() {
                let cx = cores_x + (idx as f64) * (bar_w + gap);
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_core_track_{idx}"),
                        "decoration",
                        cx,
                        content_y,
                        bar_w,
                        track_h,
                        track_fill,
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let frac = f64::from(pct.min(100)) / 100.0;
                let fh = ((track_h - 2.0) * frac).max(2.0);
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_core_fill_{idx}"),
                        "decoration",
                        cx + 1.0,
                        content_y + track_h - 1.0 - fh,
                        (bar_w - 2.0).max(2.0),
                        fh,
                        if pct >= 75 { t.warn } else { t.ok },
                    )
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_core_lbl_{idx}"),
                    x: cx,
                    y: content_y + track_h + 2.0,
                    width: bar_w,
                    height: 14.0,
                    text: format!("C{idx}"),
                    font_size: if n > 8 { 8.0 } else { 9.0 },
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
            }
        }

        // Stacked RAM bar (Active orange + Wired amber + Cached green) + compact legend
        let ram_y = content_y + track_h + 22.0;
        let ram = compute_ram_segments(&self.snapshot, cores_w);
        let wired_amber = ColorRgba::rgb(0xf5, 0x9e, 0x0b);
        sink.scene.push_text(SceneText {
            id: "monitor_ram_lbl".into(),
            x: cores_x,
            y: ram_y,
            width: 80.0,
            height: 14.0,
            text: "RAM".into(),
            font_size: 9.5,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        sink.scene.push_text(SceneText {
            id: "monitor_ram_val".into(),
            x: cores_x + 80.0,
            y: ram_y,
            width: (cores_w - 80.0).max(40.0),
            height: 14.0,
            text: format!("{:.1} / {:.0} GB", ram.used_gb, ram.total_gb),
            font_size: 9.5,
            bold: false,
            color: t.text,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        let track_y = ram_y + 16.0;
        let ram_bar_h = 7.0;
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_modal_ram_track",
                "decoration",
                cores_x,
                track_y,
                cores_w,
                ram_bar_h,
                track_fill,
            )
            .with_z_layer(Z_MODAL),
        );
        if ram.active_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_active",
                    "decoration",
                    cores_x,
                    track_y,
                    ram.active_w,
                    ram_bar_h,
                    t.accent,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        if ram.wired_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_wired",
                    "decoration",
                    cores_x + ram.active_w,
                    track_y,
                    ram.wired_w,
                    ram_bar_h,
                    wired_amber,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        if ram.cached_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_cached",
                    "decoration",
                    cores_x + ram.active_w + ram.wired_w,
                    track_y,
                    ram.cached_w,
                    ram_bar_h,
                    t.ok,
                )
                .with_z_layer(Z_MODAL),
            );
        }

        let legend_y = track_y + 11.0;
        let legend_items = [
            (format!("Active {:.1} GB", ram.active_gb), t.accent),
            (format!("Wired {:.1} GB", ram.wired_gb), wired_amber),
            (format!("Cached {:.1} GB", ram.cached_gb), t.ok),
        ];
        let mut lx = cores_x;
        for (li, (lbl, col)) in legend_items.iter().enumerate() {
            let item_w = (lbl.len() as f64 * 5.6 + 14.0).min(cores_w / 3.0);
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_ram_leg_sq_{li}"),
                    "decoration",
                    lx,
                    legend_y + 4.0,
                    6.0,
                    6.0,
                    *col,
                )
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("monitor_ram_leg_txt_{li}"),
                x: lx + 10.0,
                y: legend_y,
                width: (item_w - 10.0).max(20.0),
                height: 14.0,
                text: lbl.clone(),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            lx += item_w + 10.0;
        }

        // Side-by-side External SSD (left, green) and System SSD (right, orange)
        let ssd_y = legend_y + 20.0;
        let half_w = ((cores_w - 12.0) * 0.5).max(24.0);
        let has_ext = self.snapshot.ext_ssd_total_tb > 0.0;
        let ext_frac = if has_ext {
            (f64::from(self.snapshot.ext_ssd_used_gb)
                / (f64::from(self.snapshot.ext_ssd_total_tb) * 1000.0))
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sys_frac = if self.snapshot.sys_ssd_total_gb > 0.0 {
            (f64::from(self.snapshot.sys_ssd_used_gb) / f64::from(self.snapshot.sys_ssd_total_gb))
                .clamp(0.0, 1.0)
        } else {
            f64::from(self.snapshot.ssd_used_pct.min(100)) / 100.0
        };
        let ext_title = self
            .snapshot
            .ext_ssd_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("External SSD");
        let ext_val = if has_ext {
            format!(
                "{:.0} GB / {:.1} TB",
                self.snapshot.ext_ssd_used_gb, self.snapshot.ext_ssd_total_tb
            )
        } else {
            "None mounted".to_owned()
        };
        let ssd_specs = [
            (ext_title, ext_val, ext_frac, t.ok),
            (
                "System SSD",
                format!(
                    "{:.0} / {:.0} GB",
                    self.snapshot.sys_ssd_used_gb, self.snapshot.sys_ssd_total_gb
                ),
                sys_frac,
                t.accent,
            ),
        ];
        for (si, (title, val, frac, col)) in ssd_specs.iter().enumerate() {
            let sx = cores_x + (si as f64) * (half_w + 12.0);
            sink.scene.push_text(SceneText {
                id: format!("monitor_ssd_lbl_{si}"),
                x: sx,
                y: ssd_y,
                width: half_w * 0.5,
                height: 14.0,
                text: (*title).to_owned(),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_ssd_val_{si}"),
                x: sx + half_w * 0.5,
                y: ssd_y,
                width: half_w * 0.5,
                height: 14.0,
                text: val.clone(),
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_ssd_track_{si}"),
                    "decoration",
                    sx,
                    ssd_y + 16.0,
                    half_w,
                    7.0,
                    track_fill,
                )
                .with_z_layer(Z_MODAL),
            );
            let fill_w = if *frac <= 0.0 {
                0.0
            } else {
                (half_w * frac.clamp(0.0, 1.0)).max(2.0)
            };
            if fill_w > 0.0 {
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_ssd_fill_{si}"),
                        "decoration",
                        sx,
                        ssd_y + 16.0,
                        fill_w,
                        7.0,
                        *col,
                    )
                    .with_z_layer(Z_MODAL),
                );
            }
        }
        cy + comp_h + 10.0
    }

    fn append_pace_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        if !self.snapshot.has_agent_telemetry {
            return cy;
        }
        // Pillar 6 truthful omission: collect ONLY populated columns, never fake `0%`.
        let mut columns: Vec<(&'static str, String, f64, String, ColorRgba)> = Vec::with_capacity(4);
        if let Some(raw) = self.snapshot.ctx_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.accent
            };
            columns.push((
                "CTX",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                "active session".to_owned(),
                col,
            ));
        }
        if let Some(raw) = self.snapshot.pace_5h_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.ok
            };
            columns.push((
                "5H PACE",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                self.snapshot.pace_5h_reset.clone().unwrap_or_default(),
                col,
            ));
        }
        if let Some(raw) = self.snapshot.pace_7d_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.ok
            };
            columns.push((
                "7D PACE",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                self.snapshot.pace_7d_reset.clone().unwrap_or_default(),
                col,
            ));
        }
        if let Some(delta) = self.snapshot.pace_delta_pct {
            let clamped = delta.clamp(-100, 100);
            let val_text = if clamped > 0 {
                format!("+{clamped}%")
            } else {
                format!("{clamped}%")
            };
            let (col, sub) = if clamped >= 0 {
                (t.ok, "under pace".to_owned())
            } else if clamped <= -15 {
                (t.err, "over pace".to_owned())
            } else {
                (t.warn, "above pace".to_owned())
            };
            let frac = f64::from((50 + clamped).clamp(0, 100)) / 100.0;
            columns.push(("PACE", val_text, frac, sub, col));
        }
        if columns.is_empty() {
            return cy;
        }
        let pace_h = 84.0;
        if cy + pace_h > max_y {
            return cy;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_pace_sec",
                "decoration",
                bx,
                cy,
                bw,
                pace_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let content_y = append_modal_section_header(
            sink,
            "monitor_pace",
            bx + 10.0,
            cy + 7.0,
            (bw - 20.0).max(24.0),
            "AGENT CONTEXT & PACE",
            &self.snapshot.session_label,
        );
        let pace_x = bx + 10.0;
        let col_gap = 10.0;
        let col_count = columns.len() as f64;
        let pace_w = ((bw - 20.0 - col_gap * (col_count - 1.0)) / col_count).max(24.0);
        let track_fill = subtle_track_bg(sink.theme);
        for (pi, (lbl, val_str, frac, sub, col)) in columns.iter().enumerate() {
            let px = pace_x + (pi as f64) * (pace_w + col_gap);
            sink.scene.push_text(SceneText {
                id: format!("monitor_pace_lbl_{pi}"),
                x: px,
                y: content_y,
                width: pace_w * 0.62,
                height: 14.0,
                text: (*lbl).to_owned(),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_pace_pct_{pi}"),
                x: px + pace_w * 0.62,
                y: content_y,
                width: pace_w * 0.38,
                height: 14.0,
                text: val_str.clone(),
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_pace_track_{pi}"),
                    "decoration",
                    px,
                    content_y + 16.0,
                    pace_w,
                    7.0,
                    track_fill,
                )
                .with_z_layer(Z_MODAL),
            );
            let fill_w = if *frac <= 0.0 {
                0.0
            } else {
                (pace_w * frac.clamp(0.0, 1.0)).max(2.0).min(pace_w)
            };
            if fill_w > 0.0 {
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_pace_fill_{pi}"),
                        "decoration",
                        px,
                        content_y + 16.0,
                        fill_w,
                        7.0,
                        *col,
                    )
                    .with_z_layer(Z_MODAL),
                );
            }
            if !sub.is_empty() {
                sink.scene.push_text(SceneText {
                    id: format!("monitor_pace_sub_{pi}"),
                    x: px,
                    y: content_y + 26.0,
                    width: pace_w,
                    height: 14.0,
                    text: sub.clone(),
                    font_size: 8.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
            }
        }
        cy + pace_h + 10.0
    }

    fn append_fleet_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) {
        let t = &sink.theme.tokens;
        let fleet_h = (max_y - cy).max(0.0);
        if fleet_h < 60.0 {
            return;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_fleet_sec",
                "decoration",
                bx,
                cy,
                bw,
                fleet_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let online_cnt = self.snapshot.daemons.iter().filter(|d| d.online).count();
        let mut row_y = append_modal_section_header(
            sink,
            "monitor_fleet",
            bx + 10.0,
            cy + 7.0,
            (bw - 20.0).max(24.0),
            "OWO V2 DAEMON FLEET",
            &format!("{online_cnt} / {} ONLINE", self.snapshot.daemons.len()),
        );

        let row_h = 22.0;
        let row_gap = 4.0;
        let row_bg = daemon_row_bg(sink.theme);
        let name_w = (bw * 0.34).clamp(60.0, 210.0);
        let state_w = (bw * 0.16).clamp(40.0, 100.0);
        let cpu_w = (bw * 0.16).clamp(44.0, 96.0);
        let mem_w = (bw * 0.12).clamp(38.0, 72.0);
        for daemon in &self.snapshot.daemons {
            if row_y + row_h > cy + fleet_h - 6.0 {
                break;
            }
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_modal_daemon_{}", daemon.name),
                    "decoration",
                    bx + 10.0,
                    row_y,
                    (bw - 20.0).max(24.0),
                    row_h,
                    row_bg,
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_modal_daemon_pip_{}", daemon.name),
                    "decoration",
                    bx + 18.0,
                    row_y + 8.0,
                    6.0,
                    6.0,
                    if daemon.online { t.ok } else { t.idle },
                )
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("monitor_modal_daemon_name_{}", daemon.name),
                x: bx + 32.0,
                y: row_y + 3.0,
                width: name_w,
                height: 16.0,
                text: daemon.name.clone(),
                font_size: 10.0,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_modal_daemon_state_{}", daemon.name),
                x: bx + bw - 18.0 - mem_w - cpu_w - state_w - 8.0,
                y: row_y + 3.0,
                width: state_w,
                height: 16.0,
                text: if daemon.online { "online" } else { "offline" }.to_owned(),
                font_size: 9.5,
                bold: false,
                color: if daemon.online { t.ok } else { t.muted },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_modal_daemon_cpu_{}", daemon.name),
                x: bx + bw - 18.0 - mem_w - cpu_w,
                y: row_y + 3.0,
                width: cpu_w,
                height: 16.0,
                text: format!("{:.1}% CPU", daemon.cpu_pct),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_modal_daemon_mem_{}", daemon.name),
                x: bx + bw - 16.0 - mem_w,
                y: row_y + 3.0,
                width: mem_w,
                height: 16.0,
                text: format!("{} MB", daemon.mem_mb),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            row_y += row_h + row_gap;
        }
    }

    fn append_wire_modal_body(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) {
        let all_frames = &self.wire_frames;
        let min_seq = all_frames.first().map_or(1, |f| f.seq);
        let max_seq = all_frames.last().map_or(1, |f| f.seq);
        let eff_replay_seq = self
            .replay_seq
            .map_or(max_seq, |r| r.clamp(min_seq, max_seq));
        let sel_frame = self
            .selected_seq
            .and_then(|s| all_frames.iter().find(|f| f.seq == s))
            .or_else(|| all_frames.last());

        let replay_reserve = 82.0;
        let scm_reserve = 38.0;
        let stream_sec_h = (max_y - cy - replay_reserve - scm_reserve - 14.0).max(80.0);
        let t = &sink.theme.tokens;
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_stream_sec",
                "decoration",
                bx,
                cy,
                bw,
                stream_sec_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );

        let inner_x = bx + 10.0;
        let inner_w = (bw - 20.0).max(40.0);
        let inner_max_y = cy + stream_sec_h - 8.0;

        let mut iy = self.append_wire_toolbar(
            [inner_x, cy + 7.0, inner_w, inner_max_y],
            eff_replay_seq,
            sel_frame,
            sink,
        );
        iy = self.append_wire_frame_table(
            [inner_x, iy, inner_w, inner_max_y],
            eff_replay_seq,
            sel_frame,
            sink,
        );
        let _ = self.append_wire_json_inspector(inner_x, iy, inner_w, inner_max_y, sel_frame, sink);

        let after_sec = cy + stream_sec_h + 8.0;
        let after_scm = self.append_wire_scm_strip(bx, after_sec, bw, max_y, sink);
        self.append_wire_replay_bar(
            [bx, after_scm, bw, max_y],
            [min_seq, max_seq, eff_replay_seq],
            sink,
        );
    }

    fn append_wire_toolbar(
        &self,
        bounds: [f64; 4],
        eff_replay_seq: u64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let [bx, cy, bw, max_y] = bounds;
        let t = &sink.theme.tokens;
        let (p50, p99) = self.latency_percentiles_us();
        let all_frames = &self.wire_frames;
        if cy + 54.0 > max_y {
            return cy;
        }

        let bar_y = append_modal_section_header(
            sink,
            "wire_stream",
            bx,
            cy,
            bw,
            "OWOD.SOCK CONTROL-PLANE STREAM",
            &format!("p50 {p50} µs · p99 {p99} µs · {} frames", all_frames.len()),
        );

        let toolbar_h = 28.0;
        let spark_w = (bw * 0.27).clamp(40.0, 168.0);
        let btn_w = ((bw - spark_w) * 0.16).clamp(36.0, 68.0);
        let filter_w = if self.live_mode {
            (bw - spark_w - btn_w - 14.0).max(24.0)
        } else {
            (bw - spark_w - btn_w * 2.0 - 20.0).max(24.0)
        };

        let filter_quad = SceneQuad::new(
            "wire_filter_input",
            "wire_filter",
            bx,
            bar_y,
            filter_w,
            toolbar_h,
            t.term_bg,
        )
        .with_border(t.border, 1.0)
        .with_z_layer(Z_MODAL);
        sink.hit_rects.push(filter_quad.to_layout_rect());
        sink.scene.push_quad(filter_quad);
        let filter_txt = if self.wire_filter.is_empty() {
            "Filter seq, daemon, method (auth, config, pty...)".to_owned()
        } else {
            self.wire_filter.clone()
        };
        sink.scene.push_text(SceneText {
            id: "wire_filter_text".into(),
            x: bx + 8.0,
            y: bar_y + 5.0,
            width: (filter_w - 16.0).max(12.0),
            height: 18.0,
            text: filter_txt,
            font_size: 9.5,
            bold: false,
            color: if self.wire_filter.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let pause_x = bx + filter_w + 6.0;
        push_wire_button(
            sink,
            "wire_toggle_pause",
            [pause_x, bar_y, btn_w, toolbar_h],
            if self.wire_paused { "Resume" } else { "Pause" },
            self.wire_paused,
        );
        if !self.live_mode {
            let add_x = pause_x + btn_w + 6.0;
            push_wire_button(
                sink,
                "wire_add_frame",
                [add_x, bar_y, btn_w, toolbar_h],
                "+ Frame",
                false,
            );
        }

        let spark_x = bx + bw - spark_w;
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_sparkline_box",
                "decoration",
                spark_x,
                bar_y,
                spark_w,
                toolbar_h,
                t.term_bg,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let max_lat = all_frames
            .iter()
            .map(|f| f.latency_us)
            .max()
            .unwrap_or(250)
            .max(250);
        let recent_start = all_frames.len().saturating_sub(24);
        let spark_slice = &all_frames[recent_start..];
        let count = spark_slice.len().max(1) as f64;
        let bar_slot = ((spark_w - 6.0).max(16.0)) / count;
        let spark_bw = (bar_slot - 1.5).max(2.0);
        for (idx, frame) in spark_slice.iter().enumerate() {
            let frac = f64::from(frame.latency_us) / f64::from(max_lat);
            let bh = ((toolbar_h - 6.0) * frac).clamp(3.0, toolbar_h - 6.0);
            let sx = spark_x + 3.0 + (idx as f64) * bar_slot;
            let sy = bar_y + toolbar_h - 3.0 - bh;
            let bar_col = if Some(frame.seq) == sel_frame.map(|f| f.seq) {
                t.accent
            } else if frame.seq > eff_replay_seq {
                t.border
            } else if u64::from(frame.latency_us) >= (u64::from(max_lat) * 3) / 4 {
                t.warn
            } else {
                t.ok
            };
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_spark_bar_{idx}"),
                    "decoration",
                    sx,
                    sy,
                    spark_bw,
                    bh,
                    bar_col,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        bar_y + toolbar_h + 8.0
    }

    fn append_wire_frame_table(
        &self,
        bounds: [f64; 4],
        eff_replay_seq: u64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let [bx, cy, bw, max_y] = bounds;
        let t = &sink.theme.tokens;
        let avail = max_y - cy;
        if avail < 52.0 {
            return cy;
        }
        let list_h = 152.0_f64.min((avail - 108.0).max(52.0)).min(avail);
        sink.scene.push_quad(
            SceneQuad::new("wire_list_box", "decoration", bx, cy, bw, list_h, t.term_bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
        );

        let seq_w = (bw * 0.08).clamp(28.0, 48.0);
        let lat_w = (bw * 0.12).clamp(36.0, 68.0);
        let bytes_w = (bw * 0.11).clamp(32.0, 64.0);
        let rem_w = (bw - seq_w - lat_w - bytes_w - 32.0).max(40.0);
        let route_w = rem_w * 0.44;
        let method_w = rem_w * 0.56;
        let seq_x = bx + 8.0;
        let route_x = seq_x + seq_w + 4.0;
        let method_x = route_x + route_w + 4.0;
        let bytes_x = bx + bw - 8.0 - bytes_w;
        let lat_x = bytes_x - 4.0 - lat_w;

        let cols_y = cy + 4.0;
        let col_specs = [
            ("SEQ", seq_x, seq_w, TextAlign::Left),
            ("ROUTE", route_x, route_w, TextAlign::Left),
            ("METHOD", method_x, method_w, TextAlign::Left),
            ("LAT", lat_x, lat_w, TextAlign::Right),
            ("BYTES", bytes_x, bytes_w, TextAlign::Right),
        ];
        for (ci, (hdr, cx, cw, align)) in col_specs.iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: format!("wire_col_hdr_{ci}"),
                x: *cx,
                y: cols_y,
                width: *cw,
                height: 15.0,
                text: (*hdr).to_owned(),
                font_size: 9.0,
                bold: true,
                color: t.muted,
                align: *align,
                z_layer: Z_MODAL,
            });
        }

        let filtered = self.filtered_frames();
        let mut row_y = cy + 21.0;
        if filtered.is_empty() {
            sink.scene.push_text(SceneText {
                id: "wire_list_empty".into(),
                x: bx + 8.0,
                y: row_y + 4.0,
                width: (bw - 16.0).max(24.0),
                height: 16.0,
                text: "Waiting for live owod.sock frames...".into(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            return cy + list_h + 7.0;
        }
        let strip_bg = wire_row_strip_bg(sink.theme);
        let max_offset = filtered.len().saturating_sub(WIRE_TABLE_VISIBLE_ROWS);
        let offset = self.wire_scroll_offset.min(max_offset);
        for frame in filtered
            .iter()
            .rev()
            .skip(offset)
            .take(WIRE_TABLE_VISIBLE_ROWS)
        {
            if row_y + 20.0 > cy + list_h - 4.0 {
                break;
            }
            let selected = sel_frame.is_some_and(|s| s.seq == frame.seq);
            let is_future = frame.seq > eff_replay_seq;
            let mut row_quad = SceneQuad::new(
                format!("wire_row_{}", frame.seq),
                "wire_row",
                bx + 4.0,
                row_y,
                (bw - 8.0).max(20.0),
                20.0,
                if selected { t.panel_2 } else { strip_bg },
            )
            .with_z_layer(Z_MODAL);
            if selected {
                row_quad = row_quad.with_border(t.accent, 1.5);
            }
            sink.hit_rects.push(row_quad.to_layout_rect());
            sink.scene.push_quad(row_quad);

            let is_metric = frame.method.starts_with("metric.");
            let method_color = if is_metric {
                t.accent_2
            } else if is_future {
                t.muted
            } else {
                t.text
            };
            let lat_color = if is_future {
                t.muted
            } else if is_metric {
                t.accent_2
            } else {
                t.ok
            };

            sink.scene.push_text(SceneText {
                id: format!("wire_row_seq_{}", frame.seq),
                x: seq_x,
                y: row_y + 2.0,
                width: seq_w,
                height: 16.0,
                text: format!("#{}", frame.seq),
                font_size: 9.5,
                bold: true,
                color: if is_future { t.muted } else { t.accent },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_route_{}", frame.seq),
                x: route_x,
                y: row_y + 2.0,
                width: route_w,
                height: 16.0,
                text: format!("{} → {}", frame.src, frame.dst),
                font_size: 9.5,
                bold: false,
                color: if is_future { t.muted } else { t.text },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_method_{}", frame.seq),
                x: method_x,
                y: row_y + 2.0,
                width: method_w,
                height: 16.0,
                text: frame.method.clone(),
                font_size: 9.5,
                bold: true,
                color: method_color,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_lat_{}", frame.seq),
                x: lat_x,
                y: row_y + 2.0,
                width: lat_w,
                height: 16.0,
                text: format!("{} µs", frame.latency_us),
                font_size: 9.5,
                bold: is_metric,
                color: lat_color,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_bytes_{}", frame.seq),
                x: bytes_x,
                y: row_y + 2.0,
                width: bytes_w,
                height: 16.0,
                text: format!("{} B", frame.bytes),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            row_y += 21.0;
        }
        cy + list_h + 7.0
    }

    fn append_wire_json_inspector(
        &self,
        bx: f64,
        mut cy: f64,
        bw: f64,
        max_y: f64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let pre_h = (max_y - cy - 16.0).clamp(48.0, 106.0);
        if cy + 16.0 + pre_h > max_y + 1.0 {
            return cy;
        }
        sink.scene.push_text(SceneText {
            id: "wire_pre_hdr".into(),
            x: bx,
            y: cy,
            width: bw * 0.62,
            height: 14.0,
            text: "Redacted JSON Payload Inspector".into(),
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let seq_meta = sel_frame.map_or_else(
            || "none".into(),
            |f| format!("seq #{} @ {}", f.seq, format_ts_hms_ms(f.ts_ms)),
        );
        sink.scene.push_text(SceneText {
            id: "wire_pre_seq".into(),
            x: bx + bw * 0.62,
            y: cy,
            width: bw * 0.38,
            height: 14.0,
            text: seq_meta,
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        cy += 15.0;

        sink.scene.push_quad(
            SceneQuad::new("wire_pre_box", "decoration", bx, cy, bw, pre_h, t.term_bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
        );
        let max_chars = ((bw - 18.0) / 5.9).floor().max(24.0) as usize;
        let max_lines = ((pre_h - 10.0) / 14.0).floor().clamp(3.0, 7.0) as usize;
        let preview_lines = format_redacted_preview_lines(sel_frame, max_chars, max_lines);
        for (li, line) in preview_lines.into_iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: format!("wire_pre_line_{li}"),
                x: bx + 9.0,
                y: cy + 5.0 + (li as f64) * 14.0,
                width: (bw - 18.0).max(24.0),
                height: 14.0,
                text: line,
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }
        cy + pre_h + 6.0
    }

    fn append_wire_scm_strip(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let scm_h = 30.0;
        if cy + scm_h > max_y {
            return cy;
        }
        let card_w = ((bw - 8.0) * 0.5).max(40.0);
        let pill_w = (card_w * 0.37).clamp(48.0, 108.0);
        let scm_cards: [(String, String, bool); 2] = if self.live_mode {
            let pty_title = match self.active_pty_session.as_deref() {
                Some(sid) if !sid.is_empty() => format!("PTY socketpair · {sid}"),
                _ => "PTY socketpair".to_owned(),
            };
            let (pty_pill, pty_ok) = match self.active_pty_fd {
                Some(fd) => (format!("live · fd={fd}"), true),
                None => ("detached".to_owned(), false),
            };
            let (shm_pill, shm_ok) = if self.shm_attached {
                ("attached".to_owned(), true)
            } else {
                ("idle".to_owned(), false)
            };
            [
                (pty_title, pty_pill, pty_ok),
                ("Buddy slot SHM".to_owned(), shm_pill, shm_ok),
            ]
        } else {
            [
                (
                    "SCM_RIGHTS vt100 socketpair".to_owned(),
                    "<0.3ms · fd=14".to_owned(),
                    true,
                ),
                (
                    "SCM_RIGHTS rms 4KiB shm".to_owned(),
                    "zero-copy · fd=19".to_owned(),
                    true,
                ),
            ]
        };
        for (si, (title, pill, is_ok)) in scm_cards.iter().enumerate() {
            let sx = bx + (si as f64) * (card_w + 8.0);
            let pill_col = if *is_ok { t.ok } else { t.muted };
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_scm_card_{si}"),
                    "decoration",
                    sx,
                    cy,
                    card_w,
                    scm_h,
                    t.panel_2,
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("wire_scm_title_{si}"),
                x: sx + 9.0,
                y: cy + 6.0,
                width: (card_w - pill_w - 18.0).max(20.0),
                height: 18.0,
                text: title.clone(),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_scm_pill_{si}"),
                    "decoration",
                    sx + card_w - pill_w - 7.0,
                    cy + 6.0,
                    pill_w,
                    18.0,
                    pill_bg(sink.theme),
                )
                .with_border(pill_col, 1.0)
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("wire_scm_pill_txt_{si}"),
                x: sx + card_w - pill_w - 5.0,
                y: cy + 6.0,
                width: (pill_w - 4.0).max(12.0),
                height: 18.0,
                text: pill.clone(),
                font_size: 8.5,
                bold: false,
                color: pill_col,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        }
        cy + scm_h + 8.0
    }

    fn append_wire_replay_bar(
        &self,
        bounds: [f64; 4],
        seq_range: [u64; 3],
        sink: &mut ModalSink<'_>,
    ) {
        let [bx, cy, bw, max_y] = bounds;
        let [min_seq, max_seq, eff_replay_seq] = seq_range;
        let t = &sink.theme.tokens;
        let avail = max_y - cy;
        if avail < 60.0 {
            return;
        }
        let replay_h = avail.clamp(60.0, 82.0);
        let summary = self.replay_summary();
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_bar",
                "wire_replay",
                bx,
                cy,
                bw,
                replay_h,
                t.panel_2,
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_MODAL),
        );
        sink.scene.push_text(SceneText {
            id: "wire_replay_title".into(),
            x: bx + 10.0,
            y: cy + 5.0,
            width: bw * 0.64,
            height: 15.0,
            text: "Deterministic Time-Travel Replay: step(state, event)".into(),
            font_size: 9.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        sink.scene.push_text(SceneText {
            id: "wire_replay_counter".into(),
            x: bx + bw * 0.64,
            y: cy + 5.0,
            width: (bw * 0.36 - 10.0).max(20.0),
            height: 15.0,
            text: format!(
                "Frame #{eff_replay_seq} / #{max_seq} ({})",
                if self.replay_seq.is_none() {
                    "LIVE"
                } else {
                    "SCRUBBED"
                }
            ),
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });

        let ctrl_y = cy + 25.0;
        push_wire_button(
            sink,
            "wire_replay_prev",
            [bx + 10.0, ctrl_y, 24.0, 22.0],
            "<",
            false,
        );

        let live_w = 48.0;
        let next_x = (bx + bw - 10.0 - live_w - 6.0 - 24.0).max(bx + 44.0);
        let track_x = bx + 42.0;
        let track_w = (next_x - 8.0 - track_x).max(16.0);
        let track_quad = SceneQuad::new(
            "wire_replay_track",
            "wire_action",
            track_x,
            ctrl_y + 8.0,
            track_w,
            6.0,
            t.surface,
        )
        .with_border(t.border, 1.0)
        .with_radius(3.0)
        .with_z_layer(Z_MODAL);
        let mut track_hit = track_quad.to_layout_rect();
        track_hit.y = ctrl_y + 2.0;
        track_hit.height = 18.0;
        sink.hit_rects.push(track_hit);
        sink.scene.push_quad(track_quad);

        let span = max_seq.saturating_sub(min_seq).max(1) as f64;
        let frac = (eff_replay_seq.saturating_sub(min_seq) as f64 / span).clamp(0.0, 1.0);
        let fill_w = (track_w * frac).max(4.0);
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_fill",
                "decoration",
                track_x,
                ctrl_y + 8.0,
                fill_w,
                6.0,
                t.accent,
            )
            .with_radius(3.0)
            .with_z_layer(Z_MODAL),
        );
        let thumb_sz = 12.0;
        let thumb_x = (track_x + fill_w - thumb_sz * 0.5)
            .clamp(track_x, (track_x + track_w - thumb_sz).max(track_x));
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_thumb",
                "decoration",
                thumb_x,
                ctrl_y + 5.0,
                thumb_sz,
                thumb_sz,
                t.accent,
            )
            .with_radius(6.0)
            .with_z_layer(Z_MODAL),
        );

        push_wire_button(
            sink,
            "wire_replay_next",
            [next_x, ctrl_y, 24.0, 22.0],
            ">",
            false,
        );
        let is_live = self.replay_seq.is_none();
        let live_x = bx + bw - 10.0 - live_w;
        push_wire_button(
            sink,
            "wire_replay_live",
            [live_x, ctrl_y, live_w, 22.0],
            "Live",
            is_live,
        );

        sink.scene.push_text(SceneText {
            id: "wire_replay_status".into(),
            x: bx + 10.0,
            y: cy + replay_h - 20.0,
            width: (bw - 20.0).max(20.0),
            height: 15.0,
            text: format!(
                "mode: {}  config_rev: #{}  session: {}  link: {}  last: {} (#{})",
                summary.mode,
                summary.config_rev,
                summary.active_session,
                summary.link_state,
                summary.last_method,
                summary.seq
            ),
            font_size: 9.0,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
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
                    SceneQuad::new(
                        "monitor_view",
                        "monitor_view",
                        x + 2.0,
                        y + 2.0,
                        w - 4.0,
                        h - 4.0,
                        t.panel,
                    ),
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
                let n = self.snapshot.cpu_cores.len().clamp(1, 16);
                let gap = 4.0_f64.min((inner_w - 16.0) * 0.04);
                let bw = (((inner_w - 16.0) - gap * (n as f64 - 1.0)) / (n as f64)).max(2.0);
                for (idx, &pct) in self.snapshot.cpu_cores.iter().take(16).enumerate() {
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

                let ram_top = cores_top + cores_h + 12.0;
                let ram = compute_ram_segments(&self.snapshot, inner_w);
                quads.push(SceneQuad::new(
                    "monitor_ram_track",
                    "decoration",
                    x + pad,
                    ram_top,
                    inner_w,
                    12.0,
                    t.surface,
                ));
                if ram.active_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_active",
                        "decoration",
                        x + pad,
                        ram_top,
                        ram.active_w,
                        12.0,
                        t.accent,
                    ));
                }
                if ram.wired_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_wired",
                        "decoration",
                        x + pad + ram.active_w,
                        ram_top,
                        ram.wired_w,
                        12.0,
                        t.warn,
                    ));
                }
                if ram.cached_w > 0.0 {
                    quads.push(SceneQuad::new(
                        "monitor_ram_cached",
                        "decoration",
                        x + pad + ram.active_w + ram.wired_w,
                        ram_top,
                        ram.cached_w,
                        12.0,
                        t.ok,
                    ));
                }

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

                let frames = self.filtered_frames();
                let mut row_y = y + 74.0;
                let max_list_y = (y + h - 120.0).max(row_y + 24.0);
                let max_offset = frames.len().saturating_sub(WIRE_TABLE_VISIBLE_ROWS);
                let offset = self.wire_scroll_offset.min(max_offset);
                for frame in frames.iter().rev().skip(offset).take(12) {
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

struct ModalSink<'a> {
    theme: &'a ResolvedTheme,
    scene: &'a mut RenderScene,
    hit_rects: &'a mut Vec<LayoutRect>,
}

fn is_light_theme(theme: &ResolvedTheme) -> bool {
    theme.palette_id == "paper-light"
}

fn modal_scrim_color(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 82)
    } else {
        ColorRgba::rgba(4, 6, 10, 189)
    }
}

fn pill_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 97)
    }
}

fn subtle_track_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 24)
    } else {
        ColorRgba::rgba(255, 255, 255, 20)
    }
}

fn daemon_row_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 46)
    }
}

fn wire_row_strip_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 8)
    } else {
        ColorRgba::rgba(255, 255, 255, 6)
    }
}

fn contrast_on_accent(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgb(0xff, 0xff, 0xff)
    } else {
        ColorRgba::rgb(0x0b, 0x0d, 0x12)
    }
}

fn append_modal_section_header(
    sink: &mut ModalSink<'_>,
    id_prefix: &str,
    x: f64,
    y: f64,
    width: f64,
    title: &str,
    right_label: &str,
) -> f64 {
    let t = &sink.theme.tokens;
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_hdr"),
        x,
        y,
        width: width * 0.56,
        height: 15.0,
        text: title.to_owned(),
        font_size: 10.0,
        bold: true,
        color: t.accent,
        align: TextAlign::Left,
        z_layer: Z_MODAL,
    });
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_summary"),
        x: x + width * 0.56,
        y,
        width: (width * 0.44).max(20.0),
        height: 15.0,
        text: right_label.to_owned(),
        font_size: 9.5,
        bold: true,
        color: t.accent,
        align: TextAlign::Right,
        z_layer: Z_MODAL,
    });
    sink.scene.push_quad(
        SceneQuad::new(
            format!("{id_prefix}_rule"),
            "decoration",
            x,
            y + 17.0,
            width,
            1.0,
            t.border,
        )
        .with_z_layer(Z_MODAL),
    );
    y + 23.0
}

struct RamSegments {
    active_gb: f64,
    wired_gb: f64,
    cached_gb: f64,
    used_gb: f64,
    total_gb: f64,
    active_w: f64,
    wired_w: f64,
    cached_w: f64,
}

fn compute_ram_segments(snapshot: &MonitorSnapshot, track_w: f64) -> RamSegments {
    let clean_gb = |v: f32| {
        if v.is_finite() && v > 0.0 {
            f64::from(v)
        } else {
            0.0
        }
    };
    let active_gb = clean_gb(snapshot.ram_active_gb);
    let wired_gb = clean_gb(snapshot.ram_wired_gb);
    let cached_gb = clean_gb(snapshot.ram_cached_gb);
    let total_gb = clean_gb(snapshot.ram_total_gb).max(1.0);
    let used_gb = active_gb + wired_gb + cached_gb;
    let active_w = (track_w * (active_gb / total_gb)).clamp(0.0, track_w);
    let wired_w = (track_w * (wired_gb / total_gb)).clamp(0.0, (track_w - active_w).max(0.0));
    let cached_w =
        (track_w * (cached_gb / total_gb)).clamp(0.0, (track_w - active_w - wired_w).max(0.0));
    RamSegments {
        active_gb,
        wired_gb,
        cached_gb,
        used_gb,
        total_gb,
        active_w,
        wired_w,
        cached_w,
    }
}

fn push_wire_button(sink: &mut ModalSink<'_>, id: &str, rect: [f64; 4], label: &str, active: bool) {
    let t = &sink.theme.tokens;
    let [bx, by, bw, bh] = rect;
    let quad = SceneQuad::new(
        id,
        "wire_action",
        bx,
        by,
        bw,
        bh,
        if active { t.accent } else { t.panel_2 },
    )
    .with_border(if active { t.accent } else { t.border }, 2.0)
    .with_z_layer(Z_MODAL);
    sink.hit_rects.push(quad.to_layout_rect());
    sink.scene.push_quad(quad);
    sink.scene.push_text(SceneText {
        id: format!("{id}_txt"),
        x: bx + 2.0,
        y: by + 2.0,
        width: (bw - 4.0).max(8.0),
        height: (bh - 4.0).max(8.0),
        text: label.to_owned(),
        font_size: 9.5,
        bold: true,
        color: if active {
            contrast_on_accent(sink.theme)
        } else {
            t.text
        },
        align: TextAlign::Center,
        z_layer: Z_MODAL,
    });
}

fn extract_duration_us(obj: &Map<String, Value>) -> u32 {
    let raw = obj
        .get("payload")
        .and_then(|p| p.get("duration_us"))
        .or_else(|| obj.get("duration_us"));
    match raw {
        Some(v) => {
            if let Some(u) = v.as_u64() {
                u32::try_from(u).unwrap_or(u32::MAX)
            } else if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    f.round().min(f64::from(u32::MAX)) as u32
                } else {
                    0
                }
            } else {
                0
            }
        }
        None => 0,
    }
}

fn format_ts_hms_ms(ts_ms: u64) -> String {
    let day_ms = ts_ms % 86_400_000;
    let h = day_ms / 3_600_000;
    let m = (day_ms / 60_000) % 60;
    let s = (day_ms / 1_000) % 60;
    let ms = day_ms % 1_000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn format_redacted_preview_lines(
    frame: Option<&WireFrame>,
    max_chars: usize,
    max_lines: usize,
) -> Vec<String> {
    let Some(f) = frame else {
        return vec!["{}".to_owned()];
    };
    let clean_payload = scrub_wire_payload(f.payload.clone());
    let display_payload = clean_payload
        .as_object()
        .and_then(|obj| {
            if obj.contains_key("message") {
                obj.get("payload")
            } else {
                None
            }
        })
        .unwrap_or(&clean_payload);
    let payload_compact =
        serde_json::to_string(display_payload).unwrap_or_else(|_| "{}".to_owned());
    let raw_lines = [
        "{".to_owned(),
        format!("  \"seq\": {},", f.seq),
        format!("  \"ts\": \"{}\",", format_ts_hms_ms(f.ts_ms)),
        format!("  \"route\": \"{} → {}\",", f.src, f.dst),
        format!("  \"method\": \"{}\",", f.method),
        format!(
            "  \"latency_us\": {}, \"bytes\": {},",
            f.latency_us, f.bytes
        ),
        format!("  \"payload\": {payload_compact}"),
    ];
    let max_c = max_chars.max(20);
    let mut out = Vec::with_capacity(max_lines);
    if max_lines <= 6 {
        for line in raw_lines.iter().take(max_lines.saturating_sub(1)) {
            out.push(truncate_line(line, max_c));
        }
        if max_lines > 0 {
            if let Some(payload_line) = raw_lines.last() {
                out.push(truncate_line(payload_line, max_c));
            }
        }
    } else {
        for line in raw_lines.iter().take(max_lines) {
            out.push(truncate_line(line, max_c));
        }
    }
    out
}

fn truncate_line(line: &str, max_c: usize) -> String {
    if line.chars().count() <= max_c {
        return line.to_owned();
    }
    let mut s: String = line.chars().take(max_c.saturating_sub(3)).collect();
    s.push_str("...");
    s
}
