//! Hardware OLED display push planner (`hw.lease_acquire`, `hw.lease_release`,
//! `hw.asset_upload`, `hw.draw`) strictly gated on `hw.display_active == true`.
//!
//! When `hw.display_active == false`, this module performs `0` asset hashes/uploads and emits
//! `0` hardware RPC calls (`0%` HW CPU).

use std::collections::BTreeSet;

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::care::{TamagotchiStats, HEARTS_MAX, PIXEL_HEART_GRID};
use crate::error::BuddyError;
use crate::hash::{blake3_hex, rgb8_to_rgb565};
use crate::minigame::MiniGameFrame;

const MAX_PNG_RAW_BYTES: usize = 20 * 1024 * 1024;

/// Dark AMOLED background `(18, 22, 32)` used for default ambient sprite alpha-compositing.
pub const AMBIENT_BG_RGB: (u8, u8, u8) = (18, 22, 32);

/// Biome-tinted RGB8 color tokens for the 600x450 AMOLED HUD, matching Variant `#16` biomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OledBiomePalette {
    pub label: &'static str,
    pub bg_rgb: (u8, u8, u8),
    pub panel_rgb: (u8, u8, u8),
    pub track_rgb: (u8, u8, u8),
    pub border_rgb: (u8, u8, u8),
    pub accent_rgb: (u8, u8, u8),
    pub accent2_rgb: (u8, u8, u8),
    pub amber_rgb: (u8, u8, u8),
    pub text_rgb: (u8, u8, u8),
    pub dim_rgb: (u8, u8, u8),
}

