//! Real-time Product Constellation & Data-Flow Visualization for `Cmd+M x2` Wire Inspector
//! (`OwO-Workshop/owo-core#392`, Figma Master File `bf6tRtZXkCbFK4kNMfH9gc` nodes `5:61`, `16:382`).
//!
//! Pure reducer (`ConstellationState::step` / `advance_to` / `sync_to_replay`) and shared
//! scene builder emitting `SceneGlow`, `SceneQuad`, `SceneSprite` (static `PxIcon`s only), and
//! `SceneText` on `Z_MODAL + 1` (glows/traces/tiles) and `Z_MODAL + 2` (traveling `6×6` pixel
//! packets) so GPU (`MetalSceneRenderer`) and CPU (`SceneRasterTarget`) render identically.

use std::collections::VecDeque;

use owo_ctl::LayoutRect;
use serde_json::Value;

use crate::fps_overlay::FpsHistory;
use crate::monitor_wire::{MonitorSnapshot, WireFrame};
use crate::palette::{PaletteTokens, ResolvedTheme};
use crate::px_icon::PxIcon;
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneGlow, SceneQuad, SceneText, TextAlign, Z_MODAL,
};
use crate::right_panel::{is_light_theme, push_px_icon_themed};
use crate::{DisplayMode, TARGET_REFRESH_HZ};

/// Z-layer for constellation glows, PCB bus traces, hub, and product tiles (`Z_MODAL + 1 = 51`).
pub const Z_CONSTELLATION_BASE: u8 = Z_MODAL + 1;

/// Z-layer for traveling square `6×6` pixel packets & specular pips (`Z_MODAL + 2 = 52`).
pub const Z_CONSTELLATION_PULSE: u8 = Z_MODAL + 2;

/// Constellation section height on standard viewports (`viewport_h >= 760px`).
pub const CONSTELLATION_HEIGHT_NORMAL: f64 = 164.0;

/// Constellation section height on compact viewports (`420px <= viewport_h < 760px`).
pub const CONSTELLATION_HEIGHT_COMPACT: f64 = 136.0;

/// Viewport height threshold below which the constellation section is cleanly omitted.
pub const CONSTELLATION_MIN_VIEWPORT_H: f64 = 420.0;

/// Viewport height threshold separating compact and normal constellation heights.
pub const CONSTELLATION_COMPACT_VIEWPORT_H: f64 = 760.0;

/// Duration of one traveling pixel packet from tile to hub (or hub to tile).
pub const PULSE_TRAVEL_MS: u64 = 480;

/// Duration of the tile and trace error flash on `ResErr` / error-status frames.
pub const ERROR_FLASH_MS: u64 = 900;

/// Sliding window in milliseconds used to compute hub frames-per-second rate.
pub const RATE_WINDOW_MS: u64 = 2_000;

/// Minimum modal body width required to render planar hub-and-spoke tiles without overlap.
pub const CONSTELLATION_MIN_BODY_W: f64 = 320.0;

/// Maximum simultaneous animated pulses retained to bound per-frame draw cost.
pub const MAX_ACTIVE_PULSES: usize = 32;

/// Number of planar spoke product tiles (4 left + 4 right).
pub const SPOKE_COUNT: usize = 8;

/// Idle timeout in milliseconds after which delivered Mux FPS reports `MUX IDLE`.
pub const FPS_IDLE_TIMEOUT_MS: f32 = 1_000.0;

/// Healthy frame-render ceiling (120 Hz budget in ms); slower frames surface `t.warn`.
pub const RENDER_MS_WARN_THRESHOLD: f32 = 8.3;

/// Critical frame-render ceiling (60 Hz budget in ms); slower frames surface `t.err`.
pub const RENDER_MS_ERR_THRESHOLD: f32 = 16.6;

/// Demand-paced cadence threshold in Hz below which low delivered FPS reflects intentional
/// idle/ambient pacing (`8 Hz` / `2 Hz` / `0 Hz`) rather than high-rate frame drops.
const DEMAND_PACED_LOW_HZ_THRESHOLD: u32 = 30;

/// Lightweight live Mux frame cadence & render duration snapshot pushed from [`FpsHistory`]
/// before painting the Wire Inspector (`OwO-Workshop/owo-core#392`, `#410`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MuxFrameStats {
    /// Rolling delivered display cadence FPS, or `None` when parked/idle.
    pub fps: Option<f32>,
    /// Most recent raster + present wall duration in milliseconds.
    pub render_ms: Option<f32>,
    /// Active display maximum refresh rate in Hz (e.g. 60 or 120).
    pub display_hz: u32,
    /// Active frame-pacer target rate in Hz when demand-paced (`Some(8)` / `Some(2)` for Fun
    /// ambient or blinking pip, `Some(0)` for discrete-dirty/idle, `Some(display_hz)` for
    /// active high-rate motion), or `None` when targeting high-rate `display_hz`.
    pub target_hz: Option<u32>,
}

impl Default for MuxFrameStats {
    fn default() -> Self {
        Self {
            fps: None,
            render_ms: None,
            display_hz: TARGET_REFRESH_HZ,
            target_hz: None,
        }
    }
}

fn format_render_ms(ms: f32) -> String {
    if ms < 1.0 {
        "<1ms".to_owned()
    } else {
        format!("{}ms", ms.round().clamp(1.0, 999.0) as u32)
    }
}

impl MuxFrameStats {
    /// Samples live delivered FPS from the host's [`FpsHistory`] without allocating or waking
    /// `CVDisplayLink`. When no frame was presented within [`FPS_IDLE_TIMEOUT_MS`], reports idle.
    #[must_use]
    pub fn from_fps_history(
        history: &FpsHistory,
        elapsed_since_last_frame_ms: Option<f32>,
        display_hz: u32,
    ) -> Self {
        Self::from_fps_history_with_target(history, elapsed_since_last_frame_ms, display_hz, None)
    }

    /// Samples live delivered FPS and render duration alongside the active frame-pacer target Hz
    /// so healthy demand-paced idle (`8 Hz` / `2 Hz` / `0 Hz` with `render_ms <= 8.3ms`) displays
    /// calmly without falsely alerting red (`OwO-Workshop/owo-core#410`).
    #[must_use]
    pub fn from_fps_history_with_target(
        history: &FpsHistory,
        elapsed_since_last_frame_ms: Option<f32>,
        display_hz: u32,
        target_hz: Option<u32>,
    ) -> Self {
        let hz = display_hz.max(1);
        if history.is_empty() {
            return Self {
                fps: None,
                render_ms: None,
                display_hz: hz,
                target_hz: None,
            };
        }
        let last_render = Some(history.last_render_ms());
        let is_stale =
            elapsed_since_last_frame_ms.is_some_and(|ms| !ms.is_finite() || ms > FPS_IDLE_TIMEOUT_MS);
        if is_stale {
            return Self {
                fps: None,
                render_ms: last_render,
                display_hz: hz,
                target_hz: None,
            };
        }
        let rolling = history.rolling_fps();
        let fps = (rolling.is_finite() && rolling >= 1.0).then_some(rolling);
        Self {
            fps,
            render_ms: last_render,
            display_hz: hz,
            target_hz,
        }
    }

    /// Returns the sanitized positive FPS value when actively rendering, or `None` when idle.
    #[must_use]
    pub fn active_fps(&self) -> Option<f32> {
        self.fps.filter(|f| f.is_finite() && *f > 0.0)
    }

    fn valid_render_ms(&self) -> Option<f32> {
        self.render_ms.filter(|ms| ms.is_finite() && *ms >= 0.0)
    }

    const fn demand_paced_low_hz(&self) -> Option<u32> {
        match self.target_hz {
            Some(hz) if hz < DEMAND_PACED_LOW_HZ_THRESHOLD => Some(hz),
            _ => None,
        }
    }

    /// Crisp Wire Inspector header pill label (`MUX 120 FPS`, `MUX 8 Hz · 2ms`, or `MUX IDLE`).
    #[must_use]
    pub fn header_label(&self) -> String {
        if let Some(target_hz) = self.demand_paced_low_hz() {
            if target_hz == 0 {
                return match self.valid_render_ms() {
                    Some(ms) if ms > RENDER_MS_WARN_THRESHOLD => {
                        format!("MUX IDLE · {}", format_render_ms(ms))
                    }
                    _ => "MUX IDLE".to_owned(),
                };
            }
            return match self.valid_render_ms() {
                Some(ms) => format!("MUX {target_hz} Hz · {}", format_render_ms(ms)),
                None => format!("MUX {target_hz} Hz"),
            };
        }
        match self.active_fps() {
            Some(fps) => format!("MUX {} FPS", fps.round().clamp(1.0, 999.0) as u32),
            None => "MUX IDLE".to_owned(),
        }
    }

    /// Compact `owo-mux` constellation tile metric (`120 FPS`, `8 Hz`, `22ms`, or `IDLE`).
    #[must_use]
    pub fn tile_metric_label(&self) -> String {
        if let Some(target_hz) = self.demand_paced_low_hz() {
            if let Some(ms) = self
                .valid_render_ms()
                .filter(|&ms| ms > RENDER_MS_WARN_THRESHOLD)
            {
                return format_render_ms(ms);
            }
            return if target_hz == 0 {
                "IDLE".to_owned()
            } else {
                format!("{target_hz} Hz")
            };
        }
        match self.active_fps() {
            Some(fps) => format!("{} FPS", fps.round().clamp(1.0, 999.0) as u32),
            None => "IDLE".to_owned(),
        }
    }

