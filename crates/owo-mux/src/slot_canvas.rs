//! Hybrid dumb slot renderer for `owo-mux` (`OwO-Workshop/owo-core-v2#11`, `#603`, `CHARTER.md` §§5, 9).
//!
//! Directly owned by [`crate::display_pack_store::DisplayPackStore`], supporting two transports
//! behind one data-driven primitive with zero buddy or mini-game domain logic:
//! 1. Bounded `<= 4 KiB` (`4_096` B, matching `owo_ctl::MAX_STATE_PAYLOAD_BYTES`) `StateTable`
//!    ambient descriptors.
//! 2. `30–60 Hz` `stream.open` seqlock `ShmRegion` frame buffers (compact binary `OWOS`, JSON
//!    [`ShmSlotFrame`], or [`ShmMinigameFrameView`] JSON).

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use owo_ctl::{CtlError, LayoutRect, MAX_STATE_PAYLOAD_BYTES, ShmRegion};
use serde::{Deserialize, Serialize};

use crate::ChromeStyle;
use crate::atlas_cache::{AtlasCache, PackRevSyncReport};
use crate::render_target::{
    ColorRgba, SceneQuad, SceneSprite, SlotDescriptor, ORNAMENT_PASSTHROUGH_KIND,
};

/// Hard upper bound on `StateTable` ambient slot descriptors (`4_096` B, matching `owo-ctl`).
pub const MAX_AMBIENT_DESCRIPTOR_BYTES: usize = MAX_STATE_PAYLOAD_BYTES;

/// Minimum allowed interactive `shm` stream refresh rate in Hz.
pub const MIN_SHM_STREAM_HZ: u32 = 30;

/// Maximum allowed interactive `shm` stream refresh rate in Hz.
pub const MAX_SHM_STREAM_HZ: u32 = 60;

/// Hard upper bound on draw items emitted per slot frame.
pub const MAX_SLOT_DRAW_ITEMS: usize = 256;

/// Seqlock retry budget when sampling an active `ShmRegion`.
pub const SHM_SEQLOCK_MAX_RETRIES: usize = 64;

/// Magic header (`"OWOS"`) for compact zero-overhead binary `shm` quad frames.
pub const SHM_BINARY_MAGIC: [u8; 4] = *b"OWOS";

const SHM_BINARY_VERSION: u8 = 1;
/// `OWOS` v1 header size: `magic(4) + ver(1) + pad(3) + frame_seq(8) + pack_rev(8) + hz(2) + quad_count(2)`.
const SHM_BINARY_HEADER_LEN: usize = 28;
/// `OWOS` v1 quad record size: `x, y, w, h (f32x4 = 16) + rgba(4)`.
const SHM_BINARY_QUAD_LEN: usize = 20;

/// Errors returned by [`SlotCanvas`] parsing, validation, or `shm` attachment.
#[derive(Debug)]
pub enum SlotCanvasError {
    AmbientPayloadTooLarge { len: usize, max: usize },
    InvalidJson(String),
    InvalidGeometry(String),
    InvalidStreamRate { hz: u32 },
    TooManyDrawItems { count: usize, max: usize },
    ShmDecode(String),
    Ctl(CtlError),
}

impl fmt::Display for SlotCanvasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AmbientPayloadTooLarge { len, max } => write!(
                f,
                "ambient slot descriptor ({len} B) exceeds {max} B StateTable cap"
            ),
            Self::InvalidJson(msg) => write!(f, "invalid slot descriptor JSON: {msg}"),
            Self::InvalidGeometry(msg) => write!(f, "invalid slot draw geometry: {msg}"),
            Self::InvalidStreamRate { hz } => write!(
                f,
                "invalid shm stream rate {hz} Hz (expected {MIN_SHM_STREAM_HZ}..={MAX_SHM_STREAM_HZ} Hz)"
            ),
            Self::TooManyDrawItems { count, max } => {
                write!(f, "slot frame has {count} draw items (max {max})")
            }
            Self::ShmDecode(msg) => write!(f, "invalid shm frame buffer: {msg}"),
            Self::Ctl(err) => write!(f, "shm transport error: {err}"),
        }
    }
}

