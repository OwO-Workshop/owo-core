//! Live and headless runtime wiring connecting [`SlotCanvas`], [`MuxSkin`], [`MuxAudioEngine`],
//! [`FramePacer`], [`BoringShell`], and [`HeadlessMuxHost`] over `owod.sock`
//! (`OwO-Workshop/owo-core-v2#12`, `CHARTER.md` §§5, 9, 10).

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, AudioCmd, CaptureRequest, CaptureResult, ClientIdentity, Clock, CommandSpec,
    CtlClient, CtlError, Envelope, ErrorCode, EventSubscribeParams, FEATURE_RPC_CANCEL,
    FEATURE_SCM_RIGHTS, HelloParams, InjectBatchParams, LayoutRect, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR, PeerAuthPolicy,
    PeerRole, PollInterest, RegisterParams, RiskTier, ShmRegion, StateWatchParams, StreamFdKind,
    StreamOpenParams, StreamTransport, SurfaceSpec, recv_stream_fd, wait_ready, write_frame,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::atlas_cache::AtlasSpriteSheet;
use crate::audio_queue::{
    AudioOutputBackend, MuxAudioEngine, encode_wav_pcm16_mono_22050, synthesize_tone_pcm16,
};
use crate::frame_pacing::FramePacer;
use crate::headless::{
    HeadlessMuxHost, LEFT_RAIL_WIDTH, STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use crate::mux_skin::{MuxSkin, MuxSkinSpec};
use crate::palette::{DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME, PaletteRegistry};
use crate::render_target::{
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MuxRenderTarget, MuxSlotBridge, RenderError,
    RenderScene, SlotDescriptor,
};
use crate::shell::{BoringShell, MuxSlotId, ShellInjectOutcome, WindowSurfaceSeam};
use crate::slot_canvas::{
    AmbientSlotDescriptor, CanvasQuadSpec, ShmSlotFrame, SlotCanvas, SlotCanvasError,
    SlotTransportMode, SpriteDrawCall,
};
use crate::DisplayMode;

/// Canonical `owod` service identifier for `OwO Mux`.
pub const MUX_SERVICE_ID: &str = "mux";

const DEFAULT_SHM_REQUEST_BYTES: u32 = 64 * 1024;
const HABITAT_W: f64 = LEFT_RAIL_WIDTH;
const HABITAT_H: f64 = STATUS_STRIP_HEIGHT;

/// Clean exit reason returned by [`run_owod_mux_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxExitReason {
    HubDraining,
    ShutdownSignal,
    HubDisconnected,
}

#[derive(Clone)]
struct ArcClock<C: Clock>(Arc<C>);

impl<C: Clock> Clock for ArcClock<C> {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

#[derive(Debug, Deserialize)]
struct ShmMinigameObstacleView {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

#[derive(Debug, Deserialize)]
struct ShmMinigameFrameView {
    #[serde(default)]
    tick: u64,
    #[serde(default)]
    score: u64,
    #[serde(default)]
    player_x: i16,
    #[serde(default)]
    player_y: i16,
    #[serde(default)]
    jumping: bool,
    #[serde(default)]
    obstacles: Vec<ShmMinigameObstacleView>,
}

struct HabitatBridgeState {
    canvas: SlotCanvas,
    pack_rev: u64,
    active_biome: String,
    active_pose: String,
    raw_shm: Option<ShmRegion>,
    raw_shm_scratch: Vec<u8>,
    last_raw_shm_seq: u64,
    corrupt_shm_frames: u64,
    ambient_frame_seq: u64,
}

impl HabitatBridgeState {
    fn new() -> Self {
        let bounds = LayoutRect {
            id: MuxSlotId::HabitatStrip.as_str().to_owned(),
            x: 0.0,
            y: TOP_BAR_HEIGHT,
            width: HABITAT_W,
            height: HABITAT_H,
            kind: Some("slot".into()),
            extra: Map::new(),
        };
        let mut canvas = SlotCanvas::new(MuxSlotId::HabitatStrip.as_str(), bounds);
        let _ = seed_atlas_for_rev(&mut canvas, 1);
        Self {
            canvas,
            pack_rev: 1,
            active_biome: DEFAULT_FUN_BIOME.to_owned(),
            active_pose: "cozy".to_owned(),
            raw_shm: None,
            raw_shm_scratch: Vec::new(),
            last_raw_shm_seq: 0,
            corrupt_shm_frames: 0,
            ambient_frame_seq: 0,
        }
    }

    fn seed_ambient_descriptor(&mut self, minigame_active: bool) -> Result<(), SlotCanvasError> {
        self.ambient_frame_seq = self.ambient_frame_seq.saturating_add(1);
        let marker_color = match (minigame_active, self.active_pose.as_str()) {
            (true, _) => [255, 106, 92, 255],
            (false, "excited" | "happy" | "jump") => [94, 234, 212, 255],
            (false, "alert" | "startled") => [251, 191, 36, 255],
            _ => [125, 211, 252, 255],
        };
        let desc = AmbientSlotDescriptor {
            pack_rev: self.pack_rev,
            frame_seq: self.ambient_frame_seq,
            sprites: vec![SpriteDrawCall {
                id: "buddy_ambient_sprite".into(),
                atlas_key: "buddy_habitat".into(),
                frame_index: (self.ambient_frame_seq % 4) as u32,
                x: 16.0,
                y: 18.0,
                width: 48.0,
                height: 48.0,
                fallback_color: marker_color,
            }],
            quads: vec![CanvasQuadSpec {
                id: "habitat_biome_bar".into(),
                kind: "habitat_ambient".into(),
                x: 80.0,
                y: 72.0,
                width: 180.0,
                height: 6.0,
                color: marker_color,
            }],
        };
        self.canvas.apply_ambient(desc)
    }