    /// Figma-First threshold color:
    /// - Demand-paced low-rate (`8 Hz` / `2 Hz` / `0 Hz`): calm `t.ok` (`> 0 Hz`) or `t.muted`
    ///   (`0 Hz` idle) whenever `render_ms <= 8.3ms`; escalates to `t.warn` (`> 8.3ms`) or
    ///   `t.err` (`> 16.6ms`) only on genuinely slow frames.
    /// - High-rate motion (`>= 30 Hz` target): `t.ok` (`>= 55 FPS` & `<= 8.3ms`), `t.warn`
    ///   (`30..55 FPS` or `> 8.3ms`), `t.err` (`< 30 FPS` or `> 16.6ms`), `t.muted` when parked.
    #[must_use]
    pub fn color(&self, tokens: &PaletteTokens) -> ColorRgba {
        let render_ms = self.valid_render_ms();
        if let Some(target_hz) = self.demand_paced_low_hz() {
            if render_ms.is_some_and(|ms| ms > RENDER_MS_ERR_THRESHOLD) {
                return tokens.err;
            }
            if render_ms.is_some_and(|ms| ms > RENDER_MS_WARN_THRESHOLD) {
                return tokens.warn;
            }
            return if target_hz == 0 {
                tokens.muted
            } else {
                tokens.ok
            };
        }
        match self.active_fps().map(|f| f.round().clamp(1.0, 999.0)) {
            Some(fps) => {
                if render_ms.is_some_and(|ms| ms > RENDER_MS_ERR_THRESHOLD) || fps < 30.0 {
                    tokens.err
                } else if render_ms.is_some_and(|ms| ms > RENDER_MS_WARN_THRESHOLD) || fps < 55.0 {
                    tokens.warn
                } else {
                    tokens.ok
                }
            }
            None => tokens.muted,
        }
    }
}

/// Canonical 6-family control-plane verb classification for constellation pulse & trace colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerbFamily {
    Service,
    Config,
    StateEvent,
    Log,
    Stream,
    Error,
}

impl VerbFamily {
    /// Classifies a wire frame's `method` and scrubbed `payload` into one of the 6 verb families.
    #[must_use]
    pub fn classify(method: &str, payload: &Value) -> Self {
        let lower = method.trim().to_ascii_lowercase();
        let payload_is_error = payload.as_object().is_some_and(|obj| {
            let has_err_obj = obj.get("error").is_some_and(|v| !v.is_null());
            let bad_status = obj.get("status").and_then(Value::as_str).is_some_and(|s| {
                s.eq_ignore_ascii_case("error")
                    || s.eq_ignore_ascii_case("err")
                    || s.eq_ignore_ascii_case("failed")
            });
            let err_level = obj
                .get("level")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("error"));
            has_err_obj || bad_status || err_level
        });
        let method_is_error = lower == "error"
            || lower.starts_with("error.")
            || lower.ends_with(".error")
            || lower.ends_with(".err")
            || lower.ends_with(".failed")
            || lower.contains("degraded");
        if payload_is_error || method_is_error {
            return Self::Error;
        }
        if lower == "stream.open"
            || lower.starts_with("stream.")
            || lower.contains("attach_fd")
            || lower.contains("_shm")
        {
            return Self::Stream;
        }
        if lower.starts_with("config.") {
            return Self::Config;
        }
        if lower.starts_with("state.")
            || lower.starts_with("events.")
            || lower.starts_with("event.")
            || lower.ends_with(".state")
        {
            return Self::StateEvent;
        }
        if lower.starts_with("log.") || lower.starts_with("metric.") {
            return Self::Log;
        }
        Self::Service
    }

    /// Resolves the Figma-First Dark/Light accent token for this verb family.
    #[must_use]
    pub fn color(self, theme: &ResolvedTheme) -> ColorRgba {
        let t = &theme.tokens;
        let light = is_light_theme(theme);
        match self {
            Self::Service => t.warn,
            Self::Config => t.accent,
            Self::StateEvent => {
                if light {
                    ColorRgba::rgb(0x7c, 0x3a, 0xed)
                } else {
                    ColorRgba::rgb(0xa7, 0x8b, 0xfa)
                }
            }
            Self::Log => t.ok,
            Self::Stream => {
                if light {
                    t.accent_2
                } else {
                    ColorRgba::rgb(0x38, 0xbd, 0xf8)
                }
            }
            Self::Error => t.err,
        }
    }
}

/// Direction of a traveling packet along a planar hub-and-spoke trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PulseDirection {
    /// Request / emit traveling from product tile into `owod`.
    Inbound,
    /// Response / delta / event traveling from `owod` out to product tile.
    Outbound,
}

/// Active traveling packet on one spoke trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConstellationPulse {
    pub id: u64,
    pub slot_idx: usize,
    pub verb: VerbFamily,
    pub direction: PulseDirection,
    pub started_ms: u64,
    pub duration_ms: u64,
    /// Optional frozen progress (`0..=1000` permille) used during deterministic replay scrubbing.
    pub frozen_permille: Option<u16>,
}

impl ConstellationPulse {
    /// Returns normalized travel progress in `0.0..=1.0` at `now_ms`.
    #[must_use]
    pub fn progress_at(&self, now_ms: u64) -> f64 {
        if let Some(pm) = self.frozen_permille {
            return (f64::from(pm.min(1000))) / 1000.0;
        }
        if self.duration_ms == 0 {
            return 1.0;
        }
        let elapsed = now_ms.saturating_sub(self.started_ms);
        (elapsed as f64 / self.duration_ms as f64).clamp(0.0, 1.0)
    }

    /// Returns `true` when this pulse has finished traveling at `now_ms`.
    #[must_use]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.frozen_permille.is_none()
            && now_ms >= self.started_ms.saturating_add(self.duration_ms)
    }
}

/// Live registration & error health state rendered on each constellation node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeHealth {
    Online,
    Degraded,
    Offline,
}

/// Per-spoke telemetry & flash state inside [`ConstellationState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstellationNodeState {
    pub service_id: String,
    pub display_name: String,
    pub icon: PxIcon,
    pub last_verb: Option<VerbFamily>,
    pub last_direction: Option<PulseDirection>,
    pub error_flash_until_ms: Option<u64>,
    pub frame_count: u64,
}

const CANONICAL_SPOKES: [(&str, &str, PxIcon); SPOKE_COUNT] = [
    // 4 Left spokes (top -> bottom)
    ("mux", "owo-mux", PxIcon::Panel),
    ("ptyd", "owo-ptyd", PxIcon::Terminal),
    ("auth", "owo-authd", PxIcon::Plug),
    ("cli", "owo-cli", PxIcon::Cmd),
    // 4 Right spokes (top -> bottom)
    ("buddy", "owo-buddyd", PxIcon::Buddy),
    ("hw", "owo-hw-broker", PxIcon::Hardware),
    ("speak", "owo-speak", PxIcon::Mic),
    ("macros", "owo-macros", PxIcon::Macros),
];

const DYNAMIC_PEER_SLOT: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedEndpoint {
    Hub,
    Spoke(usize),
    DynamicPeer(String),
}

fn resolve_endpoint(raw: &str) -> ResolvedEndpoint {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "" | "owod" | "hub" | "kernel" | "control" => ResolvedEndpoint::Hub,
        "mux" | "owo-mux" => ResolvedEndpoint::Spoke(0),
        "ptyd" | "owo-ptyd" => ResolvedEndpoint::Spoke(1),
        "auth" | "authd" | "owo-authd" => ResolvedEndpoint::Spoke(2),
        "cli" | "owo-cli" | "owo" => ResolvedEndpoint::Spoke(3),
        "buddy" | "buddyd" | "owo-buddyd" => ResolvedEndpoint::Spoke(4),
        "hw" | "hw-broker" | "owo-hw-broker" | "owo-terminal" | "owo-pad" => {
            ResolvedEndpoint::Spoke(5)
        }
        "speak" | "owo-speak" => ResolvedEndpoint::Spoke(6),
        "macros" | "owo-macros" => ResolvedEndpoint::Spoke(7),
        other => {
            let sid = other.strip_prefix("owo-").filter(|s| !s.is_empty()).unwrap_or(other);
            ResolvedEndpoint::DynamicPeer(sid.to_owned())
        }
    }
}

fn canonical_nodes() -> [ConstellationNodeState; SPOKE_COUNT] {
    std::array::from_fn(|i| {
        let (sid, name, icon) = CANONICAL_SPOKES[i];
        ConstellationNodeState {
            service_id: sid.to_owned(),
            display_name: name.to_owned(),
            icon,
            last_verb: None,
            last_direction: None,
            error_flash_until_ms: None,
            frame_count: 0,
        }
    })
}

/// Pure reducer state for the `Cmd+M x2` Wire Inspector Product Constellation.
///
/// Starts completely quiet with zero synthetic pulses. All pulse and flash expiry timestamps use
/// one monotonic millisecond clock (`now_ms`) supplied by [`Self::step`] and [`Self::advance_to`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstellationState {
    nodes: [ConstellationNodeState; SPOKE_COUNT],
    hub_last_verb: Option<VerbFamily>,
    hub_error_flash_until_ms: Option<u64>,
    hub_frame_count: u64,
    pulses: Vec<ConstellationPulse>,
    next_pulse_id: u64,
    recent_frame_ts: VecDeque<u64>,
    now_ms: u64,
    scrubbed_seq: Option<u64>,
}