impl Error for SlotCanvasError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CtlError> for SlotCanvasError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

/// Pure colored rectangle relative to a slot's local origin `(0, 0)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasQuadSpec {
    pub id: String,
    pub kind: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color: [u8; 4],
}

impl CanvasQuadSpec {
    fn validate(&self) -> Result<(), SlotCanvasError> {
        if self.id.trim().is_empty() || self.id.len() > 64 {
            return Err(SlotCanvasError::InvalidGeometry(
                "quad id must be 1..=64 bytes".into(),
            ));
        }
        if self.kind.trim().is_empty()
            || self.kind.len() > 64
            || self.kind == ORNAMENT_PASSTHROUGH_KIND
        {
            return Err(SlotCanvasError::InvalidGeometry(
                "quad kind must be 1..=64 non-reserved bytes".into(),
            ));
        }
        validate_local_rect(self.x, self.y, self.width, self.height)
    }
}

/// Pure sprite draw call resolved against [`AtlasCache`] by `atlas_key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpriteDrawCall {
    pub id: String,
    pub atlas_key: String,
    pub frame_index: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub fallback_color: [u8; 4],
}

impl SpriteDrawCall {
    fn validate(&self) -> Result<(), SlotCanvasError> {
        if self.id.trim().is_empty() || self.id.len() > 64 {
            return Err(SlotCanvasError::InvalidGeometry(
                "sprite draw id must be 1..=64 bytes".into(),
            ));
        }
        if self.atlas_key.trim().is_empty() || self.atlas_key.len() > 128 {
            return Err(SlotCanvasError::InvalidGeometry(
                "sprite atlas_key must be 1..=128 bytes".into(),
            ));
        }
        validate_local_rect(self.x, self.y, self.width, self.height)
    }
}

/// Bounded `<= 4 KiB` (`4_096` B) `StateTable` ambient draw descriptor (zero buddy/mood logic).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AmbientSlotDescriptor {
    pub pack_rev: u64,
    pub frame_seq: u64,
    #[serde(default)]
    pub sprites: Vec<SpriteDrawCall>,
    #[serde(default)]
    pub quads: Vec<CanvasQuadSpec>,
}

impl AmbientSlotDescriptor {
    /// Parses and validates a `StateTable` JSON payload, failing closed above `4_096` B.
    pub fn parse_bounded_json(raw: &[u8]) -> Result<Self, SlotCanvasError> {
        if raw.len() > MAX_AMBIENT_DESCRIPTOR_BYTES {
            return Err(SlotCanvasError::AmbientPayloadTooLarge {
                len: raw.len(),
                max: MAX_AMBIENT_DESCRIPTOR_BYTES,
            });
        }
        let desc: Self =
            serde_json::from_slice(raw).map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?;
        desc.validate()?;
        Ok(desc)
    }

    pub fn validate(&self) -> Result<(), SlotCanvasError> {
        validate_draw_lists(&self.sprites, &self.quads)
    }
}

/// Interactive `30–60 Hz` frame carried over a `stream.open` seqlock `ShmRegion`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShmSlotFrame {
    pub frame_seq: u64,
    pub target_hz: u32,
    #[serde(default)]
    pub pack_rev: u64,
    #[serde(default)]
    pub sprites: Vec<SpriteDrawCall>,
    #[serde(default)]
    pub quads: Vec<CanvasQuadSpec>,
}

impl ShmSlotFrame {
    pub fn validate(&self) -> Result<(), SlotCanvasError> {
        if !(MIN_SHM_STREAM_HZ..=MAX_SHM_STREAM_HZ).contains(&self.target_hz) {
            return Err(SlotCanvasError::InvalidStreamRate { hz: self.target_hz });
        }
        validate_draw_lists(&self.sprites, &self.quads)
    }