    fn poll_attached_shm(&mut self) -> Result<(), SlotCanvasError> {
        let Some(ref region) = self.raw_shm else {
            return Ok(());
        };
        let current_seq = region.seq();
        if current_seq == 0 || (current_seq & 1) != 0 || current_seq == self.last_raw_shm_seq {
            return Ok(());
        }
        let Ok((seq, _flags)) = region.read_slot(&mut self.raw_shm_scratch, 64) else {
            return Ok(());
        };
        if seq == 0 || seq == self.last_raw_shm_seq || self.raw_shm_scratch.is_empty() {
            return Ok(());
        }
        if let Ok(frame) = ShmSlotFrame::decode_shm_bytes(&self.raw_shm_scratch) {
            self.last_raw_shm_seq = seq;
            return self.canvas.apply_ambient(AmbientSlotDescriptor {
                pack_rev: frame.pack_rev,
                frame_seq: frame.frame_seq.max(seq),
                sprites: frame.sprites,
                quads: frame.quads,
            });
        }
        if let Ok(mg) = serde_json::from_slice::<ShmMinigameFrameView>(&self.raw_shm_scratch) {
            self.last_raw_shm_seq = seq;
            let ground_y = HABITAT_H - 14.0;
            // Map hardware `player_y` (`40..=328`) smoothly inside the `92 px` habitat strip.
            let norm_y = f64::from(mg.player_y.clamp(40, 328) - 40) / 288.0;
            let sprite_y = (10.0 + norm_y * (ground_y - 34.0)).clamp(4.0, ground_y - 22.0);
            let sprite_x = ((f64::from(mg.player_x.clamp(0, 560)) / 600.0) * (HABITAT_W - 40.0))
                .clamp(8.0, HABITAT_W - 36.0);
            let crab_color = if mg.jumping {
                [255, 214, 10, 255]
            } else {
                [255, 106, 92, 255]
            };

            let mut quads = vec![
                CanvasQuadSpec {
                    id: "shm_mg_ground".into(),
                    kind: "shm_quad".into(),
                    x: 8.0,
                    y: ground_y,
                    width: HABITAT_W - 16.0,
                    height: 6.0,
                    color: [46, 60, 82, 255],
                },
                CanvasQuadSpec {
                    id: "shm_mg_player".into(),
                    kind: "shm_quad".into(),
                    x: sprite_x,
                    y: sprite_y,
                    width: 24.0,
                    height: 24.0,
                    color: crab_color,
                },
            ];
            for (idx, obs) in mg.obstacles.iter().take(4).enumerate() {
                let ox = ((f64::from(obs.x.clamp(0, 599)) / 600.0) * (HABITAT_W - 24.0))
                    .clamp(8.0, HABITAT_W - 18.0);
                let ow = (f64::from(obs.width.clamp(8, 120)) * 0.45).clamp(6.0, 28.0);
                let oh = f64::from(obs.height.clamp(8, 120)) * 0.25;
                let oy = ((f64::from(obs.y.clamp(0, 360)) / 360.0) * ground_y)
                    .clamp(8.0, (ground_y - oh).max(8.0));
                quads.push(CanvasQuadSpec {
                    id: format!("shm_mg_obs_{idx}"),
                    kind: "shm_quad".into(),
                    x: ox,
                    y: oy,
                    width: ow,
                    height: oh.max(6.0),
                    color: [94, 234, 212, 255],
                });
            }
            if mg.jumping || mg.score > 0 || mg.tick > 0 {
                let bar_w = (24.0 + f64::from((mg.score.min(100) * 2) as u16)).min(HABITAT_W - 24.0);
                quads.push(CanvasQuadSpec {
                    id: "shm_mg_jump_badge".into(),
                    kind: "shm_quad".into(),
                    x: 12.0,
                    y: 4.0,
                    width: bar_w,
                    height: 6.0,
                    color: [94, 234, 212, 255],
                });
            }
            return self.canvas.apply_ambient(AmbientSlotDescriptor {
                pack_rev: self.pack_rev,
                frame_seq: seq.max(mg.tick).max(1),
                sprites: Vec::new(),
                quads,
            });
        }
        // Corrupt or unrecognized shm payload: advance `last_raw_shm_seq` so we do not spin
        // re-parsing the same bad frame, preserve LKG in `self.canvas`, and record the fault.
        self.last_raw_shm_seq = seq;
        self.corrupt_shm_frames = self.corrupt_shm_frames.saturating_add(1);
        Ok(())
    }
}

fn seed_atlas_for_rev(canvas: &mut SlotCanvas, pack_rev: u64) -> Result<(), SlotCanvasError> {
    let mut pixels = vec![0u8; 64 * 16 * 4];
    let tint = ((pack_rev * 37) % 200) as u8;
    for chunk in pixels.as_chunks_mut::<4>().0 {
        chunk[0] = 255u8.saturating_sub(tint / 2);
        chunk[1] = 106u8.saturating_add(tint / 3);
        chunk[2] = 92u8.saturating_add(tint / 4);
        chunk[3] = 255;
    }
    let sheet = AtlasSpriteSheet::new("buddy_habitat", pack_rev, 64, 16, 4, 1, pixels)
        .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?;
    canvas
        .atlas_mut()
        .insert(sheet)
        .map(|_| ())
        .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))
}

/// Thread-safe shared handle wiring [`SlotCanvas`] (`MuxSlotBridge`) into [`BoringShell`].
#[derive(Clone)]
pub struct WiredHabitatSlotBridge {
    inner: Arc<Mutex<HabitatBridgeState>>,
}