impl Default for ConstellationState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstellationState {
    /// Creates an empty, idle constellation state with ZERO synthetic pulses.
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: canonical_nodes(),
            hub_last_verb: None,
            hub_error_flash_until_ms: None,
            hub_frame_count: 0,
            pulses: Vec::new(),
            next_pulse_id: 1,
            recent_frame_ts: VecDeque::new(),
            now_ms: 0,
            scrubbed_seq: None,
        }
    }

    /// Returns the 8 spoke nodes (indices `0..4` left, `4..8` right).
    #[must_use]
    pub fn nodes(&self) -> &[ConstellationNodeState; SPOKE_COUNT] {
        &self.nodes
    }

    /// Returns currently active (or replay-frozen) pulses.
    #[must_use]
    pub fn pulses(&self) -> &[ConstellationPulse] {
        &self.pulses
    }

    /// Total frames reduced through the central `owod` hub.
    #[must_use]
    pub const fn hub_frame_count(&self) -> u64 {
        self.hub_frame_count
    }

    /// Last verb family observed by the `owod` hub.
    #[must_use]
    pub const fn hub_last_verb(&self) -> Option<VerbFamily> {
        self.hub_last_verb
    }

    /// Current monotonic clock timestamp of the reducer.
    #[must_use]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Active scrubbed sequence number when synchronized with replay scrubbing, or `None` when live.
    #[must_use]
    pub const fn scrubbed_seq(&self) -> Option<u64> {
        self.scrubbed_seq
    }

    /// Computes recent hub frame rate in frames/second over [`RATE_WINDOW_MS`].
    #[must_use]
    pub fn frames_per_sec(&self) -> f32 {
        if self.recent_frame_ts.is_empty() {
            return 0.0;
        }
        (self.recent_frame_ts.len() as f32) / (RATE_WINDOW_MS as f32 / 1000.0)
    }

    /// Returns `true` when `now_ms` is within an active error flash on `slot_idx`.
    #[must_use]
    pub fn node_error_flash_active(&self, slot_idx: usize, now_ms: u64) -> bool {
        self.nodes
            .get(slot_idx)
            .and_then(|n| n.error_flash_until_ms)
            .is_some_and(|until| now_ms < until)
    }

    /// Returns `true` when `now_ms` is within an active error flash on the central hub.
    #[must_use]
    pub fn hub_error_flash_active(&self, now_ms: u64) -> bool {
        self.hub_error_flash_until_ms
            .is_some_and(|until| now_ms < until)
    }

    /// Returns `true` when any live traveling pulse or decaying error flash requires animation frames.
    /// Always returns `false` when `reduce_motion` is `true` or when paused in scrub preview.
    #[must_use]
    pub fn has_active_motion(&self, now_ms: u64, reduce_motion: bool) -> bool {
        if reduce_motion || self.scrubbed_seq.is_some() {
            return false;
        }
        let has_live_pulse = self
            .pulses
            .iter()
            .any(|p| p.frozen_permille.is_none() && !p.is_expired(now_ms));
        if has_live_pulse {
            return true;
        }
        if self.hub_error_flash_active(now_ms) {
            return true;
        }
        self.nodes
            .iter()
            .any(|n| n.error_flash_until_ms.is_some_and(|until| now_ms < until))
    }

    /// Reduces one [`WireFrame`] into the constellation at monotonic timestamp `now_ms`.
    pub fn step(&mut self, frame: &WireFrame, now_ms: u64, reduce_motion: bool) {
        self.apply_frame(frame, now_ms, reduce_motion, true, !reduce_motion, None);
    }

    fn apply_frame(
        &mut self,
        frame: &WireFrame,
        now_ms: u64,
        reduce_motion: bool,
        is_live: bool,
        emit_pulses: bool,
        frozen_permille: Option<u16>,
    ) {
        self.now_ms = self.now_ms.max(now_ms);
        let verb = VerbFamily::classify(&frame.method, &frame.payload);
        let is_err = verb == VerbFamily::Error;

        self.hub_last_verb = Some(verb);
        self.hub_frame_count = self.hub_frame_count.saturating_add(1);
        if is_live {
            if is_err && !reduce_motion {
                self.hub_error_flash_until_ms = Some(now_ms.saturating_add(ERROR_FLASH_MS));
            }
            self.recent_frame_ts.push_back(now_ms);
            self.prune_rate_window(self.now_ms);
        }

        let src_slot = self.resolve_or_assign_slot(&frame.src);
        let dst_slot = self.resolve_or_assign_slot(&frame.dst);

        match (src_slot, dst_slot) {
            (Some(s), None) => {
                self.touch_node(s, verb, PulseDirection::Inbound, now_ms, reduce_motion, is_live);
                if emit_pulses {
                    self.push_pulse(s, verb, PulseDirection::Inbound, now_ms, frozen_permille);
                }
            }
            (None, Some(d)) => {
                self.touch_node(d, verb, PulseDirection::Outbound, now_ms, reduce_motion, is_live);
                if emit_pulses {
                    self.push_pulse(d, verb, PulseDirection::Outbound, now_ms, frozen_permille);
                }
            }
            (Some(s), Some(d)) if s == d => {
                self.touch_node(s, verb, PulseDirection::Inbound, now_ms, reduce_motion, is_live);
                if emit_pulses {
                    self.push_pulse(s, verb, PulseDirection::Inbound, now_ms, frozen_permille);
                }
            }
            (Some(s), Some(d)) => {
                // Planar hub-and-spoke: spoke-to-spoke traffic routes strictly through `owod`.
                self.touch_node(s, verb, PulseDirection::Inbound, now_ms, reduce_motion, is_live);
                self.touch_node(d, verb, PulseDirection::Outbound, now_ms, reduce_motion, is_live);
                if emit_pulses {
                    self.push_pulse(s, verb, PulseDirection::Inbound, now_ms, frozen_permille);
                    self.push_pulse(d, verb, PulseDirection::Outbound, now_ms, frozen_permille);
                }
            }
            (None, None) => {}
        }
    }

    fn resolve_or_assign_slot(&mut self, raw: &str) -> Option<usize> {
        match resolve_endpoint(raw) {
            ResolvedEndpoint::Hub => None,
            ResolvedEndpoint::Spoke(DYNAMIC_PEER_SLOT) => {
                let slot = &mut self.nodes[DYNAMIC_PEER_SLOT];
                if slot.service_id == "cli" {
                    Some(DYNAMIC_PEER_SLOT)
                } else if slot.frame_count == 0 {
                    slot.service_id = "cli".to_owned();
                    slot.display_name = "owo-cli".to_owned();
                    slot.last_verb = None;
                    slot.last_direction = None;
                    slot.error_flash_until_ms = None;
                    Some(DYNAMIC_PEER_SLOT)
                } else {
                    // Slot 3 is already actively occupied by a dynamic peer; route hub-only
                    // rather than misattributing `owo-cli` frames to that peer.
                    None
                }
            }
            ResolvedEndpoint::Spoke(idx) => Some(idx),
            ResolvedEndpoint::DynamicPeer(peer_id) => {
                let slot = &mut self.nodes[DYNAMIC_PEER_SLOT];
                if slot.service_id == peer_id {
                    Some(DYNAMIC_PEER_SLOT)
                } else if slot.frame_count == 0 {
                    slot.display_name = format!("owo-{peer_id}");
                    slot.service_id = peer_id;
                    slot.last_verb = None;
                    slot.last_direction = None;
                    slot.error_flash_until_ms = None;
                    Some(DYNAMIC_PEER_SLOT)
                } else {
                    // Slot 3 is already occupied by `cli` or another dynamic peer; count on hub.
                    None
                }
            }
        }
    }

    fn touch_node(
        &mut self,
        slot_idx: usize,
        verb: VerbFamily,
        direction: PulseDirection,
        now_ms: u64,
        reduce_motion: bool,
        is_live: bool,
    ) {
        let Some(node) = self.nodes.get_mut(slot_idx) else {
            return;
        };
        node.last_verb = Some(verb);
        node.last_direction = Some(direction);
        node.frame_count = node.frame_count.saturating_add(1);
        if is_live && verb == VerbFamily::Error && !reduce_motion {
            node.error_flash_until_ms = Some(now_ms.saturating_add(ERROR_FLASH_MS));
        }
    }

    fn push_pulse(
        &mut self,
        slot_idx: usize,
        verb: VerbFamily,
        direction: PulseDirection,
        now_ms: u64,
        frozen_permille: Option<u16>,
    ) {
        let id = self.next_pulse_id;
        self.next_pulse_id = self.next_pulse_id.saturating_add(1);
        self.pulses.push(ConstellationPulse {
            id,
            slot_idx,
            verb,
            direction,
            started_ms: now_ms,
            duration_ms: PULSE_TRAVEL_MS,
            frozen_permille,
        });
        if self.pulses.len() > MAX_ACTIVE_PULSES {
            let overflow = self.pulses.len() - MAX_ACTIVE_PULSES;
            self.pulses.drain(0..overflow);
        }
    }

    fn prune_rate_window(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(RATE_WINDOW_MS);
        while self.recent_frame_ts.front().is_some_and(|&ts| ts < cutoff) {
            let _ = self.recent_frame_ts.pop_front();
        }
    }

    /// Advances the constellation to monotonic clock `now_ms`, pruning expired pulses and flashes.
    ///
    /// Returns `true` when animation is still in progress (`fast_motion`), or `false` when idle
    /// so `CVDisplayLink` can park at `0.0%` CPU.
    pub fn advance_to(&mut self, now_ms: u64, reduce_motion: bool) -> bool {
        self.now_ms = self.now_ms.max(now_ms);
        let eff_now = self.now_ms;
        self.prune_rate_window(eff_now);
        if reduce_motion {
            self.pulses.clear();
            self.hub_error_flash_until_ms = None;
            for node in &mut self.nodes {
                node.error_flash_until_ms = None;
            }
            return false;
        }
        self.pulses.retain(|p| !p.is_expired(eff_now));
        if self
            .hub_error_flash_until_ms
            .is_some_and(|until| eff_now >= until)
        {
            self.hub_error_flash_until_ms = None;
        }
        for node in &mut self.nodes {
            if node
                .error_flash_until_ms
                .is_some_and(|until| eff_now >= until)
            {
                node.error_flash_until_ms = None;
            }
        }
        self.has_active_motion(eff_now, reduce_motion)
    }

    /// Deterministically synchronizes the constellation with `wire_frames` up to `replay_seq`.
    ///
    /// Historical replay never fabricates `frames_per_sec()` samples or resurrects expired error
    /// flashes, keeping `has_active_motion == false` (`0.0%` idle CPU). When `replay_seq` is
    /// `Some(cutoff)`, freezes the cutoff frame's packet at trace midpoint (`50%`).
    pub fn sync_to_replay(
        &mut self,
        frames: &[WireFrame],
        replay_seq: Option<u64>,
        now_ms: u64,
        reduce_motion: bool,
    ) {
        let preserved_rate = if replay_seq.is_none() {
            std::mem::take(&mut self.recent_frame_ts)
        } else {
            VecDeque::new()
        };
        let mut next = Self::new();
        next.now_ms = self.now_ms.max(now_ms);
        next.scrubbed_seq = replay_seq;
        next.recent_frame_ts = preserved_rate;
        next.prune_rate_window(next.now_ms);

        let tip_seq = replay_seq.and_then(|cutoff| {
            frames
                .iter()
                .rev()
                .find(|f| f.seq <= cutoff)
                .map(|f| f.seq)
        });
        for frame in frames {
            if replay_seq.is_some_and(|cutoff| frame.seq > cutoff) {
                break;
            }
            let is_scrub_tip = tip_seq == Some(frame.seq);
            let emit_pulse = is_scrub_tip && !reduce_motion;
            let frozen = emit_pulse.then_some(500);
            next.apply_frame(frame, next.now_ms, reduce_motion, false, emit_pulse, frozen);
        }
        *self = next;
    }
}