/// Resolves the 600x450 AMOLED / Studio palette for any shipped minimal or pixel biome.
#[must_use]
pub fn resolve_oled_biome_palette(biome_id: &str) -> OledBiomePalette {
    match biome_id {
        "slate-dark" => OledBiomePalette {
            label: "SLATE DARK",
            bg_rgb: (0x0f, 0x11, 0x17),
            panel_rgb: (0x12, 0x15, 0x1d),
            track_rgb: (0x1e, 0x22, 0x2e),
            border_rgb: (0x2b, 0x32, 0x42),
            accent_rgb: (0x5b, 0x8d, 0xef),
            accent2_rgb: (0x38, 0xbd, 0xf8),
            amber_rgb: (0xf5, 0x9e, 0x0b),
            text_rgb: (0xe6, 0xea, 0xf2),
            dim_rgb: (0x8b, 0x95, 0xa8),
        },
        "graphite" => OledBiomePalette {
            label: "GRAPHITE",
            bg_rgb: (0x14, 0x14, 0x16),
            panel_rgb: (0x17, 0x17, 0x1b),
            track_rgb: (0x25, 0x25, 0x2b),
            border_rgb: (0x32, 0x32, 0x3a),
            accent_rgb: (0xa1, 0xa1, 0xaa),
            accent2_rgb: (0x71, 0x71, 0x7a),
            amber_rgb: (0xfb, 0xbf, 0x24),
            text_rgb: (0xec, 0xec, 0xef),
            dim_rgb: (0x93, 0x93, 0x9f),
        },
        "paper-light" => OledBiomePalette {
            label: "PAPER LIGHT",
            bg_rgb: (0xf3, 0xf4, 0xf6),
            panel_rgb: (0xf8, 0xf9, 0xfb),
            track_rgb: (0xee, 0xf0, 0xf4),
            border_rgb: (0xd0, 0xd5, 0xdd),
            accent_rgb: (0x25, 0x63, 0xeb),
            accent2_rgb: (0x02, 0x84, 0xc7),
            amber_rgb: (0xb4, 0x53, 0x09),
            text_rgb: (0x10, 0x18, 0x28),
            dim_rgb: (0x47, 0x54, 0x67),
        },
        "nord-clean" => OledBiomePalette {
            label: "NORD CLEAN",
            bg_rgb: (0x24, 0x29, 0x33),
            panel_rgb: (0x27, 0x2c, 0x36),
            track_rgb: (0x3b, 0x42, 0x52),
            border_rgb: (0x43, 0x4c, 0x5e),
            accent_rgb: (0x88, 0xc0, 0xd0),
            accent2_rgb: (0x81, 0xa1, 0xc1),
            amber_rgb: (0xeb, 0xcb, 0x8b),
            text_rgb: (0xec, 0xef, 0xf4),
            dim_rgb: (0x9a, 0xa7, 0xbd),
        },
        "ancient-temple" => OledBiomePalette {
            label: "ANCIENT TEMPLE",
            bg_rgb: (0x14, 0x10, 0x0d),
            panel_rgb: (0x1f, 0x19, 0x15),
            track_rgb: (0x2a, 0x21, 0x1b),
            border_rgb: (0x63, 0x4d, 0x39),
            accent_rgb: (0xff, 0x9f, 0x1c),
            accent2_rgb: (0x84, 0xcc, 0x16),
            amber_rgb: (0xff, 0x9f, 0x1c),
            text_rgb: (0xf6, 0xee, 0xdc),
            dim_rgb: (0xb8, 0xa3, 0x8b),
        },
        "space" => OledBiomePalette {
            label: "SPACE",
            bg_rgb: (0x07, 0x0b, 0x14),
            panel_rgb: (0x0e, 0x17, 0x26),
            track_rgb: (0x16, 0x22, 0x38),
            border_rgb: (0x2a, 0x43, 0x65),
            accent_rgb: (0x38, 0xbd, 0xf8),
            accent2_rgb: (0x22, 0xd3, 0xee),
            amber_rgb: (0xf5, 0x9e, 0x0b),
            text_rgb: (0xe2, 0xf1, 0xff),
            dim_rgb: (0x84, 0xa5, 0xc7),
        },
        "christmas" => OledBiomePalette {
            label: "CHRISTMAS",
            bg_rgb: (0x12, 0x17, 0x14),
            panel_rgb: (0x24, 0x19, 0x14),
            track_rgb: (0x31, 0x21, 0x19),
            border_rgb: (0x6b, 0x44, 0x2e),
            accent_rgb: (0xf8, 0x71, 0x71),
            accent2_rgb: (0x4a, 0xde, 0x80),
            amber_rgb: (0xfb, 0xbf, 0x24),
            text_rgb: (0xfd, 0xf6, 0xec),
            dim_rgb: (0xc8, 0xad, 0x98),
        },
        "cozy-studio" => OledBiomePalette {
            label: "COZY STUDIO",
            bg_rgb: (0x17, 0x14, 0x12),
            panel_rgb: (0x23, 0x1f, 0x1c),
            track_rgb: (0x2d, 0x28, 0x24),
            border_rgb: (0x57, 0x4e, 0x46),
            accent_rgb: (0xf5, 0x9e, 0x0b),
            accent2_rgb: (0xfb, 0xbf, 0x24),
            amber_rgb: (0xd9, 0xa0, 0x5b),
            text_rgb: (0xf7, 0xf0, 0xe6),
            dim_rgb: (0xb5, 0xa7, 0x98),
        },
        "deep-ocean" => OledBiomePalette {
            label: "DEEP OCEAN",
            bg_rgb: (0x04, 0x13, 0x1a),
            panel_rgb: (0x08, 0x20, 0x2c),
            track_rgb: (0x0d, 0x2c, 0x3b),
            border_rgb: (0x15, 0x5e, 0x75),
            accent_rgb: (0x2d, 0xd4, 0xbf),
            accent2_rgb: (0x38, 0xbd, 0xf8),
            amber_rgb: (0xfb, 0x71, 0x85),
            text_rgb: (0xe6, 0xff, 0xfd),
            dim_rgb: (0x7d, 0xd3, 0xcf),
        },
        "sakura-shrine" => OledBiomePalette {
            label: "SAKURA SHRINE",
            bg_rgb: (0x17, 0x0d, 0x12),
            panel_rgb: (0x24, 0x14, 0x1b),
            track_rgb: (0x31, 0x1a, 0x24),
            border_rgb: (0x7f, 0x29, 0x43),
            accent_rgb: (0xf4, 0x72, 0xb6),
            accent2_rgb: (0xfb, 0x71, 0x85),
            amber_rgb: (0xfb, 0xbf, 0x24),
            text_rgb: (0xff, 0xf1, 0xf5),
            dim_rgb: (0xd6, 0xa4, 0xb4),
        },
        "cyber-arcade" => OledBiomePalette {
            label: "CYBER ARCADE",
            bg_rgb: (0x0b, 0x06, 0x14),
            panel_rgb: (0x15, 0x0c, 0x26),
            track_rgb: (0x20, 0x12, 0x38),
            border_rgb: (0x6d, 0x28, 0xd9),
            accent_rgb: (0xe8, 0x79, 0xf9),
            accent2_rgb: (0x22, 0xd3, 0xee),
            amber_rgb: (0xfd, 0xe0, 0x47),
            text_rgb: (0xf5, 0xf3, 0xff),
            dim_rgb: (0xb7, 0x9c, 0xed),
        },
        "enchanted-forest" => OledBiomePalette {
            label: "ENCHANTED FOREST",
            bg_rgb: (0x0b, 0x13, 0x0e),
            panel_rgb: (0x15, 0x21, 0x18),
            track_rgb: (0x1d, 0x2e, 0x22),
            border_rgb: (0x4d, 0x6b, 0x3c),
            accent_rgb: (0xa3, 0xe6, 0x35),
            accent2_rgb: (0x4a, 0xde, 0x80),
            amber_rgb: (0xfd, 0xe0, 0x47),
            text_rgb: (0xef, 0xfa, 0xe9),
            dim_rgb: (0x9e, 0xb8, 0x96),
        },
        "fourth-of-july" => OledBiomePalette {
            label: "4TH OF JULY",
            bg_rgb: (0x0b, 0x11, 0x24),
            panel_rgb: (0x13, 0x1c, 0x38),
            track_rgb: (0x1b, 0x27, 0x4d),
            border_rgb: (0x33, 0x4e, 0x8c),
            accent_rgb: (0xf4, 0x3f, 0x5e),
            accent2_rgb: (0x60, 0xa5, 0xfa),
            amber_rgb: (0xfb, 0xbf, 0x24),
            text_rgb: (0xf1, 0xf5, 0xff),
            dim_rgb: (0x9d, 0xb4, 0xe0),
        },
        "halloween" => OledBiomePalette {
            label: "HALLOWEEN",
            bg_rgb: (0x12, 0x0c, 0x1a),
            panel_rgb: (0x1d, 0x13, 0x2b),
            track_rgb: (0x28, 0x1a, 0x3b),
            border_rgb: (0x5b, 0x2d, 0x7a),
            accent_rgb: (0xfb, 0x92, 0x3c),
            accent2_rgb: (0xa3, 0xe6, 0x35),
            amber_rgb: (0xfb, 0x92, 0x3c),
            text_rgb: (0xfb, 0xf4, 0xff),
            dim_rgb: (0xbb, 0xa0, 0xcf),
        },
        _ => OledBiomePalette {
            label: "",
            bg_rgb: AMBIENT_BG_RGB,
            panel_rgb: (26, 32, 48),
            track_rgb: (36, 44, 64),
            border_rgb: (64, 78, 108),
            accent_rgb: (255, 106, 92),
            accent2_rgb: (94, 234, 212),
            amber_rgb: (251, 191, 36),
            text_rgb: (241, 245, 249),
            dim_rgb: (148, 163, 184),
        },
    }
}

/// Decoded RGBA8 PNG image produced by [`decode_png_rgba8`].
pub use owo_packs::DecodedPng;

/// Decodes an 8-bit non-interlaced PNG (color types `6` RGBA8 or `2` RGB8, all 5 scanline
/// filters) into RGBA8 pixels via canonical `owo_packs::decode_png_rgba_bounded`.
pub fn decode_png_rgba8(bytes: &[u8]) -> Result<DecodedPng, BuddyError> {
    owo_packs::decode_png_rgba_bounded(bytes, MAX_PNG_RAW_BYTES)
        .map_err(|err| BuddyError::PackValidation(err.to_string()))
}