impl WiredHabitatSlotBridge {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HabitatBridgeState::new())),
        }
    }

    pub fn attach_shm_fd(&self, fd: &OwnedFd) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::ShmDecode("slot bridge lock poisoned".into()))?;
        let raw = ShmRegion::map_from_fd(fd, false)?;
        guard.raw_shm = Some(raw);
        guard.last_raw_shm_seq = 0;
        Ok(())
    }

    pub fn detach_shm(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.canvas.detach_shm();
            guard.raw_shm = None;
            guard.last_raw_shm_seq = 0;
        }
    }

    #[must_use]
    pub fn is_shm_attached(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|g| g.raw_shm.is_some())
    }

    #[must_use]
    pub fn corrupt_shm_frames(&self) -> u64 {
        self.inner.lock().map_or(0, |g| g.corrupt_shm_frames)
    }

    #[must_use]
    pub fn pack_rev(&self) -> u64 {
        self.inner.lock().map_or(1, |g| g.pack_rev)
    }

    #[must_use]
    pub fn transport_mode(&self) -> SlotTransportMode {
        self.inner.lock().map_or(SlotTransportMode::Idle, |g| {
            if g.raw_shm.is_some() {
                SlotTransportMode::ShmStream { target_hz: 30 }
            } else {
                g.canvas.transport_mode()
            }
        })
    }

    pub fn apply_ambient_json(&self, raw: &[u8]) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        guard.canvas.apply_ambient_json(raw)
    }

    pub fn update_from_ambient_payload(
        &self,
        payload: &Map<String, Value>,
    ) -> Result<Option<u64>, SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        let mut updated_rev = None;
        if let Some(rev) = payload.get("pack_rev").and_then(Value::as_u64) {
            if rev > guard.pack_rev {
                guard.pack_rev = rev;
                let _ = guard.canvas.sync_pack_rev(rev, None);
                let _ = seed_atlas_for_rev(&mut guard.canvas, rev);
                updated_rev = Some(rev);
            }
        }
        if let Some(biome) = payload.get("display_biome").and_then(Value::as_str) {
            guard.active_biome = biome.to_owned();
        }
        if let Some(pose) = payload.get("pose").and_then(Value::as_str) {
            guard.active_pose = pose.to_owned();
        }
        let minigame_active = payload
            .get("minigame_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if guard.raw_shm.is_none() {
            guard.seed_ambient_descriptor(minigame_active)?;
        }
        Ok(updated_rev)
    }

    pub fn seed_fun_ambient_if_idle(&self) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        if guard.raw_shm.is_none() {
            guard.seed_ambient_descriptor(false)?;
        }
        Ok(())
    }
}

impl Default for WiredHabitatSlotBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl MuxSlotBridge for WiredHabitatSlotBridge {
    fn slot_id(&self) -> &str {
        MuxSlotId::HabitatStrip.as_str()
    }

    fn sync_frame(
        &mut self,
        now_ms: u64,
        display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| RenderError::CommandExecution("slot bridge lock poisoned".into()))?;
        if display_mode == DisplayMode::Boring {
            return guard.canvas.sync_frame(now_ms, DisplayMode::Boring);
        }
        guard
            .poll_attached_shm()
            .map_err(|e| RenderError::CommandExecution(e.to_string()))?;
        guard.canvas.sync_frame(now_ms, display_mode)
    }

    fn on_pack_rev(&mut self, pack_rev: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            if pack_rev > guard.pack_rev {
                guard.pack_rev = pack_rev;
            }
            guard.canvas.on_pack_rev(pack_rev);
            let _ = seed_atlas_for_rev(&mut guard.canvas, pack_rev);
        }
    }
}