/// Computes the constellation section height for a given viewport height, or `None` when omitted.
#[must_use]
pub fn constellation_section_height(viewport_h: f64) -> Option<f64> {
    if !viewport_h.is_finite() || viewport_h < CONSTELLATION_MIN_VIEWPORT_H {
        None
    } else if viewport_h < CONSTELLATION_COMPACT_VIEWPORT_H {
        Some(CONSTELLATION_HEIGHT_COMPACT)
    } else {
        Some(CONSTELLATION_HEIGHT_NORMAL)
    }
}

/// Resolves a node's display health from `MonitorSnapshot::daemons` and live error state.
#[must_use]
pub fn resolve_node_health(
    service_id: &str,
    snapshot: &MonitorSnapshot,
    error_active: bool,
) -> NodeHealth {
    if error_active {
        return NodeHealth::Degraded;
    }
    if service_id == "mux" {
        return NodeHealth::Online;
    }
    if let Some(d) = snapshot
        .daemons
        .iter()
        .find(|d| d.service_id.eq_ignore_ascii_case(service_id))
    {
        if !d.online {
            NodeHealth::Offline
        } else if d.version_mismatch {
            NodeHealth::Degraded
        } else {
            NodeHealth::Online
        }
    } else {
        NodeHealth::Offline
    }
}

/// Returns `true` when `wire_filter` currently targets `node`.
#[must_use]
pub fn is_node_filter_selected(node: &ConstellationNodeState, wire_filter: &str) -> bool {
    let q = wire_filter.trim();
    if q.is_empty() {
        return false;
    }
    q.eq_ignore_ascii_case(&node.service_id) || q.eq_ignore_ascii_case(&node.display_name)
}

/// 3-segment non-crossing Manhattan polyline between a spoke tile and the central `owod` hub.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ManhattanTrace {
    pub p0: (f64, f64),
    pub p1: (f64, f64),
    pub p2: (f64, f64),
    pub p3: (f64, f64),
}

impl ManhattanTrace {
    /// Evaluates `(x, y)` at arc-length normalized `t` in `0.0..=1.0`, respecting packet direction.
    #[must_use]
    pub fn sample(&self, t: f64, direction: PulseDirection) -> (f64, f64) {
        let clamped = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let u = match direction {
            PulseDirection::Inbound => clamped,
            PulseDirection::Outbound => 1.0 - clamped,
        };
        let s0 = (self.p1.0 - self.p0.0).abs() + (self.p1.1 - self.p0.1).abs();
        let s1 = (self.p2.0 - self.p1.0).abs() + (self.p2.1 - self.p1.1).abs();
        let s2 = (self.p3.0 - self.p2.0).abs() + (self.p3.1 - self.p2.1).abs();
        let total = s0 + s1 + s2;
        if total <= 0.001 {
            return self.p0;
        }
        let dist = u * total;
        if dist <= s0 {
            lerp_pt(self.p0, self.p1, if s0 > 0.0 { dist / s0 } else { 0.0 })
        } else if dist <= s0 + s1 {
            let rem = dist - s0;
            lerp_pt(self.p1, self.p2, if s1 > 0.0 { rem / s1 } else { 0.0 })
        } else {
            let rem = dist - s0 - s1;
            lerp_pt(self.p2, self.p3, if s2 > 0.0 { rem / s2 } else { 0.0 })
        }
    }

    /// Returns the 3 axis-aligned trace segments as `(x, y, width, height)` quads of `thickness`.
    #[must_use]
    pub fn segment_rects(&self, thickness: f64) -> [(f64, f64, f64, f64); 3] {
        let half = (thickness * 0.5).floor();
        let seg = |a: (f64, f64), b: (f64, f64)| {
            if (a.1 - b.1).abs() <= 0.5 {
                let x0 = a.0.min(b.0);
                let w = (a.0 - b.0).abs().max(thickness);
                (x0, a.1 - half, w, thickness)
            } else {
                let y0 = a.1.min(b.1);
                let h = (a.1 - b.1).abs().max(thickness);
                (a.0 - half, y0, thickness, h)
            }
        };
        [
            seg(self.p0, self.p1),
            seg(self.p1, self.p2),
            seg(self.p2, self.p3),
        ]
    }
}

fn lerp_pt(a: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// Computed planar hub-and-spoke layout geometry inside `wire_constellation_stage`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstellationLayout {
    pub section_rect: Rect,
    pub stage_rect: Rect,
    pub hub_rect: Rect,
    pub tile_rects: [Rect; SPOKE_COUNT],
    pub traces: [ManhattanTrace; SPOKE_COUNT],
    pub compact: bool,
}

/// Computes deterministic non-crossing planar Manhattan/PCB geometry for the constellation stage.
#[must_use]
pub fn compute_constellation_layout(
    bx: f64,
    cy: f64,
    bw: f64,
    section_h: f64,
) -> ConstellationLayout {
    let compact = section_h <= CONSTELLATION_HEIGHT_COMPACT + 1.0;
    let header_h = if compact { 22.0 } else { 24.0 };
    let stage_x = (bx + 10.0).floor();
    let stage_y = (cy + header_h).floor();
    let stage_w = (bw - 20.0).max(160.0).floor();
    let stage_h = (section_h - header_h - 8.0).max(76.0).floor();
    let stage_rect = Rect::new(stage_x, stage_y, stage_w, stage_h);

    let hub_w = 136.0_f64.min((stage_w * 0.28).max(88.0)).floor();
    let hub_h = (if compact { 54.0_f64 } else { 62.0_f64 })
        .min(stage_h - 8.0)
        .floor();
    let hub_x = (stage_x + (stage_w - hub_w) * 0.5).floor();
    let hub_y = (stage_y + (stage_h - hub_h) * 0.5).floor();
    let hub_rect = Rect::new(hub_x, hub_y, hub_w, hub_h);

    let side_pad = 10.0;
    let min_corridor = 28.0;
    let avail_side = (hub_x - stage_x - side_pad - min_corridor).max(64.0);
    let tile_w = 166.0_f64.min(avail_side).floor();
    let gap_y = if compact { 4.0 } else { 6.0 };
    let tile_h = ((stage_h - 10.0 - gap_y * 3.0) / 4.0)
        .floor()
        .clamp(18.0, if compact { 22.0 } else { 26.0 });
    let col_h = tile_h * 4.0 + gap_y * 3.0;
    let col_top = (stage_y + (stage_h - col_h) * 0.5).floor();

    let left_x = stage_x + side_pad;
    let right_x = stage_x + stage_w - side_pad - tile_w;

    let left_corridor_start = left_x + tile_w;
    let left_corridor_w = (hub_x - left_corridor_start).max(8.0);
    let right_corridor_start = hub_x + hub_w;
    let right_corridor_w = (right_x - right_corridor_start).max(8.0);

    let anchor_pad = 9.0_f64.min(hub_h * 0.18);
    let anchor_span = (hub_h - anchor_pad * 2.0).max(6.0);

    let mut tile_rects = [Rect::new(0.0, 0.0, 0.0, 0.0); SPOKE_COUNT];
    let mut traces = [ManhattanTrace {
        p0: (0.0, 0.0),
        p1: (0.0, 0.0),
        p2: (0.0, 0.0),
        p3: (0.0, 0.0),
    }; SPOKE_COUNT];

    for row in 0..4 {
        let ty = col_top + (row as f64) * (tile_h + gap_y);
        let tile_cy = (ty + tile_h * 0.5).floor();
        let hub_anchor_y = (hub_y + anchor_pad + anchor_span * (row as f64) / 3.0).floor();
        let is_outer = row == 0 || row == 3;

        // Left spoke (slot 0..4)
        let left_rect = Rect::new(left_x, ty, tile_w, tile_h);
        let left_elbow = (left_corridor_start
            + left_corridor_w * if is_outer { 0.42 } else { 0.58 })
        .floor();
        tile_rects[row] = left_rect;
        traces[row] = ManhattanTrace {
            p0: (left_corridor_start, tile_cy),
            p1: (left_elbow, tile_cy),
            p2: (left_elbow, hub_anchor_y),
            p3: (hub_x, hub_anchor_y),
        };

        // Right spoke (slot 4..8)
        let right_idx = 4 + row;
        let right_rect = Rect::new(right_x, ty, tile_w, tile_h);
        let right_elbow = (right_corridor_start
            + right_corridor_w * if is_outer { 0.58 } else { 0.42 })
        .floor();
        tile_rects[right_idx] = right_rect;
        traces[right_idx] = ManhattanTrace {
            p0: (right_x, tile_cy),
            p1: (right_elbow, tile_cy),
            p2: (right_elbow, hub_anchor_y),
            p3: (right_corridor_start, hub_anchor_y),
        };
    }

    ConstellationLayout {
        section_rect: Rect::new(bx, cy, bw, section_h),
        stage_rect,
        hub_rect,
        tile_rects,
        traces,
        compact,
    }
}