/// Maps a buddy `pose` / `animation` slug to its canonical sprite-sheet row (`0..=3`).
#[must_use]
pub fn pose_to_sheet_row(pose: &str, animation: &str) -> u16 {
    let key = match animation {
        "typing" | "waving" | "snoozing" | "alarmed" => animation,
        _ => pose,
    };
    match key {
        "waving" | "reacting" | "happy" | "watching" | "excited" => 1,
        "snoozing" | "sleeping" | "nap" | "tired" => 2,
        "alarmed" | "jumping" | "alert" | "error" => 3,
        _ => 0,
    }
}

/// Extracts a `(frame_w x frame_h)` sprite frame at `(row, frame_col % max_cols)` from `png`,
/// alpha-composites onto `bg_rgb`, and converts into RGB565 (`frame_w * frame_h` `u16`s).
pub fn extract_pose_frame_rgb565(
    png: &DecodedPng,
    pose: &str,
    animation: &str,
    row_override: Option<u16>,
    frame_col: u16,
    frame_size: (u16, u16),
    bg_rgb: (u8, u8, u8),
) -> Result<(u16, u16, Vec<u16>), BuddyError> {
    let (frame_w, frame_h) = frame_size;
    if frame_w == 0 || frame_h == 0 {
        return Err(BuddyError::InvalidParams(
            "sprite frame dimensions must be >= 1".into(),
        ));
    }
    let fw = u32::from(frame_w);
    let fh = u32::from(frame_h);
    let expected_rgba = (png.width as usize)
        .checked_mul(png.height as usize)
        .and_then(|px| px.checked_mul(4));
    if expected_rgba != Some(png.rgba.len()) {
        return Err(BuddyError::PackValidation(
            "decoded PNG buffer length mismatch".into(),
        ));
    }
    if png.width < fw || png.height < fh {
        return Err(BuddyError::PackValidation(format!(
            "sprite sheet {}x{} smaller than frame {}x{}",
            png.width, png.height, fw, fh
        )));
    }
    let max_rows = (png.height / fh).max(1);
    let requested_row =
        u32::from(row_override.unwrap_or_else(|| pose_to_sheet_row(pose, animation)));
    let row = requested_row.min(max_rows - 1);
    let max_cols = (png.width / fw).max(1);
    let col = u32::from(frame_col) % max_cols;
    let x0 = col * fw;
    let y0 = row * fh;

    let mut out = Vec::with_capacity((fw as usize) * (fh as usize));
    for dy in 0..fh {
        let sy = (y0 + dy) as usize;
        let row_offset = sy * (png.width as usize) * 4;
        for dx in 0..fw {
            let idx = row_offset + ((x0 + dx) as usize) * 4;
            let r = png.rgba[idx];
            let g = png.rgba[idx + 1];
            let b = png.rgba[idx + 2];
            let a = png.rgba[idx + 3];
            let out_r = alpha_blend_channel(r, bg_rgb.0, a);
            let out_g = alpha_blend_channel(g, bg_rgb.1, a);
            let out_b = alpha_blend_channel(b, bg_rgb.2, a);
            out.push(rgb8_to_rgb565(out_r, out_g, out_b));
        }
    }
    Ok((frame_w, frame_h, out))
}

#[inline]
const fn alpha_blend_channel(fg: u8, bg: u8, alpha: u8) -> u8 {
    let a = alpha as u16;
    let inv = 255u16 - a;
    (((fg as u16) * a + (bg as u16) * inv + 127) / 255) as u8
}

/// Target hardware broker service ID on `owod`.
pub const HW_SERVICE_ID: &str = "hw";

/// Tier 1 (`ambient`) hardware lease level for Buddy habitat.
pub const HW_TIER_AMBIENT: u8 = 1;

/// Tier 2 (`interactive`) hardware lease level for active mini-games.
pub const HW_TIER_INTERACTIVE: u8 = 2;

/// Renewable TTL for Tier 1/2 hardware leases (`30 s`).
pub const DEFAULT_HW_LEASE_TTL_MS: u64 = 30_000;

/// Renewal margin before lease TTL expires (`20 s`).
pub const HW_LEASE_RENEW_AFTER_MS: u64 = 20_000;

/// In-flight guard window preventing duplicate `hw.lease_acquire` bursts while awaiting `ResOk`.
const HW_LEASE_INFLIGHT_TIMEOUT_MS: u64 = 2_000;

/// Retry backoff after a failed `hw.lease_acquire` `ResErr` to avoid tight-loop broker spam.
const HW_LEASE_ERR_BACKOFF_MS: u64 = 500;

/// Outbound `service.call("hw", ...)` operation emitted by `owo-buddyd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundHwCall {
    pub service_id: String,
    pub action: String,
    pub arguments: Map<String, Value>,
    /// Optional asset BLAKE3 digest correlated with `hw.asset_upload` for error rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_digest: Option<String>,
}

/// Telemetry summary of hardware push gating exposed in `buddy.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwPushStatus {
    pub hw_display_active: bool,
    pub active_tier: Option<u8>,
    pub active_lease_id: Option<String>,
    pub uploaded_assets: usize,
    pub upload_calls: u64,
    pub draw_calls: u64,
    pub suppressed_when_inactive: u64,
}

/// Computes the canonical `owo-hw-broker` PSRAM asset BLAKE3 digest:
/// `blake3(width.to_le_bytes() || height.to_le_bytes() || pixels_rgb565_le...)`.
#[must_use]
pub fn compute_hw_asset_blake3(width: u16, height: u16, pixels_rgb565: &[u16]) -> String {
    let mut preimage = Vec::with_capacity(4 + pixels_rgb565.len() * 2);
    preimage.extend_from_slice(&width.to_le_bytes());
    preimage.extend_from_slice(&height.to_le_bytes());
    for &px in pixels_rgb565 {
        preimage.extend_from_slice(&px.to_le_bytes());
    }
    blake3_hex(&preimage)
}