/// Complete display-layer coordinator shared identically by windowed (`--window`) and
/// headless (`--headless`, `--headless-capture`) `owo-mux` modes.
pub struct MuxRuntime<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    clock: Arc<C>,
    shell: BoringShell,
    bridge: WiredHabitatSlotBridge,
    skin: MuxSkin,
    audio: MuxAudioEngine<B>,
    pacer: FramePacer,
    host: HeadlessMuxHost<T, ArcClock<C>>,
    minigame_active: bool,
    skin_fallback_notice: Option<String>,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> MuxRuntime<T, C, B> {
    /// Constructs a 100% Boring runtime with [`WiredHabitatSlotBridge`] (`SlotCanvas` +
    /// `AtlasCache`) registered into [`BoringShell`] and [`MuxAudioEngine`] disposed.
    pub fn new(
        clock: C,
        target: T,
        audio_backend: B,
        buddy_installed: bool,
    ) -> Result<Self, RenderError> {
        let shared_clock = Arc::new(clock);
        let bridge = WiredHabitatSlotBridge::new();
        let mut shell = BoringShell::new();
        shell.set_buddy_installed(buddy_installed);
        shell.register_slot_bridge(MuxSlotId::HabitatStrip, Box::new(bridge.clone()));

        let mut host = HeadlessMuxHost::new(target, ArcClock(Arc::clone(&shared_clock)));
        host.set_display(DEFAULT_BORING_PALETTE, DisplayMode::Boring, buddy_installed);

        let mut audio = MuxAudioEngine::new(audio_backend);
        for (cue, freq) in [
            ("minigame.jump", 587u16),
            ("minigame.score", 880u16),
            ("minigame.gameover", 220u16),
        ] {
            if let Ok(clip) = synthesize_tone_pcm16(freq, 40, 0.35) {
                if let Ok(wav) = encode_wav_pcm16_mono_22050(&clip.samples) {
                    let _ = audio.register_wav_cue(cue, &wav);
                }
            }
        }

        Ok(Self {
            clock: shared_clock,
            shell,
            bridge,
            skin: MuxSkin::boring_default(),
            audio,
            pacer: FramePacer::new_promotion(),
            host,
            minigame_active: false,
            skin_fallback_notice: None,
        })
    }

    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.host = self.host.with_owo_home(root);
        self
    }

    #[must_use]
    pub const fn display_mode(&self) -> DisplayMode {
        self.shell.effective_display_mode()
    }

    #[must_use]
    pub const fn buddy_installed(&self) -> bool {
        self.shell.buddy_installed()
    }

    #[must_use]
    pub fn is_audio_disposed(&self) -> bool {
        !self.audio.is_queue_alive() && self.audio.is_effectively_muted()
    }

    #[must_use]
    pub fn is_shm_attached(&self) -> bool {
        self.bridge.is_shm_attached()
    }

    #[must_use]
    pub const fn minigame_active(&self) -> bool {
        self.minigame_active
    }

    #[must_use]
    pub const fn pacer(&self) -> &FramePacer {
        &self.pacer
    }

    pub const fn pacer_mut(&mut self) -> &mut FramePacer {
        &mut self.pacer
    }

    pub const fn shell(&self) -> &BoringShell {
        &self.shell
    }

    pub fn attach_shm_fd(&mut self, fd: &OwnedFd) -> Result<(), RenderError> {
        self.bridge
            .attach_shm_fd(fd)
            .map_err(|e| RenderError::CommandExecution(e.to_string()))
    }

    pub fn detach_shm(&mut self) {
        self.bridge.detach_shm();
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        self.shell.notify_pack_rev(pack_rev);
    }

    pub fn set_buddy_installed(&mut self, installed: bool) {
        self.shell.set_buddy_installed(installed);
        if !installed {
            self.skin = MuxSkin::boring_default();
            self.audio.set_display_mode(DisplayMode::Boring);
            self.bridge.detach_shm();
        }
    }

    /// Applies `config_kv` keys (`display.mode`, `display.biome`, `display.audio`,
    /// `mux.skin`, `accessibility.reduce_motion`, `buddy.enabled`).
    pub fn apply_config_map(&mut self, cfg: &Map<String, Value>) -> Result<DisplayMode, RenderError> {
        if let Some(enabled) = cfg.get("buddy.enabled").and_then(Value::as_bool) {
            if !enabled && self.shell.buddy_installed() {
                self.bridge.detach_shm();
            }
        }

        if let Some(mode_str) = cfg.get("display.mode").and_then(Value::as_str) {
            let requested = match mode_str {
                "boring" => DisplayMode::Boring,
                "fun" => DisplayMode::Fun,
                other => {
                    return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                        "invalid display.mode '{other}' (expected boring | fun)"
                    ))));
                }
            };
            let effective = self.shell.set_display_mode(requested);
            self.audio.set_display_mode(effective);
            if effective == DisplayMode::Boring {
                self.skin = MuxSkin::boring_default();
                self.skin_fallback_notice = None;
            } else {
                let palette_id = self.shell.palette_id();
                self.skin = MuxSkin::from_registry(
                    self.shell.palette_registry(),
                    effective,
                    palette_id,
                    palette_id,
                    self.shell.buddy_installed(),
                );
                let _ = self.bridge.seed_fun_ambient_if_idle();
            }
        }

        if let Some(biome) = cfg.get("display.biome").and_then(Value::as_str) {
            if self.shell.effective_display_mode() == DisplayMode::Fun {
                let _ = self.shell.select_fun_biome(biome);
                self.skin = MuxSkin::from_registry(
                    self.shell.palette_registry(),
                    DisplayMode::Fun,
                    DEFAULT_BORING_PALETTE,
                    biome,
                    self.shell.buddy_installed(),
                );
                let _ = self.bridge.seed_fun_ambient_if_idle();
            } else {
                let _ = self.shell.select_boring_palette(biome);
            }
        }

        if let Some(audio_on) = cfg.get("display.audio").and_then(Value::as_bool) {
            self.audio.set_display_audio_enabled(audio_on);
        }

        if let Some(reduce) = cfg.get("accessibility.reduce_motion").and_then(Value::as_bool) {
            self.pacer.set_reduce_motion(reduce);
        }

        if let Some(skin_raw) = cfg.get("mux.skin").and_then(Value::as_str) {
            let parsed = MuxSkinSpec::from_json(skin_raw, &PaletteRegistry::new());
            let outcome = self.skin.apply_spec(parsed, self.shell.buddy_installed());
            self.skin_fallback_notice = outcome.fallback_notice;
            self.shell.set_display_mode(outcome.effective_mode);
            self.audio.set_display_mode(outcome.effective_mode);
        }

        self.host.set_display(
            self.skin.active_id(),
            self.shell.effective_display_mode(),
            self.shell.buddy_installed(),
        );
        Ok(self.shell.effective_display_mode())
    }

    /// Processes a `StateTable` update (`buddy.ambient`, `buddy.pack_index`, `buddy.minigame`, `speak.*`, `slot.ambient.*`).
    pub fn apply_state_delta(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) {
        if matches!(service_id, None | Some("buddy")) && !removed {
            if !self.shell.buddy_installed() {
                self.shell.set_buddy_installed(true);
            }
            if key == "buddy.ambient" {
                if let Some(obj) = payload {
                    if let Ok(Some(new_rev)) = self.bridge.update_from_ambient_payload(obj) {
                        self.shell.notify_pack_rev(new_rev);
                    }
                    if let Some(active) = obj.get("minigame_active").and_then(Value::as_bool) {
                        self.minigame_active = active;
                    }
                }
            } else if key == "buddy.pack_index" {
                if let Some(rev) = payload.and_then(|p| p.get("pack_rev")).and_then(Value::as_u64) {
                    self.shell.notify_pack_rev(rev);
                }
            } else if key == "buddy.minigame" {
                if let Some(active) = payload.and_then(|p| p.get("active")).and_then(Value::as_bool) {
                    self.minigame_active = active;
                }
            }
        }
        if key.starts_with("speak.") && matches!(service_id, None | Some("speak")) {
            let listening = !removed && is_speak_listening(payload);
            self.audio.set_speak_listening(listening);
        }
        if key.starts_with("slot.ambient.") && !removed {
            if let Some(obj) = payload {
                if let Ok(bytes) = serde_json::to_vec(obj) {
                    let _ = self.bridge.apply_ambient_json(&bytes);
                }
            }
        }
    }

    /// Processes a control-plane `event.emit` notification.
    pub fn apply_event(&mut self, topic: &str, payload: &Map<String, Value>) -> bool {
        if topic == "config.changed" {
            return true;
        }
        if topic == "buddy.pack.updated" {
            if let Some(rev) = payload.get("pack_rev").and_then(Value::as_u64) {
                self.shell.notify_pack_rev(rev);
            }
        } else if topic == "buddy.audio.cmd" {
            if let Ok(cmd) = serde_json::from_value::<AudioCmd>(Value::Object(payload.clone())) {
                let _ = self.audio.apply_cmd(&cmd);
            }
        } else if topic.starts_with("speak.") {
            self.audio.set_speak_listening(is_speak_listening(Some(payload)));
        }
        false
    }

    /// Builds the unified Variant `#16` scene + canonical §3.4 invariant [`LayoutRect`]s.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let _metric = owo_ctl::metrics::span("mux", "mux.build_scene");
        let now_ms = self.clock.now_ms();
        let (mut scene, canonical_rects) =
            self.shell
                .build_scene(logical_width, logical_height, scale, now_ms)?;
        self.skin.apply_to_scene(&mut scene);
        Ok((scene, canonical_rects))
    }

    /// Serves `mux.capture` cleanly via `MetalOffscreenTarget` + [`WiredHabitatSlotBridge`].
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, RenderError> {
        let _metric = owo_ctl::metrics::span("mux", "mux.capture");
        req.validate()?;
        if let Some(ref surf) = req.surface {
            if surf != MUX_SERVICE_ID {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surf}'"
                ))));
            }
        }
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(2.0);
        let (scene, canonical_rects) = self.build_scene(logical_w, logical_h, scale)?;
        self.host.capture_scene(req, &scene, &canonical_rects)
    }

    /// Serves strictly in-process `mux.inject` events against Variant `#16` geometry.
    pub fn inject(&mut self, batch: &InjectBatchParams) -> Result<ShellInjectOutcome, RenderError> {
        let clock = Arc::clone(&self.clock);
        self.shell.inject_batch(batch, clock.as_ref())
    }

    /// Presents one frame to a live [`WindowSurfaceSeam`] host sharing the identical [`MuxSlotBridge`].
    pub fn render_window_frame(
        &mut self,
        window: &mut impl WindowSurfaceSeam,
    ) -> Result<Vec<LayoutRect>, RenderError> {
        let (w, h) = window.logical_size();
        let scale = window.backing_scale();
        let (scene, rects) = self.build_scene(w, h, scale)?;
        window.present_scene(&scene)?;
        Ok(rects)
    }

    /// Serializes read-only telemetry returned by `mux.status`.
    #[must_use]
    pub fn status(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("service_id".into(), Value::String(MUX_SERVICE_ID.to_owned()));
        out.insert(
            "display_mode".into(),
            Value::String(self.display_mode().as_str().to_owned()),
        );
        out.insert(
            "skin".into(),
            Value::String(self.skin.active_id().to_owned()),
        );
        out.insert("buddy_installed".into(), Value::Bool(self.buddy_installed()));
        out.insert("pack_rev".into(), Value::from(self.bridge.pack_rev()));
        out.insert("shm_attached".into(), Value::Bool(self.is_shm_attached()));
        out.insert(
            "corrupt_shm_frames".into(),
            Value::from(self.bridge.corrupt_shm_frames()),
        );
        out.insert("minigame_active".into(), Value::Bool(self.minigame_active));
        out.insert("audio_alive".into(), Value::Bool(self.audio.is_queue_alive()));
        out.insert(
            "audio_muted".into(),
            Value::Bool(self.audio.is_effectively_muted()),
        );
        out.insert("layout_invariant".into(), Value::Bool(true));
        if let Some(ref notice) = self.skin_fallback_notice {
            out.insert("skin_fallback_notice".into(), Value::String(notice.clone()));
        }
        out
    }
}