/// Parameters for rendering the constellation section into a [`RenderScene`].
pub struct ConstellationRenderParams<'a> {
    pub bx: f64,
    pub cy: f64,
    pub bw: f64,
    pub viewport_h: f64,
    pub state: &'a ConstellationState,
    pub snapshot: &'a MonitorSnapshot,
    pub wire_filter: &'a str,
    pub mux_fps: MuxFrameStats,
    pub reduce_motion: bool,
    pub theme: &'a ResolvedTheme,
}

/// Appends `wire_constellation_sec` directly above `wire_stream_sec`.
///
/// Returns `Some(next_cy)` when rendered, or `None` when omitted on viewports `< 420px`.
pub fn append_constellation_section(
    params: &ConstellationRenderParams<'_>,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) -> Option<f64> {
    if !params.bw.is_finite() || params.bw < CONSTELLATION_MIN_BODY_W {
        return None;
    }
    let section_h = constellation_section_height(params.viewport_h)?;
    let layout = compute_constellation_layout(params.bx, params.cy, params.bw, section_h);
    let t = &params.theme.tokens;
    let is_fun = params.theme.mode == DisplayMode::Fun;
    let light = is_light_theme(params.theme);
    let now_ms = params.state.now_ms();
    let tile_radius = if is_fun { 0.0 } else { 2.0 };

    // 1. Section container & stage well on Z_MODAL (strictly 0px corners).
    scene.push_quad(
        SceneQuad::new(
            "wire_constellation_sec",
            "decoration",
            layout.section_rect.x,
            layout.section_rect.y,
            layout.section_rect.width,
            layout.section_rect.height,
            t.panel_2,
        )
        .with_border(t.border, 1.0)
        .with_z_layer(Z_MODAL),
    );

    let filter_trim = params.wire_filter.trim();
    let active_peers = count_online_peers(params.snapshot);
    let right_summary = if !filter_trim.is_empty() {
        format!("FILTER: {filter_trim} · CLICK HUB TO CLEAR")
    } else if let Some(seq) = params.state.scrubbed_seq() {
        format!("SCRUBBED #{seq} · CLICK TILE TO FILTER")
    } else {
        let rate = params.state.frames_per_sec();
        if rate > 0.0 {
            format!("{rate:.1} f/s · {active_peers} ONLINE · CLICK TO FILTER")
        } else {
            format!("{active_peers} ONLINE · CLICK TILE TO FILTER")
        }
    };

    scene.push_text(SceneText {
        id: "wire_constellation_hdr".into(),
        x: layout.section_rect.x + 10.0,
        y: layout.section_rect.y + 5.0,
        width: (layout.section_rect.width - 20.0) * 0.44,
        height: 14.0,
        text: "PRODUCT CONSTELLATION".into(),
        font_size: 9.5,
        bold: true,
        color: t.accent,
        align: TextAlign::Left,
        z_layer: Z_MODAL,
    });
    scene.push_text(SceneText {
        id: "wire_constellation_summary".into(),
        x: layout.section_rect.x + 10.0 + (layout.section_rect.width - 20.0) * 0.44,
        y: layout.section_rect.y + 5.0,
        width: (layout.section_rect.width - 20.0) * 0.56,
        height: 14.0,
        text: right_summary,
        font_size: 8.5,
        bold: !filter_trim.is_empty(),
        color: if filter_trim.is_empty() {
            t.muted
        } else {
            t.accent
        },
        align: TextAlign::Right,
        z_layer: Z_MODAL,
    });

    scene.push_quad(
        SceneQuad::new(
            "wire_constellation_stage",
            "decoration",
            layout.stage_rect.x,
            layout.stage_rect.y,
            layout.stage_rect.width,
            layout.stage_rect.height,
            t.term_bg,
        )
        .with_border(t.border, 1.0)
        .with_z_layer(Z_MODAL),
    );

    // Subtle PCB blueprint grid hairlines inside the stage (Z_MODAL, 0px corners).
    let grid_col = if light {
        ColorRgba::rgba(16, 24, 40, 14)
    } else {
        ColorRgba::rgba(255, 255, 255, 10)
    };
    let mut gx = layout.stage_rect.x + 32.0;
    let mut g_idx = 0usize;
    while gx < layout.stage_rect.right() - 4.0 {
        scene.push_quad(
            SceneQuad::new(
                format!("wire_constellation_grid_v_{g_idx}"),
                "decoration",
                gx,
                layout.stage_rect.y + 1.0,
                1.0,
                (layout.stage_rect.height - 2.0).max(1.0),
                grid_col,
            )
            .with_z_layer(Z_MODAL),
        );
        gx += 32.0;
        g_idx += 1;
    }
    let mut gy = layout.stage_rect.y + 32.0;
    let mut gh_idx = 0usize;
    while gy < layout.stage_rect.bottom() - 4.0 {
        scene.push_quad(
            SceneQuad::new(
                format!("wire_constellation_grid_h_{gh_idx}"),
                "decoration",
                layout.stage_rect.x + 1.0,
                gy,
                (layout.stage_rect.width - 2.0).max(1.0),
                1.0,
                grid_col,
            )
            .with_z_layer(Z_MODAL),
        );
        gy += 32.0;
        gh_idx += 1;
    }

    // 2. Manhattan PCB traces + subtle node glows on Z_MODAL + 1.
    let mut active_pulse_mask: u8 = 0;
    if !params.reduce_motion {
        for pulse in params.state.pulses() {
            if pulse.slot_idx < SPOKE_COUNT && !pulse.is_expired(now_ms) {
                active_pulse_mask |= 1u8 << pulse.slot_idx;
            }
        }
    }
    let hub_flash = !params.reduce_motion && params.state.hub_error_flash_active(now_ms);
    let hub_static_err =
        params.reduce_motion && params.state.hub_last_verb() == Some(VerbFamily::Error);
    if !params.reduce_motion && (hub_flash || active_pulse_mask != 0) {
        let glow_base = if hub_flash {
            t.err
        } else {
            params
                .state
                .hub_last_verb()
                .map_or(t.accent, |v| v.color(params.theme))
        };
        scene.push_glow(SceneGlow::new(
            "wire_constellation_hub_glow",
            layout.hub_rect.x + layout.hub_rect.width * 0.5,
            layout.hub_rect.y + layout.hub_rect.height * 0.5,
            52.0,
            glow_stops(glow_base, 64, 24),
            Z_CONSTELLATION_BASE,
        ));
    }

    for (idx, node) in params.state.nodes().iter().enumerate() {
        let trace = layout.traces[idx];
        let tile = layout.tile_rects[idx];
        let selected = is_node_filter_selected(node, params.wire_filter);
        let err_flash = !params.reduce_motion && params.state.node_error_flash_active(idx, now_ms);
        let static_err = params.reduce_motion && node.last_verb == Some(VerbFamily::Error);
        let has_pulse = (active_pulse_mask & (1u8 << idx)) != 0;

        let trace_color = if err_flash || static_err {
            t.err
        } else if selected {
            t.accent
        } else if params.reduce_motion || has_pulse {
            node.last_verb
                .map_or(t.border, |v| v.color(params.theme))
        } else {
            t.border
        };

        let trace_thickness = if params.reduce_motion || selected || err_flash || has_pulse {
            2.0
        } else {
            1.0
        };
        for (seg_i, (sx, sy, sw, sh)) in trace.segment_rects(trace_thickness).iter().enumerate() {
            scene.push_quad(
                SceneQuad::new(
                    format!("wire_constellation_trace_{}_{seg_i}", node.service_id),
                    "decoration",
                    *sx,
                    *sy,
                    *sw,
                    *sh,
                    trace_color,
                )
                .with_z_layer(Z_CONSTELLATION_BASE),
            );
        }

        // Reduce-motion static 4×4 midpoint packet marker on active/seen traces (0px corners).
        if params.reduce_motion {
            if let Some(verb) = node.last_verb {
                let dir = node.last_direction.unwrap_or(PulseDirection::Inbound);
                let (mx, my) = trace.sample(0.5, dir);
                scene.push_quad(
                    SceneQuad::new(
                        format!("wire_constellation_static_mid_{}", node.service_id),
                        "decoration",
                        (mx - 2.0).floor(),
                        (my - 2.0).floor(),
                        4.0,
                        4.0,
                        verb.color(params.theme),
                    )
                    .with_z_layer(Z_CONSTELLATION_BASE),
                );
            }
        } else if err_flash || selected || has_pulse {
            let glow_col = if err_flash { t.err } else { trace_color };
            scene.push_glow(SceneGlow::new(
                format!("wire_constellation_tile_glow_{}", node.service_id),
                tile.x + tile.width * 0.5,
                tile.y + tile.height * 0.5,
                34.0,
                glow_stops(glow_col, 48, 16),
                Z_CONSTELLATION_BASE,
            ));
        }
    }

    // 3. Central `owod` Hub tile on Z_MODAL + 1.
    let hub_health = resolve_node_health("owod", params.snapshot, hub_flash || hub_static_err);
    let hub_border = if hub_flash || hub_static_err {
        t.err
    } else if filter_trim.is_empty() {
        t.accent
    } else {
        t.border_hi
    };
    let hub_border_w = if hub_flash || hub_static_err || filter_trim.is_empty() {
        2.0
    } else {
        1.5
    };
    let hub_quad = SceneQuad::new(
        "wire_constellation_hub",
        "wire_constellation",
        layout.hub_rect.x,
        layout.hub_rect.y,
        layout.hub_rect.width,
        layout.hub_rect.height,
        t.panel,
    )
    .with_border(hub_border, hub_border_w)
    .with_radius(tile_radius)
    .with_z_layer(Z_CONSTELLATION_BASE);
    hit_rects.push(hub_quad.to_layout_rect());
    scene.push_quad(hub_quad);

    let hub_lamp_col = health_color(hub_health, t);
    scene.push_quad(
        SceneQuad::new(
            "wire_constellation_hub_lamp",
            "decoration",
            layout.hub_rect.x + 8.0,
            layout.hub_rect.y + 9.0,
            4.0,
            4.0,
            hub_lamp_col,
        )
        .with_z_layer(Z_CONSTELLATION_BASE),
    );
    push_px_icon_themed(
        scene,
        params.theme.mode,
        "wire_constellation_hub_icon",
        PxIcon::Engine,
        Rect::new(layout.hub_rect.x + 16.0, layout.hub_rect.y + 6.0, 10.0, 10.0),
        Some(t.accent),
        Z_CONSTELLATION_BASE,
    );
    scene.push_text(SceneText {
        id: "wire_constellation_hub_title".into(),
        x: layout.hub_rect.x + 30.0,
        y: layout.hub_rect.y + 4.0,
        width: (layout.hub_rect.width - 36.0).max(20.0),
        height: 15.0,
        text: "owod".into(),
        font_size: 10.0,
        bold: true,
        color: t.text,
        align: TextAlign::Left,
        z_layer: Z_CONSTELLATION_BASE,
    });
    scene.push_text(SceneText {
        id: "wire_constellation_hub_sub".into(),
        x: layout.hub_rect.x + 6.0,
        y: layout.hub_rect.y + if layout.compact { 20.0 } else { 23.0 },
        width: (layout.hub_rect.width - 12.0).max(20.0),
        height: 14.0,
        text: "KERNEL · 5 VERBS".into(),
        font_size: 8.0,
        bold: true,
        color: t.accent,
        align: TextAlign::Center,
        z_layer: Z_CONSTELLATION_BASE,
    });
    let hub_rate = params.state.frames_per_sec();
    let hub_metric = if hub_rate > 0.0 {
        format!("{hub_rate:.1} f/s · {active_peers} peers")
    } else if params.state.hub_frame_count() > 0 {
        format!("{} frames · {active_peers} peers", params.state.hub_frame_count())
    } else {
        format!("IDLE · {active_peers} peers")
    };
    scene.push_text(SceneText {
        id: "wire_constellation_hub_metric".into(),
        x: layout.hub_rect.x + 6.0,
        y: layout.hub_rect.y + layout.hub_rect.height - 17.0,
        width: (layout.hub_rect.width - 12.0).max(20.0),
        height: 13.0,
        text: hub_metric,
        font_size: 8.0,
        bold: false,
        color: t.muted,
        align: TextAlign::Center,
        z_layer: Z_CONSTELLATION_BASE,
    });

    // 4. 8 Product Spoke Tiles on Z_MODAL + 1.
    for (idx, node) in params.state.nodes().iter().enumerate() {
        let tile = layout.tile_rects[idx];
        let selected = is_node_filter_selected(node, params.wire_filter);
        let err_flash = !params.reduce_motion && params.state.node_error_flash_active(idx, now_ms);
        let static_err = params.reduce_motion && node.last_verb == Some(VerbFamily::Error);
        let has_pulse = (active_pulse_mask & (1u8 << idx)) != 0;
        let health = resolve_node_health(&node.service_id, params.snapshot, err_flash || static_err);

        let (border_col, border_w) = if err_flash || static_err {
            (t.err, 2.0)
        } else if selected {
            (t.accent, 2.0)
        } else if has_pulse {
            let col = node
                .last_verb
                .map_or(t.accent, |v| v.color(params.theme));
            (col, 1.5)
        } else {
            (t.border, 1.0)
        };
        let tile_fill = if selected { t.panel_2 } else { t.panel };

        let tile_quad = SceneQuad::new(
            format!("wire_constellation_tile_{}", node.service_id),
            "wire_constellation",
            tile.x,
            tile.y,
            tile.width,
            tile.height,
            tile_fill,
        )
        .with_border(border_col, border_w)
        .with_radius(tile_radius)
        .with_z_layer(Z_CONSTELLATION_BASE);
        hit_rects.push(tile_quad.to_layout_rect());
        scene.push_quad(tile_quad);

        let lamp_y = (tile.y + (tile.height - 4.0) * 0.5).floor();
        let lamp_col = if err_flash || static_err {
            t.err
        } else {
            health_color(health, t)
        };
        scene.push_quad(
            SceneQuad::new(
                format!("wire_constellation_lamp_{}", node.service_id),
                "decoration",
                tile.x + 6.0,
                lamp_y,
                4.0,
                4.0,
                lamp_col,
            )
            .with_z_layer(Z_CONSTELLATION_BASE),
        );

        let icon_y = (tile.y + (tile.height - 10.0) * 0.5).floor();
        let icon_tint = if selected {
            t.accent
        } else if health == NodeHealth::Offline {
            t.muted
        } else {
            t.text
        };
        push_px_icon_themed(
            scene,
            params.theme.mode,
            &format!("wire_constellation_icon_{}", node.service_id),
            node.icon,
            Rect::new(tile.x + 13.0, icon_y, 10.0, 10.0),
            Some(icon_tint),
            Z_CONSTELLATION_BASE,
        );

        let (metric_txt, metric_col) = if node.service_id == "mux" {
            (params.mux_fps.tile_metric_label(), params.mux_fps.color(t))
        } else if err_flash || static_err {
            ("ERR".to_owned(), t.err)
        } else if node.frame_count > 0 {
            let col = node
                .last_verb
                .map_or(t.accent, |v| v.color(params.theme));
            (format!("{}f", node.frame_count), col)
        } else if health == NodeHealth::Online {
            ("ON".to_owned(), t.ok)
        } else if health == NodeHealth::Degraded {
            ("WARN".to_owned(), t.warn)
        } else {
            ("—".to_owned(), t.muted)
        };

        let metric_w = if node.service_id == "mux" { 48.0 } else { 32.0 };
        let label_x = tile.x + 26.0;
        let label_w = (tile.width - 32.0 - metric_w).max(24.0);
        let text_y = (tile.y + (tile.height - 14.0) * 0.5).floor();
        scene.push_text(SceneText {
            id: format!("wire_constellation_lbl_{}", node.service_id),
            x: label_x,
            y: text_y,
            width: label_w,
            height: 14.0,
            text: node.display_name.clone(),
            font_size: if layout.compact { 8.5 } else { 9.0 },
            bold: selected || health != NodeHealth::Offline,
            color: if selected || health != NodeHealth::Offline || err_flash || static_err {
                t.text
            } else {
                t.muted
            },
            align: TextAlign::Left,
            z_layer: Z_CONSTELLATION_BASE,
        });
        scene.push_text(SceneText {
            id: format!("wire_constellation_metric_{}", node.service_id),
            x: tile.right() - metric_w - 6.0,
            y: text_y,
            width: metric_w,
            height: 14.0,
            text: metric_txt,
            font_size: 8.0,
            bold: node.service_id == "mux" || err_flash || static_err,
            color: metric_col,
            align: TextAlign::Right,
            z_layer: Z_CONSTELLATION_BASE,
        });
    }

    // 5. Traveling square `6×6` pixel packets with `2×2` specular pip on Z_MODAL + 2.
    if !params.reduce_motion {
        for pulse in params.state.pulses() {
            if pulse.slot_idx >= SPOKE_COUNT || pulse.is_expired(now_ms) {
                continue;
            }
            let trace = layout.traces[pulse.slot_idx];
            let progress = pulse.progress_at(now_ms);
            let (px, py) = trace.sample(progress, pulse.direction);
            let pkt_x = (px - 3.0).floor();
            let pkt_y = (py - 3.0).floor();
            let col = pulse.verb.color(params.theme);

            scene.push_glow(SceneGlow::new(
                format!("wire_constellation_pulse_glow_{}", pulse.id),
                px,
                py,
                12.0,
                glow_stops(col, 92, 32),
                Z_CONSTELLATION_PULSE,
            ));
            scene.push_quad(
                SceneQuad::new(
                    format!("wire_constellation_pulse_{}", pulse.id),
                    "decoration",
                    pkt_x,
                    pkt_y,
                    6.0,
                    6.0,
                    col,
                )
                .with_z_layer(Z_CONSTELLATION_PULSE),
            );
            scene.push_quad(
                SceneQuad::new(
                    format!("wire_constellation_pulse_pip_{}", pulse.id),
                    "decoration",
                    pkt_x + 1.0,
                    pkt_y + 1.0,
                    2.0,
                    2.0,
                    ColorRgba::rgba(255, 255, 255, 224),
                )
                .with_z_layer(Z_CONSTELLATION_PULSE),
            );
        }
    }

    Some(params.cy + section_h + 8.0)
}