/// Strict `hw.display_active`-gated hardware push state machine.
#[derive(Debug, Default)]
pub struct HwDisplayPusher {
    hw_display_active: bool,
    active_tier: Option<u8>,
    active_lease_id: Option<String>,
    lease_acquired_mono_ms: Option<u64>,
    lease_acquire_inflight: Option<(u8, u64)>,
    lease_retry_after_ms: u64,
    uploaded_asset_hashes: BTreeSet<String>,
    last_drawn_frame: Option<(String, Vec<DrawCmd>)>,
    upload_calls: u64,
    draw_calls: u64,
    suppressed_when_inactive: u64,
}

impl HwDisplayPusher {
    #[must_use]
    pub const fn hw_display_active(&self) -> bool {
        self.hw_display_active
    }

    #[must_use]
    pub const fn active_tier(&self) -> Option<u8> {
        self.active_tier
    }

    #[must_use]
    pub fn has_active_lease(&self) -> bool {
        self.active_lease_id.is_some()
    }

    /// Updates observed `hw.display_active` state from `owod` `StateTable`.
    ///
    /// When `active` transitions to `false`, clears cached active lease tracking without doing
    /// any hardware work.
    pub fn set_display_active(&mut self, active: bool) {
        self.hw_display_active = active;
        if !active {
            self.active_tier = None;
            self.active_lease_id = None;
            self.lease_acquired_mono_ms = None;
            self.lease_acquire_inflight = None;
            self.lease_retry_after_ms = 0;
            self.last_drawn_frame = None;
        }
    }

    /// Records the confirmed `lease_id` returned by `hw.lease_acquire`.
    pub fn record_lease_acquired(&mut self, tier: u8, lease_id: String, now_mono_ms: u64) {
        if self.active_tier != Some(tier)
            || self.active_lease_id.as_deref() != Some(lease_id.as_str())
        {
            self.last_drawn_frame = None;
        }
        self.active_tier = Some(tier);
        self.active_lease_id = Some(lease_id);
        self.lease_acquired_mono_ms = Some(now_mono_ms);
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
    }

    /// Clears the cached lease immediately so the next tick can re-acquire cleanly.
    pub fn clear_lease(&mut self) {
        self.active_tier = None;
        self.active_lease_id = None;
        self.lease_acquired_mono_ms = None;
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
        self.last_drawn_frame = None;
    }

    /// Clears the cached lease after a `ResErr` and arms a short retry backoff.
    pub fn record_lease_error(&mut self, now_mono_ms: u64) {
        self.active_tier = None;
        self.active_lease_id = None;
        self.lease_acquired_mono_ms = None;
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = now_mono_ms.saturating_add(HW_LEASE_ERR_BACKOFF_MS);
        self.last_drawn_frame = None;
    }

    /// Removes a failed `hw.asset_upload` digest from the dedup cache so it can be retried.
    pub fn rollback_asset_upload(&mut self, digest: &str) {
        let _ = self.uploaded_asset_hashes.remove(digest);
    }

    /// Returns `true` when an active lease is due for TTL renewal before `30 s` expiry.
    #[must_use]
    pub fn needs_lease_renewal(&self, now_mono_ms: u64) -> bool {
        if !self.hw_display_active {
            return false;
        }
        let Some(acquired_ms) = self.lease_acquired_mono_ms else {
            return false;
        };
        self.active_lease_id.is_some()
            && now_mono_ms.saturating_sub(acquired_ms) >= HW_LEASE_RENEW_AFTER_MS
    }

    #[must_use]
    pub fn status(&self) -> HwPushStatus {
        HwPushStatus {
            hw_display_active: self.hw_display_active,
            active_tier: self.active_tier,
            active_lease_id: self.active_lease_id.clone(),
            uploaded_assets: self.uploaded_asset_hashes.len(),
            upload_calls: self.upload_calls,
            draw_calls: self.draw_calls,
            suppressed_when_inactive: self.suppressed_when_inactive,
        }
    }

    /// Plans a `hw.lease_acquire` (or TTL renewal) call for `tier` (`1` ambient or `2`
    /// interactive), strictly gated on `hw.display_active == true`.
    pub fn plan_lease_acquire(
        &mut self,
        tier: u8,
        owner_pid: i32,
        pidversion: i32,
        now_mono_ms: u64,
    ) -> Option<OutboundHwCall> {
        if !self.hw_display_active {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return None;
        }
        if self.active_tier == Some(tier)
            && self.active_lease_id.is_some()
            && !self.needs_lease_renewal(now_mono_ms)
        {
            return None;
        }
        if now_mono_ms < self.lease_retry_after_ms {
            return None;
        }
        if let Some((inflight_tier, sent_ms)) = self.lease_acquire_inflight {
            if inflight_tier == tier
                && now_mono_ms.saturating_sub(sent_ms) < HW_LEASE_INFLIGHT_TIMEOUT_MS
            {
                return None;
            }
        }
        self.lease_acquire_inflight = Some((tier, now_mono_ms));
        let mut args = Map::new();
        args.insert("tier".into(), Value::from(tier));
        args.insert("owner_id".into(), Value::String("buddy".into()));
        args.insert("owner_pid".into(), Value::from(owner_pid.max(1)));
        args.insert("pidversion".into(), Value::from(pidversion));
        args.insert("ttl_ms".into(), Value::from(DEFAULT_HW_LEASE_TTL_MS));
        args.insert("audio_policy".into(), Value::String("allow".into()));
        Some(OutboundHwCall {
            service_id: HW_SERVICE_ID.to_owned(),
            action: "lease_acquire".to_owned(),
            arguments: args,
            asset_digest: None,
        })
    }

    /// Plans a `hw.lease_release` call if a lease is currently held.
    pub fn plan_lease_release(&mut self) -> Option<OutboundHwCall> {
        let lease_id = self.active_lease_id.take()?;
        self.active_tier = None;
        self.lease_acquired_mono_ms = None;
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
        self.last_drawn_frame = None;
        let mut args = Map::new();
        args.insert("lease_id".into(), Value::String(lease_id));
        args.insert("owner_id".into(), Value::String("buddy".into()));
        Some(OutboundHwCall {
            service_id: HW_SERVICE_ID.to_owned(),
            action: "lease_release".to_owned(),
            arguments: args,
            asset_digest: None,
        })
    }