fn is_speak_listening(payload: Option<&Map<String, Value>>) -> bool {
    let Some(p) = payload else {
        return false;
    };
    if p.get("listening").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    p.get("state")
        .or_else(|| p.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("listening"))
}

/// Builds the canonical `AbilityManifest` advertised by `owo-mux` (`service_id = "mux"`).
#[must_use]
pub fn build_mux_ability_manifest() -> AbilityManifest {
    let mut empty_obj = Map::new();
    empty_obj.insert("type".into(), Value::String("object".into()));
    let cmd = |action: &str, desc: &str, risk: RiskTier, idempotent: bool| CommandSpec {
        name: format!("{MUX_SERVICE_ID}.{action}"),
        description: desc.to_owned(),
        input_schema: empty_obj.clone(),
        output_schema: empty_obj.clone(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "status",
                "Return current display_mode, active skin, pack_rev, shm state, and audio gating.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "capture",
                "Capture an atomic 0600 offscreen Metal PNG of the OwO Mux surface with layout_rects.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "inject",
                "Inject strictly in-process keyboard/pointer events into the Variant #16 shell.",
                RiskTier::Write,
                false,
            ),
        ],
        events: Vec::new(),
        surfaces: vec![SurfaceSpec {
            surface: MUX_SERVICE_ID.to_owned(),
            path: None,
            title: "OwO Mux".to_owned(),
            description: "120Hz Apple Silicon Variant #16 cockpit with MuxSlotBridge.".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: true,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

enum PendingMuxReq {
    ConfigGet,
    StreamOpenBuddyShm,
}

fn send_config_get<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, PendingMuxReq>,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    let id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
    pending.insert(id, PendingMuxReq::ConfigGet);
    write_frame(
        stream,
        &Envelope::Req {
            id,
            method: "config.get".to_owned(),
            params: Map::new(),
        },
        max_frame_bytes,
    )
}

fn request_buddy_shm<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, PendingMuxReq>,
    max_frame_bytes: usize,
    shm_pending: &mut bool,
) -> Result<(), CtlError> {
    let id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
    *shm_pending = true;
    pending.insert(id, PendingMuxReq::StreamOpenBuddyShm);
    let open = StreamOpenParams {
        service_id: "buddy".to_owned(),
        purpose: "slot_canvas".to_owned(),
        transports: vec![StreamTransport::Shm],
        fd_kind: Some(StreamFdKind::Shm),
        max_bytes: Some(u64::from(DEFAULT_SHM_REQUEST_BYTES)),
        host_id: None,
        extra: Map::new(),
    };
    let map = match serde_json::to_value(&open) {
        Ok(Value::Object(m)) => m,
        _ => {
            *shm_pending = false;
            return Err(CtlError::InvalidParams(
                "serialize stream.open params failed".into(),
            ));
        }
    };
    write_frame(
        stream,
        &Envelope::Req {
            id,
            method: "stream.open".to_owned(),
            params: map,
        },
        max_frame_bytes,
    )
}

fn startup_call<S: io::Read + io::Write>(
    stream: &mut S,
    max_frame_bytes: usize,
    next_id: &mut u64,
    method: &str,
    params: Map<String, Value>,
    queued_notifies: &mut Vec<(String, Map<String, Value>)>,
) -> Result<Map<String, Value>, RenderError> {
    let req_id = *next_id;
    *next_id = next_id.saturating_add(2);
    write_frame(
        stream,
        &Envelope::Req {
            id: req_id,
            method: method.to_owned(),
            params,
        },
        max_frame_bytes,
    )?;
    loop {
        match owo_ctl::read_frame(stream, max_frame_bytes)? {
            Envelope::ResOk { id, result } if id == req_id => return Ok(result),
            Envelope::ResErr { id, error } if id == req_id => {
                return Err(RenderError::Ctl(CtlError::Remote(error)));
            }
            Envelope::Ping { ts_ms } => {
                write_frame(stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Notify { method, params, .. } => {
                queued_notifies.push((method, params));
            }
            other => {
                return Err(RenderError::Ctl(CtlError::InvalidFrame(format!(
                    "unexpected envelope during mux startup '{method}': {other:?}"
                ))));
            }
        }
    }
}

/// Runs the outbound-only `owo-mux` service loop connected to `owod.sock` (`service_id = "mux"`),
/// handling `state.delta`, `event.emit`, `stream.open` `shm` handoffs, and `mux.capture`/`mux.inject`.
pub fn run_owod_mux_loop<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket_path: &Path,
    runtime: Arc<Mutex<MuxRuntime<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
) -> Result<MuxExitReason, RenderError> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;

    let pid = std::process::id().max(1);
    let hello = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(MUX_SERVICE_ID.to_owned()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("owo-mux-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    let max_frame_bytes = (hello.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
    let mut stream = client.into_inner();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    let mut next_req_id = 1u64;
    let mut queued_notifies: Vec<(String, Map<String, Value>)> = Vec::new();

    let cfg_res = startup_call(
        &mut stream,
        max_frame_bytes,
        &mut next_req_id,
        "config.get",
        Map::new(),
        &mut queued_notifies,
    )?;
    if let Some(Value::Object(cfg_map)) = cfg_res.get("config") {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
        let _ = guard.apply_config_map(cfg_map)?;
    }

    let ev_sub = EventSubscribeParams {
        topics: vec![
            "config.changed".to_owned(),
            "buddy.audio.cmd".to_owned(),
            "buddy.pack.updated".to_owned(),
            "speak.*".to_owned(),
        ],
        hub_epoch: None,
        since_seq: None,
        extra: Map::new(),
    };
    let ev_map = match serde_json::to_value(&ev_sub) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let _ = startup_call(
        &mut stream,
        max_frame_bytes,
        &mut next_req_id,
        "events.subscribe",
        ev_map,
        &mut queued_notifies,
    )?;

    let watch_map = match serde_json::to_value(&StateWatchParams {
        service_id: None,
        key: None,
        host_id: None,
        hub_epoch: None,
        since_seq: None,
    }) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let watch_res = startup_call(
        &mut stream,
        max_frame_bytes,
        &mut next_req_id,
        "state.watch",
        watch_map,
        &mut queued_notifies,
    )?;
    let mut buddy_seen = false;
    if let Some(entries) = watch_res.get("snapshot").and_then(Value::as_array) {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
        for entry in entries {
            if let Some(obj) = entry.as_object() {
                let svc_id = obj.get("service_id").and_then(Value::as_str);
                let key = obj.get("key").and_then(Value::as_str).unwrap_or_default();
                let payload = obj.get("payload").and_then(Value::as_object);
                if svc_id == Some("buddy") {
                    buddy_seen = true;
                }
                guard.apply_state_delta(svc_id, key, false, payload);
            }
        }
    }

    let reg = RegisterParams {
        service_id: MUX_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid,
        host_id: None,
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        abilities: build_mux_ability_manifest(),
        extra: Map::new(),
    };
    let reg_map = match serde_json::to_value(&reg) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let _ = startup_call(
        &mut stream,
        max_frame_bytes,
        &mut next_req_id,
        "service.register",
        reg_map,
        &mut queued_notifies,
    )?;

    let mut pending: HashMap<u64, PendingMuxReq> = HashMap::new();
    let mut shm_pending = false;
    let mut shm_retry_after: Option<Instant> = None;

    for (method, params) in queued_notifies {
        if method == "hub.draining" {
            return Ok(MuxExitReason::HubDraining);
        }
        if method == "state.delta" {
            let svc_id = params.get("service_id").and_then(Value::as_str);
            let key = params.get("key").and_then(Value::as_str).unwrap_or_default();
            let removed = params.get("removed").and_then(Value::as_bool).unwrap_or(false);
            let payload = params.get("payload").and_then(Value::as_object);
            if svc_id == Some("buddy") && !removed {
                buddy_seen = true;
            }
            if let Ok(mut guard) = runtime.lock() {
                guard.apply_state_delta(svc_id, key, removed, payload);
            }
        } else if matches!(method.as_str(), "event.emit" | "events.emit" | "events.event") {
            let topic = params.get("topic").and_then(Value::as_str).unwrap_or_default();
            let payload = params.get("payload").and_then(Value::as_object);
            let needs_cfg = if let (Some(p), Ok(mut guard)) = (payload, runtime.lock()) {
                guard.apply_event(topic, p)
            } else {
                topic == "config.changed"
            };
            if needs_cfg {
                send_config_get(&mut stream, &mut next_req_id, &mut pending, max_frame_bytes)?;
            }
        }
    }

    while !shutdown.load(Ordering::Acquire) {
        {
            let guard = runtime
                .lock()
                .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
            let mode = guard.display_mode();
            let shm_attached = guard.is_shm_attached();
            let buddy_installed = buddy_seen || guard.buddy_installed();
            drop(guard);
            let retry_ready = shm_retry_after.is_none_or(|t| Instant::now() >= t);
            if !shm_attached && !shm_pending && retry_ready && buddy_installed && mode == DisplayMode::Fun {
                request_buddy_shm(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    &mut shm_pending,
                )?;
            }
        }

        match wait_ready(stream.as_raw_fd(), PollInterest::Readable, Duration::from_millis(25)) {
            Ok(ready) if ready.readable => {}
            Ok(ready) if ready.hangup => return Ok(MuxExitReason::HubDisconnected),
            Ok(_) => continue,
            Err(err) => return Err(RenderError::Ctl(err)),
        }

        let env = match owo_ctl::read_frame(&mut stream, max_frame_bytes) {
            Ok(e) => e,
            Err(CtlError::Io { ref source, .. })
                if matches!(
                    source.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(MuxExitReason::HubDisconnected);
            }
            Err(err) => return Err(RenderError::Ctl(err)),
        };

        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(&mut stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify { method, params, .. } => {
                if method == "hub.draining" {
                    return Ok(MuxExitReason::HubDraining);
                } else if method == "stream.close" {
                    if let Ok(mut guard) = runtime.lock() {
                        guard.detach_shm();
                    }
                    shm_pending = false;
                } else if method == "state.delta" {
                    let svc_id = params.get("service_id").and_then(Value::as_str);
                    let key = params.get("key").and_then(Value::as_str).unwrap_or_default();
                    let removed = params.get("removed").and_then(Value::as_bool).unwrap_or(false);
                    let payload = params.get("payload").and_then(Value::as_object);
                    if svc_id == Some("buddy") && !removed {
                        buddy_seen = true;
                    }
                    if let Ok(mut guard) = runtime.lock() {
                        guard.apply_state_delta(svc_id, key, removed, payload);
                    }
                } else if matches!(method.as_str(), "event.emit" | "events.emit" | "events.event") {
                    let topic = params.get("topic").and_then(Value::as_str).unwrap_or_default();
                    let payload = params.get("payload").and_then(Value::as_object);
                    let needs_cfg = if let (Some(p), Ok(mut guard)) = (payload, runtime.lock()) {
                        guard.apply_event(topic, p)
                    } else {
                        topic == "config.changed"
                    };
                    if needs_cfg {
                        send_config_get(&mut stream, &mut next_req_id, &mut pending, max_frame_bytes)?;
                    }
                }
            }
            Envelope::Req { id, method, params } => {
                if method == "service.call" {
                    let action = params.get("action").and_then(Value::as_str).unwrap_or_default();
                    let arguments = params.get("arguments").and_then(Value::as_object);
                    let res = handle_mux_service_call(&runtime, action, arguments);
                    match res {
                        Ok(result) => {
                            write_frame(&mut stream, &Envelope::ResOk { id, result }, max_frame_bytes)?;
                        }
                        Err((code, msg)) => {
                            write_frame(
                                &mut stream,
                                &Envelope::ResErr {
                                    id,
                                    error: owo_ctl::ErrorObject::new(code, msg),
                                },
                                max_frame_bytes,
                            )?;
                        }
                    }
                } else {
                    write_frame(
                        &mut stream,
                        &Envelope::ResErr {
                            id,
                            error: owo_ctl::ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-mux does not handle direct method '{method}'"),
                            ),
                        },
                        max_frame_bytes,
                    )?;
                }
            }
            Envelope::ResOk { id, result } => match pending.remove(&id) {
                Some(PendingMuxReq::ConfigGet) => {
                    if let Some(Value::Object(cfg_map)) = result.get("config") {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_config_map(cfg_map);
                        }
                    }
                }
                Some(PendingMuxReq::StreamOpenBuddyShm) => {
                    shm_pending = false;
                    let transport = result.get("transport").and_then(Value::as_str);
                    let stream_id = result
                        .get("stream_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let mut attached = false;
                    if transport == Some("shm") {
                        if let Some(sid) = stream_id {
                            let mut tag = [0u8; 4];
                            if let Ok((n, fd)) = recv_stream_fd(stream.as_raw_fd(), &mut tag, StreamFdKind::Shm) {
                                if n == 4 && u32::from_be_bytes(tag) == sid {
                                    if let Ok(mut guard) = runtime.lock() {
                                        attached = guard.attach_shm_fd(&fd).is_ok();
                                    }
                                }
                            }
                        }
                    }
                    shm_retry_after = if attached {
                        None
                    } else {
                        Some(Instant::now() + Duration::from_millis(500))
                    };
                }
                None => {}
            },
            Envelope::ResErr { id, .. } => {
                if matches!(pending.remove(&id), Some(PendingMuxReq::StreamOpenBuddyShm)) {
                    shm_pending = false;
                    shm_retry_after = Some(Instant::now() + Duration::from_millis(500));
                }
            }
            _ => {}
        }
    }

    Ok(MuxExitReason::ShutdownSignal)
}

fn handle_mux_service_call<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    runtime: &Arc<Mutex<MuxRuntime<T, C, B>>>,
    action: &str,
    arguments: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, (ErrorCode, String)> {
    let _metric = owo_ctl::metrics::span("mux", "mux.service_call").with_field("action", action);
    let mut guard = runtime
        .lock()
        .map_err(|_| (ErrorCode::InternalError, "mux runtime lock poisoned".to_owned()))?;
    match action {
        "status" => Ok(guard.status()),
        "capture" => {
            let args_val = arguments.map_or_else(|| Value::Object(Map::new()), |m| Value::Object(m.clone()));
            let req: CaptureRequest = serde_json::from_value(args_val)
                .map_err(|e| (ErrorCode::InvalidParams, format!("invalid mux.capture params: {e}")))?;
            let cap = guard.capture(&req).map_err(render_err_to_wire)?;
            match serde_json::to_value(&cap) {
                Ok(Value::Object(m)) => Ok(m),
                Ok(_) => Err((ErrorCode::InternalError, "capture result not object".to_owned())),
                Err(e) => Err((ErrorCode::InternalError, e.to_string())),
            }
        }
        "inject" => {
            let args_val = arguments.map_or_else(|| Value::Object(Map::new()), |m| Value::Object(m.clone()));
            let batch: InjectBatchParams = serde_json::from_value(args_val)
                .map_err(|e| (ErrorCode::InvalidParams, format!("invalid mux.inject params: {e}")))?;
            let outcome = guard.inject(&batch).map_err(render_err_to_wire)?;
            let mut out = Map::new();
            out.insert("dispatched_count".into(), Value::from(outcome.dispatched.len()));
            out.insert("end_clock_ms".into(), Value::from(outcome.end_clock_ms));
            out.insert(
                "settings_open".into(),
                Value::Bool(outcome.settings_open),
            );
            out.insert(
                "command_palette_open".into(),
                Value::Bool(outcome.command_palette_open),
            );
            Ok(out)
        }
        other => Err((
            ErrorCode::MethodNotFound,
            format!("unknown mux action '{other}'"),
        )),
    }
}

fn render_err_to_wire(err: RenderError) -> (ErrorCode, String) {
    match err {
        RenderError::Ctl(ctl) => (ctl.error_code(), ctl.to_string()),
        RenderError::PathRejected(msg) => (ErrorCode::InvalidParams, msg),
        RenderError::InvalidDimensions { width, height, scale } => (
            ErrorCode::InvalidParams,
            format!("invalid dimensions {width}x{height}@{scale}"),
        ),
        other => (ErrorCode::InternalError, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_queue::MockAudioBackend;
    use crate::clock::ManualClock;
    use crate::render_target::MetalOffscreenTarget;
    use serde_json::json;

    #[test]
    fn wired_slot_bridge_returns_none_in_boring_and_respects_pack_rev_and_layout_invariance()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new(ManualClock::new(1_000), target, MockAudioBackend::new(), true)?;

        assert_eq!(rt.display_mode(), DisplayMode::Boring);
        assert!(rt.is_audio_disposed());

        let (boring_scene, boring_rects) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(
            !boring_scene.quads.iter().any(|q| q.kind == "shm_quad" || q.kind == "habitat_ambient"),
            "Boring boot must render 0 Fun slot quads"
        );

        let _ = rt.apply_config_map(
            json!({ "display.mode": "fun", "display.biome": "coral-reef", "display.audio": true })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert_eq!(rt.display_mode(), DisplayMode::Fun);

        let (fun_scene, fun_rects) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(boring_rects, fun_rects, "§3.4 layout invariance must hold");
        assert!(
            fun_scene.quads.iter().any(|q| q.kind == "habitat_ambient"),
            "Fun mode must render SlotCanvas ambient descriptor inside HabitatStrip"
        );

        rt.notify_pack_rev(3);
        let _ = rt.apply_config_map(
            json!({ "display.mode": "boring" })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert!(rt.is_audio_disposed());
        Ok(())
    }
}