    /// Encodes a pure-quad frame into the compact `OWOS` binary format (`28 B` header + `20 B`/quad)
    /// for low-latency `30–60 Hz` `ShmRegion::write_slot` streaming.
    pub fn encode_binary(&self) -> Result<Vec<u8>, SlotCanvasError> {
        self.validate()?;
        if !self.sprites.is_empty() {
            return Err(SlotCanvasError::ShmDecode(
                "binary OWOS encoding supports quads only; use JSON for sprite calls".into(),
            ));
        }

        // Validate f32 narrowing up front so encode never produces Inf or zero-size quads.
        let mut encoded_quads = Vec::with_capacity(self.quads.len());
        for quad in &self.quads {
            let (x, y, w, h) = (
                quad.x as f32,
                quad.y as f32,
                quad.width as f32,
                quad.height as f32,
            );
            if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
            {
                return Err(SlotCanvasError::InvalidGeometry(
                    "quad geometry cannot be represented as finite positive f32".into(),
                ));
            }
            encoded_quads.push((x, y, w, h, quad.color));
        }

        let quad_count = self.quads.len() as u16;
        let target_hz = self.target_hz as u16;

        let mut out =
            Vec::with_capacity(SHM_BINARY_HEADER_LEN + encoded_quads.len() * SHM_BINARY_QUAD_LEN);
        out.extend_from_slice(&SHM_BINARY_MAGIC);
        out.push(SHM_BINARY_VERSION);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.frame_seq.to_le_bytes());
        out.extend_from_slice(&self.pack_rev.to_le_bytes());
        out.extend_from_slice(&target_hz.to_le_bytes());
        out.extend_from_slice(&quad_count.to_le_bytes());
        for (x, y, w, h, color) in encoded_quads {
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.extend_from_slice(&color);
        }
        Ok(out)
    }

    /// Decodes either compact `OWOS` binary frames or JSON frames from a `ShmRegion` payload.
    pub fn decode_shm_bytes(raw: &[u8]) -> Result<Self, SlotCanvasError> {
        if raw.len() >= SHM_BINARY_MAGIC.len() && raw[..4] == SHM_BINARY_MAGIC {
            return Self::decode_binary(raw);
        }
        let frame: Self =
            serde_json::from_slice(raw).map_err(|e| SlotCanvasError::ShmDecode(e.to_string()))?;
        frame.validate()?;
        Ok(frame)
    }

    fn decode_binary(raw: &[u8]) -> Result<Self, SlotCanvasError> {
        if raw.len() < SHM_BINARY_HEADER_LEN {
            return Err(SlotCanvasError::ShmDecode(format!(
                "binary shm frame truncated ({} B < {SHM_BINARY_HEADER_LEN} B)",
                raw.len()
            )));
        }
        if raw[4] != SHM_BINARY_VERSION {
            return Err(SlotCanvasError::ShmDecode(format!(
                "unsupported binary shm frame version {}",
                raw[4]
            )));
        }
        let frame_seq = u64::from_le_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);
        let pack_rev = u64::from_le_bytes([
            raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
        ]);
        let target_hz = u32::from(u16::from_le_bytes([raw[24], raw[25]]));
        if !(MIN_SHM_STREAM_HZ..=MAX_SHM_STREAM_HZ).contains(&target_hz) {
            return Err(SlotCanvasError::InvalidStreamRate { hz: target_hz });
        }
        let quad_count = usize::from(u16::from_le_bytes([raw[26], raw[27]]));
        if quad_count > MAX_SLOT_DRAW_ITEMS {
            return Err(SlotCanvasError::TooManyDrawItems {
                count: quad_count,
                max: MAX_SLOT_DRAW_ITEMS,
            });
        }
        let expected_len = SHM_BINARY_HEADER_LEN + quad_count * SHM_BINARY_QUAD_LEN;
        if raw.len() != expected_len {
            return Err(SlotCanvasError::ShmDecode(format!(
                "binary shm frame length {} does not match expected {expected_len}",
                raw.len()
            )));
        }

        let (chunks, _) = raw[SHM_BINARY_HEADER_LEN..].as_chunks::<SHM_BINARY_QUAD_LEN>();
        let mut quads = Vec::with_capacity(quad_count);
        for (idx, q) in chunks.iter().enumerate() {
            quads.push(CanvasQuadSpec {
                id: format!("shm_q{idx}"),
                kind: "shm_quad".to_owned(),
                x: f64::from(f32::from_le_bytes([q[0], q[1], q[2], q[3]])),
                y: f64::from(f32::from_le_bytes([q[4], q[5], q[6], q[7]])),
                width: f64::from(f32::from_le_bytes([q[8], q[9], q[10], q[11]])),
                height: f64::from(f32::from_le_bytes([q[12], q[13], q[14], q[15]])),
                color: [q[16], q[17], q[18], q[19]],
            });
        }

        let frame = Self {
            frame_seq,
            target_hz,
            pack_rev,
            sprites: Vec::new(),
            quads,
        };
        frame.validate()?;
        Ok(frame)
    }
}