    /// Plans a deduplicated `hw.asset_upload` call (`RGB565` pixel buffer) strictly gated on
    /// `hw.display_active == true`.
    ///
    /// - Returns `Ok(None)` immediately with `0` hashing/upload work when `hw.display_active == false`.
    /// - Returns `Ok(Some((digest, Some(call))))` on first upload.
    /// - Returns `Ok(Some((digest, None)))` when already cached so callers still receive `digest`
    ///   for `DrawCmd::BlitAsset` on subsequent frames.
    pub fn plan_asset_upload(
        &mut self,
        width: u16,
        height: u16,
        pixels_rgb565: &[u16],
    ) -> Result<Option<(String, Option<OutboundHwCall>)>, BuddyError> {
        if !self.hw_display_active {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return Ok(None);
        }
        let expected = usize::from(width) * usize::from(height);
        if expected == 0 || pixels_rgb565.len() != expected {
            return Err(BuddyError::InvalidParams(format!(
                "RGB565 pixel buffer length {} != {}x{}",
                pixels_rgb565.len(),
                width,
                height
            )));
        }

        let digest = compute_hw_asset_blake3(width, height, pixels_rgb565);
        if self.uploaded_asset_hashes.contains(&digest) {
            return Ok(Some((digest, None)));
        }

        self.uploaded_asset_hashes.insert(digest.clone());
        self.upload_calls = self.upload_calls.saturating_add(1);

        let mut args = Map::new();
        args.insert("width".into(), Value::from(width));
        args.insert("height".into(), Value::from(height));
        args.insert(
            "pixels_rgb565".into(),
            Value::Array(pixels_rgb565.iter().copied().map(Value::from).collect()),
        );
        Ok(Some((
            digest.clone(),
            Some(OutboundHwCall {
                service_id: HW_SERVICE_ID.to_owned(),
                action: "asset_upload".to_owned(),
                arguments: args,
                asset_digest: Some(digest),
            }),
        )))
    }