fn count_online_peers(snapshot: &MonitorSnapshot) -> usize {
    // Count online daemons (excluding hub `owod`) plus local running `owo-mux`.
    let online_daemons = snapshot
        .daemons
        .iter()
        .filter(|d| d.online && d.service_id != "owod")
        .count();
    online_daemons + 1
}

fn health_color(health: NodeHealth, tokens: &PaletteTokens) -> ColorRgba {
    match health {
        NodeHealth::Online => tokens.ok,
        NodeHealth::Degraded => tokens.warn,
        NodeHealth::Offline => tokens.idle,
    }
}

fn glow_stops(base: ColorRgba, inner_a: u8, mid_a: u8) -> [ColorRgba; 3] {
    [
        ColorRgba::rgba(base.r, base.g, base.b, inner_a),
        ColorRgba::rgba(base.r, base.g, base.b, mid_a),
        ColorRgba::rgba(base.r, base.g, base.b, 0),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::palette::PaletteRegistry;

    fn mk_frame(seq: u64, src: &str, dst: &str, method: &str, payload: Value) -> WireFrame {
        WireFrame {
            seq,
            ts_ms: seq * 100,
            src: src.to_owned(),
            dst: dst.to_owned(),
            method: method.to_owned(),
            latency_us: 120,
            bytes: 128,
            payload,
        }
    }

    #[test]
    fn new_constellation_has_zero_synthetic_pulses() {
        let state = ConstellationState::new();
        assert!(state.pulses().is_empty());
        assert_eq!(state.hub_frame_count(), 0);
        assert!(!state.has_active_motion(0, false));
        assert_eq!(state.frames_per_sec(), 0.0);
        let ids: Vec<&str> = state.nodes().iter().map(|n| n.service_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["mux", "ptyd", "auth", "cli", "buddy", "hw", "speak", "macros"]
        );
    }

    #[test]
    fn verb_family_classifies_all_six_families_and_dark_light_tokens() {
        let reg = PaletteRegistry::new();
        let dark = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);
        let light = reg.resolve(DisplayMode::Boring, "paper-light", "ancient-temple", false);

        assert_eq!(
            VerbFamily::classify("service.call", &json!({})),
            VerbFamily::Service
        );
        assert_eq!(
            VerbFamily::classify("config.set", &json!({})),
            VerbFamily::Config
        );
        assert_eq!(
            VerbFamily::classify("state.delta", &json!({})),
            VerbFamily::StateEvent
        );
        assert_eq!(
            VerbFamily::classify("events.emit", &json!({})),
            VerbFamily::StateEvent
        );
        assert_eq!(
            VerbFamily::classify("log.record", &json!({})),
            VerbFamily::Log
        );
        assert_eq!(
            VerbFamily::classify("stream.open", &json!({})),
            VerbFamily::Stream
        );
        assert_eq!(
            VerbFamily::classify("service.call", &json!({ "error": { "code": "TIMEOUT" } })),
            VerbFamily::Error
        );
        assert_eq!(
            VerbFamily::classify("config.set", &json!({ "status": "error" })),
            VerbFamily::Error
        );

        assert_eq!(VerbFamily::Service.color(&dark), dark.tokens.warn);
        assert_eq!(VerbFamily::Config.color(&dark), dark.tokens.accent);
        assert_eq!(
            VerbFamily::StateEvent.color(&dark),
            ColorRgba::rgb(0xa7, 0x8b, 0xfa)
        );
        assert_eq!(
            VerbFamily::StateEvent.color(&light),
            ColorRgba::rgb(0x7c, 0x3a, 0xed)
        );
        assert_eq!(VerbFamily::Log.color(&dark), dark.tokens.ok);
        assert_eq!(
            VerbFamily::Stream.color(&dark),
            ColorRgba::rgb(0x38, 0xbd, 0xf8)
        );
        assert_eq!(VerbFamily::Stream.color(&light), light.tokens.accent_2);
        assert_eq!(VerbFamily::Error.color(&dark), dark.tokens.err);
        assert_eq!(VerbFamily::Error.color(&light), light.tokens.err);
    }

    #[test]
    fn hub_and_spoke_directionality_and_dynamic_peer_slot() {
        let mut state = ConstellationState::new();
        // Inbound: tile -> owod
        let f1 = mk_frame(1, "owo-mux", "owod", "config.get", json!({}));
        state.step(&f1, 1_000, false);
        assert_eq!(state.pulses().len(), 1);
        assert_eq!(state.pulses()[0].slot_idx, 0);
        assert_eq!(state.pulses()[0].direction, PulseDirection::Inbound);

        // Outbound: owod -> tile
        let f2 = mk_frame(2, "owod", "owo-speak", "events.emit", json!({}));
        state.step(&f2, 1_050, false);
        assert_eq!(state.pulses().len(), 2);
        assert_eq!(state.pulses()[1].slot_idx, 6);
        assert_eq!(state.pulses()[1].direction, PulseDirection::Outbound);

        // Spoke-to-spoke routes through hub (Inbound src + Outbound dst, zero direct crossing)
        let f3 = mk_frame(3, "owo-ptyd", "owo-buddyd", "stream.open", json!({}));
        state.step(&f3, 1_100, false);
        assert_eq!(state.pulses().len(), 4);
        assert_eq!(state.pulses()[2].slot_idx, 1);
        assert_eq!(state.pulses()[2].direction, PulseDirection::Inbound);
        assert_eq!(state.pulses()[3].slot_idx, 4);
        assert_eq!(state.pulses()[3].direction, PulseDirection::Outbound);

        // Unknown dynamic peer adopts slot 3 when `cli` is unused (normalizing leading `owo-`).
        let f4 = mk_frame(4, "owo-updater", "owod", "log.record", json!({}));
        state.step(&f4, 1_150, false);
        assert_eq!(state.nodes()[3].service_id, "updater");
        assert_eq!(state.nodes()[3].display_name, "owo-updater");
        assert_eq!(state.nodes()[3].frame_count, 1);

        // Second unknown peer or late `cli` frame does not cross-contaminate slot 3's counters.
        let f5 = mk_frame(5, "owo-stats", "owod", "service.call", json!({ "error": "boom" }));
        state.step(&f5, 1_180, false);
        assert_eq!(state.nodes()[3].service_id, "updater");
        assert_eq!(state.nodes()[3].frame_count, 1);
        assert_eq!(state.nodes()[3].last_verb, Some(VerbFamily::Log));
    }

    #[test]
    fn error_flash_decays_after_900ms_and_parks_to_zero_motion() {
        let mut state = ConstellationState::new();
        let err_frame = mk_frame(
            1,
            "owo-authd",
            "owod",
            "service.call",
            json!({ "error": { "code": "UNAVAILABLE" } }),
        );
        state.step(&err_frame, 2_000, false);

        assert!(state.node_error_flash_active(2, 2_000));
        assert!(state.hub_error_flash_active(2_000));
        assert!(state.advance_to(2_479, false)); // pulse + flash both active
        assert_eq!(state.pulses().len(), 1);
        assert!(state.advance_to(2_500, false)); // pulse done (480ms), flash still active (<900ms)
        assert!(state.pulses().is_empty());
        assert!(state.node_error_flash_active(2, 2_899));
        assert!(!state.advance_to(2_900, false)); // flash expired at 900ms -> 0% idle!
        assert!(!state.node_error_flash_active(2, 2_900));
        assert!(!state.hub_error_flash_active(2_900));
    }

    #[test]
    fn reduce_motion_emits_zero_moving_pulses_and_clears_static_error_on_healthy_frame() {
        let mut state = ConstellationState::new();
        let f = mk_frame(
            1,
            "owo-hw-broker",
            "owod",
            "service.call",
            json!({ "error": "usb detached" }),
        );
        state.step(&f, 5_000, true);
        assert!(state.pulses().is_empty());
        assert!(!state.has_active_motion(5_000, true));
        assert!(!state.advance_to(5_100, true));
        assert_eq!(state.nodes()[5].last_verb, Some(VerbFamily::Error));
        assert_eq!(state.hub_last_verb(), Some(VerbFamily::Error));

        // Subsequent healthy frame clears both node and hub error status under reduce_motion.
        let ok = mk_frame(2, "owo-hw-broker", "owod", "log.record", json!({}));
        state.step(&ok, 5_200, true);
        assert_eq!(state.nodes()[5].last_verb, Some(VerbFamily::Log));
        assert_eq!(state.hub_last_verb(), Some(VerbFamily::Log));
    }

    #[test]
    fn replay_seq_sync_rebuilds_deterministically_without_resurrecting_errors_or_rate() {
        let frames = vec![
            mk_frame(101, "owo-mux", "owod", "service.call", json!({ "error": "old" })),
            mk_frame(102, "owo-ptyd", "owod", "stream.open", json!({})),
            mk_frame(103, "owo-speak", "owod", "log.record", json!({})),
        ];
        let mut state = ConstellationState::new();
        state.sync_to_replay(&frames, Some(102), 9_000, false);

        assert_eq!(state.scrubbed_seq(), Some(102));
        assert_eq!(state.hub_frame_count(), 2);
        assert_eq!(state.nodes()[0].frame_count, 1);
        assert_eq!(state.nodes()[1].frame_count, 1);
        assert_eq!(state.nodes()[6].frame_count, 0);
        // Tip pulse frozen at midpoint (50%) and reports false for continuous motion.
        assert_eq!(state.pulses().len(), 1);
        assert_eq!(state.pulses()[0].slot_idx, 1);
        assert!((state.pulses()[0].progress_at(9_500) - 0.5).abs() < 1e-6);
        assert!(!state.has_active_motion(9_500, false));
        assert_eq!(state.frames_per_sec(), 0.0);
        assert!(!state.hub_error_flash_active(9_000));
        assert!(!state.node_error_flash_active(0, 9_000));

        // Resume live restores all 3 frames with zero synthetic pulses, zero forged rate,
        // and zero resurrected historical error flashes.
        state.sync_to_replay(&frames, None, 9_600, false);
        assert_eq!(state.scrubbed_seq(), None);
        assert_eq!(state.hub_frame_count(), 3);
        assert_eq!(state.nodes()[6].frame_count, 1);
        assert!(state.pulses().is_empty());
        assert_eq!(state.frames_per_sec(), 0.0);
        assert!(!state.hub_error_flash_active(9_600));
        assert!(!state.has_active_motion(9_600, false));
    }

    #[test]
    fn planar_layout_traces_are_non_crossing_on_normal_and_compact() {
        for &(vh, expected_h) in &[(900.0, 164.0), (640.0, 136.0)] {
            assert_eq!(constellation_section_height(vh), Some(expected_h));
            let layout = compute_constellation_layout(394.0, 122.0, 652.0, expected_h);
            // Left traces stay strictly left of hub, right traces strictly right of hub.
            for row in 0..4 {
                let lt = layout.traces[row];
                let rt = layout.traces[4 + row];
                assert!(lt.p0.0 < lt.p1.0 && lt.p1.0 < lt.p3.0);
                assert!(rt.p0.0 > rt.p1.0 && rt.p1.0 > rt.p3.0);
            }
            // Top-row vertical stems never overlap inner-row vertical stems.
            let y_range = |tr: ManhattanTrace| (tr.p1.1.min(tr.p2.1), tr.p1.1.max(tr.p2.1));
            let (l0_lo, l0_hi) = y_range(layout.traces[0]);
            let (l1_lo, _l1_hi) = y_range(layout.traces[1]);
            assert!(l0_lo <= l0_hi && l0_hi < l1_lo);
            let (_l2_lo, l2_hi) = y_range(layout.traces[2]);
            let (l3_lo, l3_hi) = y_range(layout.traces[3]);
            assert!(l2_hi < l3_lo && l3_lo <= l3_hi);
        }
        assert_eq!(constellation_section_height(419.0), None);
    }

    #[test]
    fn mux_frame_stats_formatting_thresholds_and_idle_parking() {
        let reg = PaletteRegistry::new();
        let theme = reg.resolve(DisplayMode::Boring, "slate-dark", "ancient-temple", false);
        let t = &theme.tokens;

        let idle = MuxFrameStats::default();
        assert_eq!(idle.header_label(), "MUX IDLE");
        assert_eq!(idle.tile_metric_label(), "IDLE");
        assert_eq!(idle.color(t), t.muted);

        let fast = MuxFrameStats {
            fps: Some(119.6),
            render_ms: Some(1.4),
            display_hz: 120,
            target_hz: Some(120),
        };
        assert_eq!(fast.header_label(), "MUX 120 FPS");
        assert_eq!(fast.tile_metric_label(), "120 FPS");
        assert_eq!(fast.color(t), t.ok);

        let warn = MuxFrameStats {
            fps: Some(42.0),
            render_ms: Some(12.0),
            display_hz: 60,
            target_hz: Some(60),
        };
        assert_eq!(warn.header_label(), "MUX 42 FPS");
        assert_eq!(warn.color(t), t.warn);

        let slow = MuxFrameStats {
            fps: Some(24.0),
            render_ms: Some(22.0),
            display_hz: 60,
            target_hz: Some(60),
        };
        assert_eq!(slow.header_label(), "MUX 24 FPS");
        assert_eq!(slow.color(t), t.err);

        // Demand-paced Fun-mode idle (8 Hz active / 2 Hz snoozing / 0 Hz discrete) with fast
        // render_ms <= 8.3ms must display calmly and NEVER alert red (t.err).
        let ambient_8hz = MuxFrameStats {
            fps: Some(8.0),
            render_ms: Some(1.9),
            display_hz: 120,
            target_hz: Some(8),
        };
        assert_eq!(ambient_8hz.header_label(), "MUX 8 Hz · 2ms");
        assert_eq!(ambient_8hz.tile_metric_label(), "8 Hz");
        assert_eq!(ambient_8hz.color(t), t.ok);

        // #404 calm Screensaver roaming (15-20 Hz) and brief 60Hz poof/hop transitions paced
        // via calm demand-paced target stay green when render_ms <= 8.3ms.
        let roam_20hz = MuxFrameStats {
            fps: Some(20.0),
            render_ms: Some(2.1),
            display_hz: 120,
            target_hz: Some(20),
        };
        assert_eq!(roam_20hz.header_label(), "MUX 20 Hz · 2ms");
        assert_eq!(roam_20hz.tile_metric_label(), "20 Hz");
        assert_eq!(roam_20hz.color(t), t.ok);

        let mut burst_transition_hist = FpsHistory::new();
        for _ in 0..8 {
            burst_transition_hist.record(2.0, 50.0);
        }
        for _ in 0..6 {
            burst_transition_hist.record(2.2, 16.6);
        }
        let burst_calm = MuxFrameStats::from_fps_history_with_target(
            &burst_transition_hist,
            Some(16.0),
            120,
            Some(20),
        );
        assert_eq!(burst_calm.color(t), t.ok);

        let snooze_2hz = MuxFrameStats {
            fps: Some(2.0),
            render_ms: Some(0.6),
            display_hz: 120,
            target_hz: Some(2),
        };
        assert_eq!(snooze_2hz.header_label(), "MUX 2 Hz · <1ms");
        assert_eq!(snooze_2hz.tile_metric_label(), "2 Hz");
        assert_eq!(snooze_2hz.color(t), t.ok);

        let discrete_fast = MuxFrameStats {
            fps: Some(4.0),
            render_ms: Some(2.1),
            display_hz: 120,
            target_hz: Some(0),
        };
        assert_eq!(discrete_fast.header_label(), "MUX IDLE");
        assert_eq!(discrete_fast.tile_metric_label(), "IDLE");
        assert_eq!(discrete_fast.color(t), t.muted);

        // Genuine slow frames during demand-paced idle MUST still surface t.warn / t.err.
        let ambient_warn = MuxFrameStats {
            fps: Some(8.0),
            render_ms: Some(12.2),
            display_hz: 120,
            target_hz: Some(8),
        };
        assert_eq!(ambient_warn.header_label(), "MUX 8 Hz · 12ms");
        assert_eq!(ambient_warn.tile_metric_label(), "12ms");
        assert_eq!(ambient_warn.color(t), t.warn);

        let ambient_err = MuxFrameStats {
            fps: Some(8.0),
            render_ms: Some(21.7),
            display_hz: 120,
            target_hz: Some(8),
        };
        assert_eq!(ambient_err.header_label(), "MUX 8 Hz · 22ms");
        assert_eq!(ambient_err.tile_metric_label(), "22ms");
        assert_eq!(ambient_err.color(t), t.err);

        // Sampling from FpsHistory: active high-rate vs demand-paced vs stale/parked
        let mut hist = FpsHistory::new();
        assert_eq!(
            MuxFrameStats::from_fps_history(&hist, None, 120).header_label(),
            "MUX IDLE"
        );
        for _ in 0..10 {
            hist.record(1.8, 8.333);
        }
        let active = MuxFrameStats::from_fps_history(&hist, Some(8.0), 120);
        assert_eq!(active.header_label(), "MUX 120 FPS");
        assert_eq!(active.color(t), t.ok);

        let mut ambient_hist = FpsHistory::new();
        for _ in 0..8 {
            ambient_hist.record(2.0, 125.0);
        }
        let ambient_sampled =
            MuxFrameStats::from_fps_history_with_target(&ambient_hist, Some(125.0), 120, Some(8));
        assert_eq!(ambient_sampled.header_label(), "MUX 8 Hz · 2ms");
        assert_eq!(ambient_sampled.color(t), t.ok);

        let parked = MuxFrameStats::from_fps_history(&hist, Some(1_500.0), 120);
        assert_eq!(parked.header_label(), "MUX IDLE");
        assert_eq!(parked.color(t), t.muted);
    }
}