/// Compact obstacle DTO decoded from `owo-buddyd` minigame `ShmRegion` JSON frames.
#[derive(Debug, Deserialize)]
struct ShmMinigameObstacleView {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

/// Minigame frame JSON DTO decoded directly by [`SlotCanvas::poll_shm`] into clamped quads.
#[derive(Debug, Deserialize)]
struct ShmMinigameFrameView {
    tick: Option<u64>,
    score: Option<u64>,
    player_x: Option<i16>,
    player_y: Option<i16>,
    jumping: Option<bool>,
    obstacles: Option<Vec<ShmMinigameObstacleView>>,
}

impl ShmMinigameFrameView {
    const fn has_any_field(&self) -> bool {
        self.tick.is_some()
            || self.score.is_some()
            || self.player_x.is_some()
            || self.player_y.is_some()
            || self.jumping.is_some()
            || self.obstacles.is_some()
    }

    fn into_slot_frame(self, bounds: &LayoutRect, seq: u64, pack_rev: u64) -> ShmSlotFrame {
        let w = if bounds.width.is_finite() && bounds.width >= 48.0 {
            bounds.width
        } else {
            268.0
        };
        let h = if bounds.height.is_finite() && bounds.height >= 48.0 {
            bounds.height
        } else {
            92.0
        };
        let tick = self.tick.unwrap_or(0);
        let score = self.score.unwrap_or(0);
        let player_x = self.player_x.unwrap_or(0);
        let player_y = self.player_y.unwrap_or(0);
        let jumping = self.jumping.unwrap_or(false);
        let obstacles = self.obstacles.unwrap_or_default();

        let ground_y = h - 14.0;
        let norm_y = f64::from(player_y.clamp(40, 328) - 40) / 288.0;
        let sprite_y = (10.0 + norm_y * (ground_y - 34.0)).clamp(4.0, (ground_y - 22.0).max(4.0));
        let sprite_x =
            ((f64::from(player_x.clamp(0, 560)) / 600.0) * (w - 40.0)).clamp(8.0, (w - 36.0).max(8.0));
        let crab_color = if jumping {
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
                width: (w - 16.0).max(8.0),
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
        for (idx, obs) in obstacles.iter().take(4).enumerate() {
            let ox = ((f64::from(obs.x.clamp(0, 599)) / 600.0) * (w - 24.0))
                .clamp(8.0, (w - 18.0).max(8.0));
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
        if jumping || score > 0 || tick > 0 {
            let bar_w = (24.0 + f64::from((score.min(100) * 2) as u16)).min((w - 24.0).max(24.0));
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

        ShmSlotFrame {
            frame_seq: seq.max(tick).max(1),
            target_hz: MIN_SHM_STREAM_HZ,
            pack_rev,
            sprites: Vec::new(),
            quads,
        }
    }
}

/// Active transport source feeding a [`SlotCanvas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotTransportMode {
    Idle,
    AmbientStateTable,
    ShmStream { target_hz: u32 },
}

/// Pure data-driven hybrid slot renderer combining `<= 4 KiB` `StateTable` ambient updates,
/// `30–60 Hz` `stream.open` `shm` buffers, and [`AtlasCache`] sprite lookups.
#[derive(Debug)]
pub struct SlotCanvas {
    slot_id: String,
    bounds: LayoutRect,
    atlas: AtlasCache,
    ambient: Option<AmbientSlotDescriptor>,
    shm_region: Option<ShmRegion>,
    shm_scratch: Vec<u8>,
    last_shm_seq: u64,
    last_shm_frame: Option<ShmSlotFrame>,
    corrupt_shm_frames: u64,
    reduce_motion: bool,
}

impl SlotCanvas {
    /// Creates a [`SlotCanvas`] pinned to `bounds` with a default `64 MiB` [`AtlasCache`].
    #[must_use]
    pub fn new(slot_id: impl Into<String>, bounds: LayoutRect) -> Self {
        Self::with_atlas(slot_id, bounds, AtlasCache::new())
    }

    /// Creates a [`SlotCanvas`] with an explicit [`AtlasCache`] (allows per-slot budget slicing).
    #[must_use]
    pub fn with_atlas(slot_id: impl Into<String>, bounds: LayoutRect, atlas: AtlasCache) -> Self {
        Self {
            slot_id: slot_id.into(),
            bounds,
            atlas,
            ambient: None,
            shm_region: None,
            shm_scratch: Vec::new(),
            last_shm_seq: 0,
            last_shm_frame: None,
            corrupt_shm_frames: 0,
            reduce_motion: false,
        }
    }

    #[must_use]
    pub const fn atlas(&self) -> &AtlasCache {
        &self.atlas
    }

    #[must_use]
    pub const fn is_shm_attached(&self) -> bool {
        self.shm_region.is_some()
    }

    #[must_use]
    pub const fn corrupt_shm_frames(&self) -> u64 {
        self.corrupt_shm_frames
    }

    #[must_use]
    pub const fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// Returns `true` when the currently active SHM or ambient descriptor references `atlas_key`.
    #[must_use]
    pub fn references_atlas_key(&self, atlas_key: &str) -> bool {
        self.last_shm_frame
            .as_ref()
            .is_some_and(|f| f.sprites.iter().any(|s| s.atlas_key == atlas_key))
            || self
                .ambient
                .as_ref()
                .is_some_and(|a| a.sprites.iter().any(|s| s.atlas_key == atlas_key))
    }

    /// Updates slot viewport bounds on live Adapter A window resizes without dropping `atlas` or `shm`.
    pub fn set_bounds(&mut self, bounds: LayoutRect) {
        self.bounds = bounds;
    }

    pub const fn atlas_mut(&mut self) -> &mut AtlasCache {
        &mut self.atlas
    }

    /// Updates `Reduce Motion` mode (freezes animated sprite frames to index `0`).
    pub fn set_reduce_motion(&mut self, reduce_motion: bool) {
        self.reduce_motion = reduce_motion;
    }

    /// Synchronizes the slot's [`AtlasCache`] monotonically with `pack_rev` and clears any
    /// cached ambient/shm frame stamped from an older `pack_rev` (zero stale frames).
    pub fn sync_pack_rev(
        &mut self,
        pack_rev: u64,
        retained_keys: Option<&HashSet<String>>,
    ) -> PackRevSyncReport {
        let report = self.atlas.sync_pack_rev(pack_rev, retained_keys);
        if !report.ignored_regression {
            let active = report.active_rev;
            if self.ambient.as_ref().is_some_and(|a| a.pack_rev < active) {
                self.ambient = None;
            }
            if self
                .last_shm_frame
                .as_ref()
                .is_some_and(|f| f.pack_rev < active)
            {
                self.last_shm_frame = None;
            }
        }
        report
    }

    /// Parses and installs a bounded `<= 4_096` B `StateTable` ambient descriptor.
    ///
    /// Ignores stale descriptors stamped with `pack_rev < self.atlas.active_pack_rev()`.
    pub fn apply_ambient_json(&mut self, raw: &[u8]) -> Result<(), SlotCanvasError> {
        let desc = AmbientSlotDescriptor::parse_bounded_json(raw)?;
        if desc.pack_rev < self.atlas.active_pack_rev() {
            return Ok(());
        }
        self.ambient = Some(desc);
        Ok(())
    }

    /// Validates and installs a pre-parsed [`AmbientSlotDescriptor`], enforcing the `<= 4_096` B
    /// serialized `StateTable` cap fail-closed and ignoring stale `pack_rev` payloads.
    pub fn apply_ambient(&mut self, desc: AmbientSlotDescriptor) -> Result<(), SlotCanvasError> {
        desc.validate()?;
        let encoded_len = serde_json::to_vec(&desc)
            .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?
            .len();
        if encoded_len > MAX_AMBIENT_DESCRIPTOR_BYTES {
            return Err(SlotCanvasError::AmbientPayloadTooLarge {
                len: encoded_len,
                max: MAX_AMBIENT_DESCRIPTOR_BYTES,
            });
        }
        if desc.pack_rev < self.atlas.active_pack_rev() {
            return Ok(());
        }
        self.ambient = Some(desc);
        Ok(())
    }

    /// Maps an `SCM_RIGHTS`-received `stream.open` `Shm` file descriptor read-only.
    pub fn attach_shm_fd(&mut self, fd: &OwnedFd) -> Result<(), SlotCanvasError> {
        let region = ShmRegion::map_from_fd(fd, false)?;
        self.shm_region = Some(region);
        self.last_shm_seq = 0;
        self.last_shm_frame = None;
        Ok(())
    }

    /// Detaches any active `shm` stream and falls back cleanly to ambient `StateTable` rendering.
    pub fn detach_shm(&mut self) {
        self.shm_region = None;
        self.last_shm_seq = 0;
        self.last_shm_frame = None;
    }

    /// Polls the attached `ShmRegion` seqlock without allocating when the sequence is unchanged.
    ///
    /// Decodes `OWOS` binary frames, JSON [`ShmSlotFrame`]s, and [`ShmMinigameFrameView`] JSON
    /// directly into `last_shm_frame`. On transient writer contention or corrupt/unrecognized
    /// payloads, advances `last_shm_seq` (avoiding spin-loops), preserves the Last-Known-Good
    /// frame, increments [`Self::corrupt_shm_frames`] on decode faults, and returns `Ok(false)`.
    pub fn poll_shm(&mut self) -> Result<bool, SlotCanvasError> {
        let Some(region) = self.shm_region.as_ref() else {
            return Ok(false);
        };
        let current_seq = region.seq();
        if current_seq == 0 || (current_seq & 1) != 0 || current_seq == self.last_shm_seq {
            return Ok(false);
        }
        let (seq, _flags) = match region.read_slot(&mut self.shm_scratch, SHM_SEQLOCK_MAX_RETRIES) {
            Ok(pair) => pair,
            Err(CtlError::Timeout(_)) => return Ok(false),
            Err(err) => return Err(SlotCanvasError::Ctl(err)),
        };
        if seq == 0 || seq == self.last_shm_seq || self.shm_scratch.is_empty() {
            return Ok(false);
        }

        let active_rev = self.atlas.active_pack_rev();
        if let Ok(frame) = ShmSlotFrame::decode_shm_bytes(&self.shm_scratch) {
            self.last_shm_seq = seq;
            if frame.pack_rev < active_rev {
                return Ok(false);
            }
            self.last_shm_frame = Some(frame);
            return Ok(true);
        }
        if let Ok(mg) = serde_json::from_slice::<ShmMinigameFrameView>(&self.shm_scratch) {
            if mg.has_any_field() {
                let frame = mg.into_slot_frame(&self.bounds, seq, active_rev);
                self.last_shm_seq = seq;
                self.last_shm_frame = Some(frame);
                return Ok(true);
            }
        }

        // Corrupt or unrecognized SHM payload: advance seq to prevent spin-looping, preserve LKG.
        self.last_shm_seq = seq;
        self.corrupt_shm_frames = self.corrupt_shm_frames.saturating_add(1);
        Ok(false)
    }

    /// Returns the currently active transport source feeding this slot.
    #[must_use]
    pub fn transport_mode(&self) -> SlotTransportMode {
        if let Some(frame) = &self.last_shm_frame {
            return SlotTransportMode::ShmStream {
                target_hz: frame.target_hz,
            };
        }
        if self.ambient.is_some() {
            return SlotTransportMode::AmbientStateTable;
        }
        if self.shm_region.is_some() {
            return SlotTransportMode::ShmStream {
                target_hz: MIN_SHM_STREAM_HZ,
            };
        }
        SlotTransportMode::Idle
    }

    /// Builds a [`SlotDescriptor`] clamped strictly inside `self.bounds`, emitting [`SceneSprite`]
    /// frames when cached in [`AtlasCache`] or falling back to [`SceneQuad`] tints when absent.
    ///
    /// Returns `Ok(None)` immediately when `!habitat_active` (zero habitat SHM rendering).
    pub fn render(
        &mut self,
        _now_ms: u64,
        habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, SlotCanvasError> {
        if !habitat_active {
            return Ok(None);
        }
        let _ = self.poll_shm()?;

        let Self {
            slot_id,
            bounds,
            atlas,
            ambient,
            last_shm_frame,
            reduce_motion,
            ..
        } = self;

        let (pack_rev, frame_seq, sprites, quads): (u64, u64, &[SpriteDrawCall], &[CanvasQuadSpec]) =
            if let Some(shm) = last_shm_frame.as_ref() {
                (shm.pack_rev, shm.frame_seq, &shm.sprites, &shm.quads)
            } else if let Some(amb) = ambient.as_ref() {
                (amb.pack_rev, amb.frame_seq, &amb.sprites, &amb.quads)
            } else {
                return Ok(None);
            };

        let mut scene_quads = Vec::with_capacity(sprites.len() + quads.len());
        let mut scene_sprites = Vec::with_capacity(sprites.len());
        for sprite in sprites {
            let effective_frame = if *reduce_motion {
                0
            } else {
                sprite.frame_index
            };
            let Some((gx, gy, gw, gh)) =
                clamp_into_bounds(bounds, sprite.x, sprite.y, sprite.width, sprite.height)
            else {
                continue;
            };
            if let Some(sheet) = atlas.get(&sprite.atlas_key) {
                let (_, _, tex_w, tex_h) = sheet.frame_rect(effective_frame);
                scene_sprites.push(SceneSprite {
                    id: sprite.id.clone(),
                    x: gx,
                    y: gy,
                    width: gw,
                    height: gh,
                    tex_w,
                    tex_h,
                    src_rect: None,
                    flip_x: false,
                    rgba_pixels: Arc::new(sheet.extract_frame_rgba(effective_frame)),
                    z_layer: crate::render_target::Z_PANEL,
                });
            } else {
                scene_quads.push(SceneQuad::new(
                    sprite.id.clone(),
                    format!("slot_sprite_frame_{effective_frame}"),
                    gx,
                    gy,
                    gw,
                    gh,
                    ColorRgba::rgba(
                        sprite.fallback_color[0],
                        sprite.fallback_color[1],
                        sprite.fallback_color[2],
                        sprite.fallback_color[3],
                    ),
                ));
            }
        }

        for quad in quads {
            if let Some((gx, gy, gw, gh)) =
                clamp_into_bounds(bounds, quad.x, quad.y, quad.width, quad.height)
            {
                scene_quads.push(SceneQuad::new(
                    quad.id.clone(),
                    quad.kind.clone(),
                    gx,
                    gy,
                    gw,
                    gh,
                    ColorRgba::rgba(quad.color[0], quad.color[1], quad.color[2], quad.color[3]),
                ));
            }
        }

        Ok(Some(SlotDescriptor {
            slot_id: slot_id.clone(),
            bounds: bounds.clone(),
            pack_rev,
            chrome_style: ChromeStyle::Pixel,
            frame_seq,
            quads: scene_quads,
            sprites: scene_sprites,
        }))
    }
}

fn validate_local_rect(x: f64, y: f64, width: f64, height: f64) -> Result<(), SlotCanvasError> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
    {
        return Err(SlotCanvasError::InvalidGeometry(
            "draw item coordinates must be finite with positive width and height".into(),
        ));
    }
    Ok(())
}

fn validate_draw_lists(
    sprites: &[SpriteDrawCall],
    quads: &[CanvasQuadSpec],
) -> Result<(), SlotCanvasError> {
    let total = sprites.len().saturating_add(quads.len());
    if total > MAX_SLOT_DRAW_ITEMS {
        return Err(SlotCanvasError::TooManyDrawItems {
            count: total,
            max: MAX_SLOT_DRAW_ITEMS,
        });
    }
    for sprite in sprites {
        sprite.validate()?;
    }
    for quad in quads {
        quad.validate()?;
    }
    Ok(())
}

/// Offsets local slot coordinates by `bounds.(x, y)` and clamps strictly inside `bounds`
/// so no slot draw call can ever escape its `LayoutRect` (`v2-master.md` §3.4).
///
/// Fails closed (`None`) on non-finite or non-positive `bounds` so `f64::clamp` can never panic.
fn clamp_into_bounds(
    bounds: &LayoutRect,
    local_x: f64,
    local_y: f64,
    width: f64,
    height: f64,
) -> Option<(f64, f64, f64, f64)> {
    if !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width <= 0.0
        || bounds.height <= 0.0
    {
        return None;
    }
    let min_x = bounds.x;
    let min_y = bounds.y;
    let max_x = bounds.x + bounds.width;
    let max_y = bounds.y + bounds.height;
    if !max_x.is_finite() || !max_y.is_finite() || min_x >= max_x || min_y >= max_y {
        return None;
    }

    let x0 = (bounds.x + local_x).clamp(min_x, max_x);
    let y0 = (bounds.y + local_y).clamp(min_y, max_y);
    let x1 = (bounds.x + local_x + width).clamp(min_x, max_x);
    let y1 = (bounds.y + local_y + height).clamp(min_y, max_y);

    let clamped_w = x1 - x0;
    let clamped_h = y1 - y0;
    if clamped_w <= 0.0 || clamped_h <= 0.0 {
        None
    } else {
        Some((x0, y0, clamped_w, clamped_h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_shm_frame_round_trips_and_rejects_truncated_buffers() -> Result<(), SlotCanvasError> {
        let frame = ShmSlotFrame {
            frame_seq: 9,
            target_hz: 30,
            pack_rev: 2,
            sprites: Vec::new(),
            quads: vec![CanvasQuadSpec {
                id: "q0".into(),
                kind: "shm_quad".into(),
                x: 4.0,
                y: 8.0,
                width: 16.0,
                height: 12.0,
                color: [10, 20, 30, 255],
            }],
        };
        let bytes = frame.encode_binary()?;
        let decoded = ShmSlotFrame::decode_shm_bytes(&bytes)?;
        assert_eq!(decoded.frame_seq, 9);
        assert_eq!(decoded.target_hz, 30);
        assert_eq!(decoded.pack_rev, 2);
        assert_eq!(decoded.quads.len(), 1);
        assert_eq!(decoded.quads[0].color, [10, 20, 30, 255]);

        assert!(matches!(
            ShmSlotFrame::decode_shm_bytes(&bytes[..10]),
            Err(SlotCanvasError::ShmDecode(_))
        ));
        Ok(())
    }

    #[test]
    fn minigame_shm_frame_survives_narrow_and_degenerate_bounds_without_panicking() {
        let mg = ShmMinigameFrameView {
            tick: Some(5),
            score: Some(20),
            player_x: Some(300),
            player_y: Some(200),
            jumping: Some(true),
            obstacles: Some(vec![ShmMinigameObstacleView {
                x: 250,
                y: 260,
                width: 24,
                height: 32,
            }]),
        };
        for w in [0.0, -1.0, f64::NAN, 40.0, 40.5, 41.0, 43.9, 44.0, 48.0, 268.0] {
            for h in [0.0, -5.0, f64::NAN, 40.0, 41.0, 48.0, 92.0] {
                let bounds = LayoutRect {
                    id: "slot".into(),
                    x: 0.0,
                    y: 0.0,
                    width: w,
                    height: h,
                    kind: None,
                    extra: serde_json::Map::new(),
                };
                let frame = ShmMinigameFrameView {
                    tick: mg.tick,
                    score: mg.score,
                    player_x: mg.player_x,
                    player_y: mg.player_y,
                    jumping: mg.jumping,
                    obstacles: Some(vec![ShmMinigameObstacleView {
                        x: 250,
                        y: 260,
                        width: 24,
                        height: 32,
                    }]),
                }
                .into_slot_frame(&bounds, 2, 1);
                assert!(frame.validate().is_ok());
            }
        }
    }
}