    /// Plans a Tier 1 `ambient` `hw.draw` call strictly gated on `hw.display_active == true`
    /// and an active confirmed Tier 1 lease (never fabricates placeholder lease IDs).
    pub fn plan_ambient_draw(
        &mut self,
        buddy_label: &str,
        pose: &str,
        biome_id: &str,
        quip: Option<&str>,
        stats: TamagotchiStats,
        badge: Option<(&str, (i16, i16))>,
    ) -> Result<Option<OutboundHwCall>, BuddyError> {
        if !self.hw_display_active {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return Ok(None);
        }
        if self.active_tier != Some(HW_TIER_AMBIENT) {
            return Ok(None);
        }
        let Some(lease_id) = self.active_lease_id.clone() else {
            return Ok(None);
        };

        let palette = resolve_oled_biome_palette(biome_id);
        let bg = rgb8_to_rgb565(palette.bg_rgb.0, palette.bg_rgb.1, palette.bg_rgb.2);
        let panel = rgb8_to_rgb565(
            palette.panel_rgb.0,
            palette.panel_rgb.1,
            palette.panel_rgb.2,
        );
        let track = rgb8_to_rgb565(
            palette.track_rgb.0,
            palette.track_rgb.1,
            palette.track_rgb.2,
        );
        let border_dim = rgb8_to_rgb565(
            palette.border_rgb.0,
            palette.border_rgb.1,
            palette.border_rgb.2,
        );
        let accent = rgb8_to_rgb565(
            palette.accent_rgb.0,
            palette.accent_rgb.1,
            palette.accent_rgb.2,
        );
        let teal = rgb8_to_rgb565(
            palette.accent2_rgb.0,
            palette.accent2_rgb.1,
            palette.accent2_rgb.2,
        );
        let text = rgb8_to_rgb565(palette.text_rgb.0, palette.text_rgb.1, palette.text_rgb.2);
        let dim = rgb8_to_rgb565(palette.dim_rgb.0, palette.dim_rgb.1, palette.dim_rgb.2);

        let clean_label = sanitize_oled_text(buddy_label, 18);
        let clean_pose = sanitize_oled_text(pose, 14);
        let title_label = if clean_label.is_empty() {
            "OWO BUDDY".to_owned()
        } else {
            clean_label
        };
        let pose_badge = if clean_pose.is_empty() {
            "COZY".to_owned()
        } else {
            clean_pose
        };
        let biome_label = if !palette.label.is_empty() {
            palette.label.to_owned()
        } else {
            let clean = sanitize_oled_text(biome_id, 20).to_ascii_uppercase();
            if clean.is_empty() {
                "STUDIO".to_owned()
            } else {
                clean
            }
        };

        let mut commands = Vec::with_capacity(120);
        commands.push(DrawCmd::Clear { color_rgb565: bg });

        // Header bar with buddy title, active biome label & mode badge.
        commands.push(DrawCmd::FillRect {
            x: 16,
            y: 16,
            width: 568,
            height: 54,
            color_rgb565: panel,
        });
        commands.push(DrawCmd::DrawRect {
            x: 16,
            y: 16,
            width: 568,
            height: 54,
            color_rgb565: accent,
            stroke_px: 2,
        });
        commands.push(DrawCmd::DrawText {
            x: 32,
            y: 24,
            text: title_label.clone(),
            color_rgb565: text,
            scale: Some(2),
        });
        commands.push(DrawCmd::DrawText {
            x: 32,
            y: 50,
            text: format!("BIOME: {biome_label}"),
            color_rgb565: dim,
            scale: Some(1),
        });
        commands.push(DrawCmd::FillRect {
            x: 382,
            y: 26,
            width: 186,
            height: 34,
            color_rgb565: track,
        });
        commands.push(DrawCmd::DrawRect {
            x: 382,
            y: 26,
            width: 186,
            height: 34,
            color_rgb565: teal,
            stroke_px: 1,
        });
        commands.push(DrawCmd::DrawText {
            x: 394,
            y: 36,
            text: pose_badge.clone(),
            color_rgb565: teal,
            scale: Some(2),
        });

        // Main buddy card + bordered sprite viewport.
        commands.push(DrawCmd::FillRect {
            x: 16,
            y: 84,
            width: 568,
            height: 188,
            color_rgb565: panel,
        });
        commands.push(DrawCmd::DrawRect {
            x: 16,
            y: 84,
            width: 568,
            height: 188,
            color_rgb565: border_dim,
            stroke_px: 1,
        });
        commands.push(DrawCmd::FillRect {
            x: 32,
            y: 100,
            width: 120,
            height: 120,
            color_rgb565: bg,
        });
        commands.push(DrawCmd::DrawRect {
            x: 32,
            y: 100,
            width: 120,
            height: 120,
            color_rgb565: teal,
            stroke_px: 2,
        });
        if let Some((hash, (bob_dx, bob_dy))) = badge {
            let blit_x = 60i16.saturating_add(bob_dx).clamp(34, 86);
            let blit_y = 128i16.saturating_add(bob_dy).clamp(102, 154);
            commands.push(DrawCmd::BlitAsset {
                asset_blake3: hash.to_owned(),
                x: blit_x,
                y: blit_y,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            });
        }
        commands.push(DrawCmd::DrawText {
            x: 172,
            y: 108,
            text: format!("{title_label} [{pose_badge}]"),
            color_rgb565: accent,
            scale: Some(2),
        });
        if let Some(line) = quip {
            let clean_quip = sanitize_oled_text(line, 32);
            if !clean_quip.is_empty() {
                commands.push(DrawCmd::DrawText {
                    x: 172,
                    y: 146,
                    text: clean_quip,
                    color_rgb565: text,
                    scale: Some(2),
                });
            }
        }
        commands.push(DrawCmd::DrawText {
            x: 172,
            y: 190,
            text: "TIER 1 AMBIENT".to_owned(),
            color_rgb565: dim,
            scale: Some(1),
        });

        // 3 biome-styled Minecraft pixel hearts card.
        commands.push(DrawCmd::FillRect {
            x: 16,
            y: 286,
            width: 568,
            height: 148,
            color_rgb565: panel,
        });
        commands.push(DrawCmd::DrawRect {
            x: 16,
            y: 286,
            width: 568,
            height: 148,
            color_rgb565: border_dim,
            stroke_px: 1,
        });
        let filled_hearts = stats.hearts.min(HEARTS_MAX);
        let heart_scale: i16 = 8;
        let heart_w: i16 = 9 * heart_scale;
        let heart_gap: i16 = 28;
        let row_w: i16 = heart_w * i16::from(HEARTS_MAX) + heart_gap * i16::from(HEARTS_MAX - 1);
        let row_x0: i16 = 16 + (568 - row_w) / 2;
        let row_y0: i16 = 310;
        let fill_shade = rgb8_to_rgb565(
            (u16::from(palette.accent_rgb.0) * 7 / 10) as u8,
            (u16::from(palette.accent_rgb.1) * 7 / 10) as u8,
            (u16::from(palette.accent_rgb.2) * 7 / 10) as u8,
        );
        for idx in 0..HEARTS_MAX {
            let hx = row_x0 + i16::from(idx) * (heart_w + heart_gap);
            let is_filled = idx < filled_hearts;
            append_oled_pixel_heart(
                &mut commands,
                hx,
                row_y0,
                heart_scale,
                is_filled,
                bg,
                border_dim,
                track,
                accent,
                fill_shade,
                text,
                teal,
            );
        }
        commands.push(DrawCmd::DrawText {
            x: 242,
            y: 396,
            text: format!("HEARTS {filled_hearts}/{HEARTS_MAX}"),
            color_rgb565: dim,
            scale: Some(2),
        });
        commands.push(DrawCmd::Present);

        self.build_draw_call(lease_id, &commands)
    }

    /// Plans a Tier 2 `interactive` `hw.draw` call for an active mini-game frame, strictly gated
    /// on `hw.display_active == true` and an active confirmed Tier 2 lease.
    pub fn plan_interactive_draw(
        &mut self,
        frame: &MiniGameFrame,
    ) -> Result<Option<OutboundHwCall>, BuddyError> {
        self.plan_interactive_draw_with_sprite(frame, None)
    }

    /// Plans a Tier 2 `interactive` `hw.draw` call with an optional uploaded buddy sprite hash.
    pub fn plan_interactive_draw_with_sprite(
        &mut self,
        frame: &MiniGameFrame,
        sprite_blake3: Option<&str>,
    ) -> Result<Option<OutboundHwCall>, BuddyError> {
        if !self.hw_display_active {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return Ok(None);
        }
        if self.active_tier != Some(HW_TIER_INTERACTIVE) {
            return Ok(None);
        }
        let Some(lease_id) = self.active_lease_id.clone() else {
            return Ok(None);
        };
        let cmds = frame.to_hw_draw_cmds_with_sprite(sprite_blake3);
        self.build_draw_call(lease_id, &cmds)
    }

    fn build_draw_call(
        &mut self,
        lease_id: String,
        commands: &[DrawCmd],
    ) -> Result<Option<OutboundHwCall>, BuddyError> {
        // Suppress identical back-to-back frames on the same lease so idle ticks never spam `hw.draw`.
        if let Some((last_lease_id, last_cmds)) = &self.last_drawn_frame {
            if last_lease_id == &lease_id && last_cmds.as_slice() == commands {
                return Ok(None);
            }
        }
        for cmd in commands {
            cmd.validate()?;
        }
        let encoded_commands = serde_json::to_value(commands)
            .map_err(|err| BuddyError::json("serialize hw.draw commands", err))?;
        self.draw_calls = self.draw_calls.saturating_add(1);
        let mut args = Map::new();
        args.insert("lease_id".into(), Value::String(lease_id.clone()));
        args.insert("commands".into(), encoded_commands);
        self.last_drawn_frame = Some((lease_id, commands.to_vec()));
        Ok(Some(OutboundHwCall {
            service_id: HW_SERVICE_ID.to_owned(),
            action: "draw".to_owned(),
            arguments: args,
            asset_digest: None,
        }))
    }
}

fn sanitize_oled_text(input: &str, max_chars: usize) -> String {
    input
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .take(max_chars)
        .collect()
}

/// Appends a crisp `9x8` Minecraft-style pixel heart on the 600x450 OLED using merged horizontal
/// `FillRect` spans so each frame stays compact and under the `< 2 KB` COBS budget.
#[allow(clippy::too_many_arguments)]
fn append_oled_pixel_heart(
    commands: &mut Vec<DrawCmd>,
    x0: i16,
    y0: i16,
    scale: i16,
    filled: bool,
    outline_filled: u16,
    outline_empty: u16,
    empty_fill: u16,
    fill_main: u16,
    fill_shade: u16,
    highlight: u16,
    accent2: u16,
) {
    let color_at = |ch: u8| -> Option<u16> {
        match ch {
            b'.' => None,
            b'O' => Some(if filled { outline_filled } else { outline_empty }),
            b'H' => Some(if filled { highlight } else { empty_fill }),
            b'F' => Some(if filled { fill_main } else { empty_fill }),
            b'S' => Some(if filled { fill_shade } else { empty_fill }),
            b'A' => Some(if filled { accent2 } else { empty_fill }),
            _ => None,
        }
    };
    let cell_w = u16::try_from(scale.max(1)).unwrap_or(1);
    for (row_idx, row) in PIXEL_HEART_GRID.iter().enumerate() {
        let py = y0 + (row_idx as i16) * scale;
        let mut col = 0usize;
        while col < row.len() {
            let Some(c) = color_at(row[col]) else {
                col += 1;
                continue;
            };
            let start = col;
            col += 1;
            while col < row.len() && color_at(row[col]) == Some(c) {
                col += 1;
            }
            let span = u16::try_from(col - start).unwrap_or(1);
            commands.push(DrawCmd::FillRect {
                x: x0 + (start as i16) * scale,
                y: py,
                width: span.saturating_mul(cell_w),
                height: cell_w,
                color_rgb565: c,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{c_int, c_ulong};
    use std::path::PathBuf;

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

    fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
        let (ai, bi, ci) = (i32::from(a), i32::from(b), i32::from(c));
        let p = ai + bi - ci;
        let (pa, pb, pc) = ((p - ai).abs(), (p - bi).abs(), (p - ci).abs());
        if pa <= pb && pa <= pc {
            a
        } else if pb <= pc {
            b
        } else {
            c
        }
    }

    fn push_chunk(out: &mut Vec<u8>, tag: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(&tag);
        out.extend_from_slice(data);
        out.extend_from_slice(&owo_packs::png_crc32(&out[start..]).to_be_bytes());
    }

    fn encode_filtered_png(
        width: u32,
        height: u32,
        color_type: u8,
        pixels: &[u8],
        row_filters: &[u8],
    ) -> Result<Vec<u8>, String> {
        let bpp = match color_type {
            2 => 3usize,
            6 => 4usize,
            other => return Err(format!("unsupported test color_type {other}")),
        };
        let stride = (width as usize) * bpp;
        let mut raw = Vec::with_capacity((height as usize) * (1 + stride));
        for y in 0..(height as usize) {
            let f = row_filters[y % row_filters.len()];
            raw.push(f);
            let row = &pixels[y * stride..(y + 1) * stride];
            let prev_row = if y > 0 {
                Some(&pixels[(y - 1) * stride..y * stride])
            } else {
                None
            };
            for x in 0..stride {
                let cur = row[x];
                let left = if x >= bpp { row[x - bpp] } else { 0 };
                let up = prev_row.map_or(0, |r| r[x]);
                let up_left = if x >= bpp {
                    prev_row.map_or(0, |r| r[x - bpp])
                } else {
                    0
                };
                let filtered = match f {
                    0 => cur,
                    1 => cur.wrapping_sub(left),
                    2 => cur.wrapping_sub(up),
                    3 => cur.wrapping_sub(((u16::from(left) + u16::from(up)) / 2) as u8),
                    4 => cur.wrapping_sub(paeth_predictor(left, up, up_left)),
                    other => return Err(format!("invalid test filter {other}")),
                };
                raw.push(filtered);
            }
        }
        let src_len = c_ulong::try_from(raw.len()).map_err(|_| "len".to_owned())?;
        let bound = unsafe { compressBound(src_len) };
        let mut compressed = vec![0u8; usize::try_from(bound).map_err(|_| "bound".to_owned())?];
        let mut dest_len = bound;
        let rc = unsafe {
            compress2(
                compressed.as_mut_ptr(),
                &raw mut dest_len,
                raw.as_ptr(),
                src_len,
                6,
            )
        };
        if rc != 0 {
            return Err(format!("compress2 failed: {rc}"));
        }
        compressed.truncate(usize::try_from(dest_len).map_err(|_| "dest_len".to_owned())?);

        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = color_type;
        push_chunk(&mut png, *b"IHDR", &ihdr);
        push_chunk(&mut png, *b"IDAT", &compressed);
        push_chunk(&mut png, *b"IEND", &[]);
        Ok(png)
    }

    #[test]
    fn png_decoder_handles_all_five_filters_for_rgba8_and_rgb8(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let w = 6u32;
        let h = 5u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.push(((x * 41 + y * 19) & 0xFF) as u8);
                rgba.push(((x * 17 + y * 53) & 0xFF) as u8);
                rgba.push(((x * 29 + y * 37) & 0xFF) as u8);
                rgba.push(if (x + y) % 2 == 0 { 255 } else { 128 });
            }
        }
        let png_rgba = encode_filtered_png(w, h, 6, &rgba, &[0, 1, 2, 3, 4])?;
        let decoded_rgba = decode_png_rgba8(&png_rgba)?;
        assert_eq!(decoded_rgba.width, w);
        assert_eq!(decoded_rgba.height, h);
        assert_eq!(decoded_rgba.rgba, rgba);

        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        let mut expected_rgb_as_rgba = Vec::with_capacity((w * h * 4) as usize);
        for chunk in rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&chunk[..3]);
            expected_rgb_as_rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
        }
        let png_rgb = encode_filtered_png(w, h, 2, &rgb, &[4, 3, 2, 1, 0])?;
        let decoded_rgb = decode_png_rgba8(&png_rgb)?;
        assert_eq!(decoded_rgb.rgba, expected_rgb_as_rgba);
        Ok(())
    }

    #[test]
    fn png_decoder_extracts_real_pincer_sheet_pose_frames_and_rejects_corrupt_png(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sheet_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/buddies/pincer/sheet.png");
        let bytes = std::fs::read(&sheet_path)?;
        let decoded = decode_png_rgba8(&bytes)?;
        assert_eq!(decoded.width, 512);
        assert_eq!(decoded.height, 256);

        let mut digests = BTreeSet::new();
        for (pose, anim) in [
            ("working", "typing"),
            ("reacting", "waving"),
            ("sleeping", "snoozing"),
            ("alarmed", "alarmed"),
        ] {
            let (fw, fh, pixels) =
                extract_pose_frame_rgb565(&decoded, pose, anim, None, 0, (64, 64), AMBIENT_BG_RGB)?;
            assert_eq!((fw, fh), (64, 64));
            assert_eq!(pixels.len(), 64 * 64);
            let bg565 = rgb8_to_rgb565(AMBIENT_BG_RGB.0, AMBIENT_BG_RGB.1, AMBIENT_BG_RGB.2);
            assert_eq!(
                pixels[0], bg565,
                "transparent corner must composite onto dark AMOLED bg"
            );
            assert!(
                pixels.iter().any(|&p| p != bg565),
                "sprite frame must contain non-bg pixels"
            );
            digests.insert(compute_hw_asset_blake3(fw, fh, &pixels));
        }
        assert_eq!(
            digests.len(),
            4,
            "each buddy pose row should yield a distinct frame"
        );

        // Reject corrupt signature, truncated zlib stream, or mismatched RGBA buffer fail-closed.
        assert!(decode_png_rgba8(b"not-a-png").is_err());
        let mut bad = bytes.clone();
        bad.truncate(40);
        assert!(decode_png_rgba8(&bad).is_err());
        let short_rgba = DecodedPng {
            width: 64,
            height: 64,
            rgba: vec![0u8; 16],
        };
        assert!(extract_pose_frame_rgb565(
            &short_rgba,
            "idle",
            "typing",
            None,
            0,
            (64, 64),
            AMBIENT_BG_RGB
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn plan_ambient_draw_renders_amoled_hud_cards_and_three_hearts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        pusher.record_lease_acquired(1, "lease_t1_hud".to_owned(), 100);
        let digest = compute_hw_asset_blake3(64, 64, &[rgb8_to_rgb565(18, 22, 32); 64 * 64]);
        let call = pusher
            .plan_ambient_draw(
                "Pincer",
                "reacting",
                "cozy-studio",
                Some("all checks green!"),
                TamagotchiStats {
                    happiness: 80,
                    energy: 70,
                    focus_xp: 42,
                    hearts: 2,
                },
                Some((&digest, (0, 0))),
            )?
            .ok_or("expected outbound hw.draw")?;
        let cmds: Vec<DrawCmd> = serde_json::from_value(call.arguments["commands"].clone())?;
        assert!(cmds.iter().any(
            |c| matches!(c, DrawCmd::BlitAsset { asset_blake3, .. } if asset_blake3 == &digest)
        ));
        let texts: Vec<&str> = cmds
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.contains(&"HEARTS 2/3"),
            "OLED ambient card should show 2/3 hearts readout, got {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("HAPPY") || t.contains("ENERGY") || t.contains("XP")),
            "OLED ambient card must remove legacy HAPPY/ENERGY/XP bars, got {texts:?}"
        );
        let fill_count = cmds
            .iter()
            .filter(|c| matches!(c, DrawCmd::FillRect { .. }))
            .count();
        assert!(
            fill_count >= 24,
            "expected panel fills plus 3 crisp pixel hearts"
        );
        assert!(matches!(cmds.last(), Some(DrawCmd::Present)));

        // Worst-case 3/3 filled hearts must stay well under the 255-cmd / 2048-byte COBS frame budget.
        let full_call = pusher
            .plan_ambient_draw(
                "Pincer",
                "excited",
                "cyber-arcade",
                Some("all 3 hearts filled and sparkling"),
                TamagotchiStats {
                    happiness: 100,
                    energy: 100,
                    focus_xp: 999,
                    hearts: 3,
                },
                Some((&digest, (2, -2))),
            )?
            .ok_or("expected full-hearts hw.draw")?;
        let full_cmds: Vec<DrawCmd> = serde_json::from_value(full_call.arguments["commands"].clone())?;
        assert!(
            full_cmds.len() <= 255,
            "OLED ambient frame command count {} exceeds wire byte cap",
            full_cmds.len()
        );
        // Conservative COBS wire estimate: each FillRect=11B, DrawRect=12B, BlitAsset=37B, Clear=3B, Present=1B, DrawText=8+len.
        let estimated_wire_bytes: usize = 2
            + full_cmds
                .iter()
                .map(|c| match c {
                    DrawCmd::Clear { .. } => 3,
                    DrawCmd::FillRect { .. } => 11,
                    DrawCmd::DrawRect { .. } => 12,
                    DrawCmd::BlitAsset { .. } => 37,
                    DrawCmd::DrawText { text, .. } => 8 + text.len(),
                    DrawCmd::Present => 1,
                    _ => 16,
                })
                .sum::<usize>();
        assert!(
            estimated_wire_bytes < 2_000,
            "worst-case 3-heart OLED frame estimated {estimated_wire_bytes}B >= 2000B COBS packet budget"
        );
        Ok(())
    }
}
