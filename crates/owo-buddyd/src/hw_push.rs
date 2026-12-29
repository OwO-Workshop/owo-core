//! Hardware OLED display push planner (`hw.lease_acquire`, `hw.lease_release`,
//! `hw.asset_upload`, `hw.draw`) gated on habitat active and `hw.display_active == true`.
//!
//! When either gate is false, this module performs `0` asset hashes/uploads and emits
//! `0` hardware RPC calls (`0%` HW CPU).

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use owo_ctl::{
    AudioPolicy, DisplayGateState, DrawCmd, HwDisplayClient, HwDisplayIntent,
    HW_LEASE_ERR_BACKOFF_MS, HW_LEASE_INFLIGHT_TIMEOUT_MS,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::care::{TamagotchiStats, HEARTS_MAX, PIXEL_HEART_GRID};
use crate::error::BuddyError;
use crate::hash::rgb8_to_rgb565;
use crate::minigame::MiniGameFrame;
use crate::watcher::PackIndexSnapshot;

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
pub use owo_ctl::DEFAULT_HW_LEASE_TTL_MS;

/// Renewal margin before lease TTL expires (`20 s`).
pub use owo_ctl::HW_LEASE_RENEW_AFTER_MS;

/// Live ambient animation cadence on the 600x450 AMOLED (`~3 Hz`).
pub const AMBIENT_ANIM_STEP_MS: u64 = 330;

/// Buddy owner id stamped on every hardware lease call.
pub const HW_OWNER_ID: &str = "buddy";

/// Typed outbound hardware intent. Serialized once at the `flush_effects` wire edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HwIntent {
    LeaseAcquire {
        tier: u8,
        generation: u64,
        owner_id: String,
        owner_pid: i32,
        pidversion: i32,
        ttl_ms: u64,
        audio_policy: String,
    },
    LeaseRelease {
        lease_id: String,
        owner_id: String,
    },
    AssetUpload {
        digest: String,
        width: u16,
        height: u16,
        pixels_rgb565: Vec<u16>,
    },
    Draw {
        lease_id: String,
        commands: Vec<DrawCmd>,
    },
}

impl HwIntent {
    #[must_use]
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::LeaseAcquire { .. } => "lease_acquire",
            Self::LeaseRelease { .. } => "lease_release",
            Self::AssetUpload { .. } => "asset_upload",
            Self::Draw { .. } => "draw",
        }
    }

    #[must_use]
    pub fn asset_digest(&self) -> Option<&str> {
        match self {
            Self::AssetUpload { digest, .. } => Some(digest.as_str()),
            _ => None,
        }
    }

    /// Draw commands when this intent is `hw.draw`.
    #[must_use]
    pub fn draw_commands(&self) -> Option<&[DrawCmd]> {
        match self {
            Self::Draw { commands, .. } => Some(commands),
            _ => None,
        }
    }

    /// Requested lease tier when this intent is `hw.lease_acquire`.
    #[must_use]
    pub fn lease_acquire_tier(&self) -> Option<u8> {
        match self {
            Self::LeaseAcquire { tier, .. } => Some(*tier),
            _ => None,
        }
    }

    /// Local acquire generation when this intent is `hw.lease_acquire`.
    #[must_use]
    pub fn lease_acquire_generation(&self) -> Option<u64> {
        match self {
            Self::LeaseAcquire { generation, .. } => Some(*generation),
            _ => None,
        }
    }

    /// Serializes this intent into `service.call` arguments.
    pub fn to_arguments(&self) -> Result<Map<String, Value>, BuddyError> {
        let mut args = Map::new();
        match self {
            Self::LeaseAcquire {
                tier,
                owner_id,
                owner_pid,
                pidversion,
                ttl_ms,
                audio_policy,
                ..
            } => {
                args.insert("tier".into(), Value::from(*tier));
                args.insert("owner_id".into(), Value::String(owner_id.clone()));
                args.insert("owner_pid".into(), Value::from(*owner_pid));
                args.insert("pidversion".into(), Value::from(*pidversion));
                args.insert("ttl_ms".into(), Value::from(*ttl_ms));
                args.insert("audio_policy".into(), Value::String(audio_policy.clone()));
            }
            Self::LeaseRelease { lease_id, owner_id } => {
                args.insert("lease_id".into(), Value::String(lease_id.clone()));
                args.insert("owner_id".into(), Value::String(owner_id.clone()));
            }
            Self::AssetUpload {
                width,
                height,
                pixels_rgb565,
                ..
            } => {
                args.insert("width".into(), Value::from(*width));
                args.insert("height".into(), Value::from(*height));
                args.insert(
                    "pixels_rgb565".into(),
                    Value::Array(pixels_rgb565.iter().copied().map(Value::from).collect()),
                );
            }
            Self::Draw { lease_id, commands } => {
                let encoded_commands = serde_json::to_value(commands)
                    .map_err(|err| BuddyError::json("serialize hw.draw commands", err))?;
                args.insert("lease_id".into(), Value::String(lease_id.clone()));
                args.insert("commands".into(), encoded_commands);
            }
        }
        Ok(args)
    }
}

/// Typed inbound hardware reply correlated by lease id, requested tier, and acquire generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HwReply {
    LeaseAcquired {
        requested_tier: u8,
        resolved_tier: u8,
        lease_id: String,
        generation: u64,
    },
    LeaseAcquireFailed {
        requested_tier: u8,
        generation: u64,
    },
    AssetUploadFailed {
        digest: String,
    },
    DrawFailed {
        lease_id: String,
    },
}

/// Borrowed Buddy snapshot consumed by [`HwDisplayPusher`] projection methods.
#[derive(Clone, Copy)]
pub struct BuddyHwView<'a> {
    pub habitat_active: bool,
    pub minigame_frame: Option<&'a MiniGameFrame>,
    pub buddy_id: &'a str,
    pub buddy_label: &'a str,
    pub pose: &'a str,
    pub animation: &'a str,
    pub biome_id: &'a str,
    pub quip: Option<&'a str>,
    pub stats: TamagotchiStats,
    pub buddy_root: &'a Path,
    pub snapshot: &'a PackIndexSnapshot,
    pub owner_pid: i32,
    pub owner_pidversion: i32,
    pub now_ms: u64,
}

/// Parsed `hw.display_active` StateTable payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwDisplayStateDelta {
    pub active: bool,
    pub audio_muted: bool,
    pub broker_restarted: bool,
}

/// Parses `hw.display_active` payloads, preferring `terminal_connected` over `active`.
#[must_use]
pub fn parse_hw_display_state_delta(payload: Option<&Map<String, Value>>) -> HwDisplayStateDelta {
    let gate = payload
        .map(DisplayGateState::from_payload)
        .unwrap_or_default();
    HwDisplayStateDelta {
        active: gate.habitat_active(),
        audio_muted: gate.audio_muted,
        broker_restarted: gate.broker_restarted,
    }
}

#[derive(Debug, Clone)]
struct CachedBuddySheet {
    buddy_id: String,
    sheet_blake3: String,
    decoded: DecodedPng,
}

struct ExtractedSpriteFrame {
    width: u16,
    height: u16,
    pixels: Vec<u16>,
    bob: (i16, i16),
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
pub use owo_ctl::compute_hw_asset_blake3;

/// Habitat- and `hw.display_active`-gated hardware push state machine.
#[derive(Debug)]
pub struct HwDisplayPusher {
    hw_display_active: bool,
    active_tier: Option<u8>,
    active_lease_id: Option<String>,
    lease_acquired_mono_ms: Option<u64>,
    lease_acquire_inflight: Option<(u8, u64, u64)>,
    lease_acquire_generation: u64,
    deferred_unmatched_lease_ids: BTreeSet<String>,
    lease_retry_after_ms: u64,
    lease_retry_tier: Option<u8>,
    uploaded_asset_hashes: BTreeSet<String>,
    last_drawn_frame: Option<(String, Vec<DrawCmd>)>,
    upload_calls: u64,
    draw_calls: u64,
    suppressed_when_inactive: u64,
    cached_sheet: Option<CachedBuddySheet>,
    ambient_frame_idx: u16,
    last_ambient_draw_ms: u64,
    ambient_frame_count: u16,
    client: HwDisplayClient,
}

impl Default for HwDisplayPusher {
    fn default() -> Self {
        Self {
            hw_display_active: false,
            active_tier: None,
            active_lease_id: None,
            lease_acquired_mono_ms: None,
            lease_acquire_inflight: None,
            lease_acquire_generation: 0,
            deferred_unmatched_lease_ids: BTreeSet::new(),
            lease_retry_after_ms: 0,
            lease_retry_tier: None,
            uploaded_asset_hashes: BTreeSet::new(),
            last_drawn_frame: None,
            upload_calls: 0,
            draw_calls: 0,
            suppressed_when_inactive: 0,
            cached_sheet: None,
            ambient_frame_idx: 0,
            last_ambient_draw_ms: 0,
            ambient_frame_count: 0,
            client: HwDisplayClient::new(
                HW_OWNER_ID,
                1,
                1,
                1,
                DEFAULT_HW_LEASE_TTL_MS,
                AudioPolicy::Allow,
            ),
        }
    }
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
        self.sync_client_gate();
        if !active {
            self.active_tier = None;
            self.active_lease_id = None;
            self.lease_acquired_mono_ms = None;
            self.abandon_inflight_acquire();
            self.lease_retry_after_ms = 0;
            self.lease_retry_tier = None;
            self.last_drawn_frame = None;
            let _ = self.client.plan_lease_release();
        }
    }

    fn sync_client_gate(&mut self) {
        let mut payload = Map::new();
        payload.insert("active".into(), Value::Bool(self.hw_display_active));
        payload.insert(
            "terminal_connected".into(),
            Value::Bool(self.hw_display_active),
        );
        let _ = self.client.apply_display_payload(&payload);
    }

    /// Records the confirmed `lease_id` returned by `hw.lease_acquire`.
    pub fn record_lease_acquired(&mut self, tier: u8, lease_id: String, now_mono_ms: u64) {
        if self.active_tier != Some(tier)
            || self.active_lease_id.as_deref() != Some(lease_id.as_str())
        {
            self.last_drawn_frame = None;
        }
        self.active_tier = Some(tier);
        self.active_lease_id = Some(lease_id.clone());
        self.lease_acquired_mono_ms = Some(now_mono_ms);
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
        self.lease_retry_tier = None;
        self.client.set_tier(tier);
        self.client.record_lease_acquired(lease_id, now_mono_ms);
    }

    /// Clears the cached lease immediately so the next tick can re-acquire cleanly.
    pub fn clear_lease(&mut self) {
        self.active_tier = None;
        self.active_lease_id = None;
        self.lease_acquired_mono_ms = None;
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
        self.lease_retry_tier = None;
        self.last_drawn_frame = None;
        let _ = self.client.plan_lease_release();
    }

    fn inflight_matches(&self, requested_tier: u8, generation: u64) -> bool {
        self.lease_acquire_inflight
            .is_some_and(|(tier, inflight_generation, _)| {
                tier == requested_tier && inflight_generation == generation
            })
    }

    fn abandon_inflight_acquire(&mut self) {
        if self.lease_acquire_inflight.take().is_some() {
            self.lease_acquire_generation = self.lease_acquire_generation.saturating_add(1);
        }
        self.client.abandon_inflight_acquire();
    }

    fn stash_or_release_unmatched_grant(&mut self, lease_id: String) -> Vec<HwIntent> {
        if self.lease_acquire_inflight.is_some() {
            self.deferred_unmatched_lease_ids.insert(lease_id);
            Vec::new()
        } else {
            vec![HwIntent::LeaseRelease {
                lease_id,
                owner_id: HW_OWNER_ID.to_owned(),
            }]
        }
    }

    fn take_deferred_releases(&mut self, keep_lease_id: Option<&str>) -> Vec<HwIntent> {
        let deferred = std::mem::take(&mut self.deferred_unmatched_lease_ids);
        deferred
            .into_iter()
            .filter(|lease_id| keep_lease_id != Some(lease_id.as_str()))
            .map(|lease_id| HwIntent::LeaseRelease {
                lease_id,
                owner_id: HW_OWNER_ID.to_owned(),
            })
            .collect()
    }

    fn record_lease_acquire_failed(
        &mut self,
        requested_tier: u8,
        generation: u64,
        now_mono_ms: u64,
    ) {
        if !self.inflight_matches(requested_tier, generation) {
            return;
        }
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = now_mono_ms.saturating_add(HW_LEASE_ERR_BACKOFF_MS);
        self.lease_retry_tier = Some(requested_tier);
        let held = match (
            self.active_tier,
            self.active_lease_id.clone(),
            self.lease_acquired_mono_ms,
        ) {
            (Some(tier), Some(lease_id), Some(acquired_ms)) if tier != requested_tier => {
                Some((tier, lease_id, acquired_ms))
            }
            _ => None,
        };
        self.client.record_lease_acquire_failed(now_mono_ms);
        if let Some((tier, lease_id, acquired_ms)) = held {
            self.client.set_tier(tier);
            self.client.record_lease_acquired(lease_id, acquired_ms);
        }
        if self.active_tier == Some(requested_tier) {
            self.active_tier = None;
            self.active_lease_id = None;
            self.lease_acquired_mono_ms = None;
            self.last_drawn_frame = None;
        }
    }

    /// Removes a failed `hw.asset_upload` digest from the dedup cache so it can be retried.
    pub fn rollback_asset_upload(&mut self, digest: &str) {
        let _ = self.uploaded_asset_hashes.remove(digest);
        self.client.rollback_asset_upload(digest);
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

    /// Generation of the in-flight `hw.lease_acquire`, if one is outstanding.
    #[must_use]
    pub(crate) fn inflight_lease_acquire_generation(&self) -> Option<u64> {
        self.lease_acquire_inflight
            .map(|(_, generation, _)| generation)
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
    ) -> Option<HwIntent> {
        if !self.hw_display_active {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return None;
        }
        self.client.set_owner(owner_pid, pidversion);
        self.client.set_tier(tier);
        self.sync_client_gate();
        let Some(HwDisplayIntent::LeaseAcquire(params)) =
            self.client.plan_lease_acquire(now_mono_ms)
        else {
            return None;
        };
        self.lease_acquire_generation = self.lease_acquire_generation.saturating_add(1);
        let generation = self.lease_acquire_generation;
        self.lease_acquire_inflight = Some((params.tier, generation, now_mono_ms));
        self.lease_retry_after_ms = 0;
        self.lease_retry_tier = None;
        Some(HwIntent::LeaseAcquire {
            tier: params.tier,
            generation,
            owner_id: params.owner_id,
            owner_pid: params.owner_pid,
            pidversion: params.pidversion,
            ttl_ms: params.ttl_ms,
            audio_policy: match params.audio_policy {
                AudioPolicy::Allow => "allow".to_owned(),
                AudioPolicy::Mute => "mute".to_owned(),
            },
        })
    }

    /// Plans a `hw.lease_release` call if a lease is currently held.
    pub fn plan_lease_release(&mut self) -> Option<HwIntent> {
        let lease_id = self.active_lease_id.take()?;
        self.active_tier = None;
        self.lease_acquired_mono_ms = None;
        self.lease_acquire_inflight = None;
        self.lease_retry_after_ms = 0;
        self.lease_retry_tier = None;
        self.last_drawn_frame = None;
        let owner_id = match self.client.plan_lease_release() {
            Some(HwDisplayIntent::LeaseRelease(params)) => params.owner_id,
            _ => HW_OWNER_ID.to_owned(),
        };
        Some(HwIntent::LeaseRelease { lease_id, owner_id })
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
    ) -> Result<Option<(String, Option<HwIntent>)>, BuddyError> {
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

        let Some((digest, intent)) = self.client.plan_asset_upload(width, height, pixels_rgb565)
        else {
            self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            return Ok(None);
        };
        if intent.is_none() {
            self.uploaded_asset_hashes.insert(digest.clone());
            return Ok(Some((digest, None)));
        }
        self.uploaded_asset_hashes.insert(digest.clone());
        self.upload_calls = self.upload_calls.saturating_add(1);
        Ok(Some((
            digest.clone(),
            Some(HwIntent::AssetUpload {
                digest,
                width,
                height,
                pixels_rgb565: pixels_rgb565.to_vec(),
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
    ) -> Result<Option<HwIntent>, BuddyError> {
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
    ) -> Result<Option<HwIntent>, BuddyError> {
        self.plan_interactive_draw_with_sprite(frame, None)
    }

    /// Plans a Tier 2 `interactive` `hw.draw` call with an optional uploaded buddy sprite hash.
    pub fn plan_interactive_draw_with_sprite(
        &mut self,
        frame: &MiniGameFrame,
        sprite_blake3: Option<&str>,
    ) -> Result<Option<HwIntent>, BuddyError> {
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
    ) -> Result<Option<HwIntent>, BuddyError> {
        // Suppress identical back-to-back frames on the same lease so idle ticks never spam `hw.draw`.
        if let Some((last_lease_id, last_cmds)) = &self.last_drawn_frame {
            if last_lease_id == &lease_id && last_cmds.as_slice() == commands {
                return Ok(None);
            }
        }
        for cmd in commands {
            cmd.validate()?;
        }
        self.draw_calls = self.draw_calls.saturating_add(1);
        self.last_drawn_frame = Some((lease_id.clone(), commands.to_vec()));
        Ok(Some(HwIntent::Draw {
            lease_id,
            commands: commands.to_vec(),
        }))
    }

    fn projection_active(&self, view: &BuddyHwView<'_>) -> bool {
        self.hw_display_active && view.habitat_active
    }

    fn desired_tier(view: &BuddyHwView<'_>) -> u8 {
        if view.minigame_frame.is_some() {
            HW_TIER_INTERACTIVE
        } else {
            HW_TIER_AMBIENT
        }
    }

    /// Applies a parsed `hw.display_active` delta and returns the follow-up intents.
    pub fn on_display_state_delta(
        &mut self,
        delta: HwDisplayStateDelta,
        view: &BuddyHwView<'_>,
    ) -> Result<Vec<HwIntent>, BuddyError> {
        if delta.broker_restarted {
            self.clear_lease();
        }
        self.set_display_active(delta.active);
        self.sync(view, false)
    }

    /// Reconciles habitat, tier, lease, sprite cache, upload dedup, and immediate draw.
    pub fn sync(
        &mut self,
        view: &BuddyHwView<'_>,
        reset_anim: bool,
    ) -> Result<Vec<HwIntent>, BuddyError> {
        if reset_anim {
            self.ambient_frame_idx = 0;
            self.cached_sheet = None;
            self.last_drawn_frame = None;
        }
        let mut intents = Vec::new();
        if !self.projection_active(view) {
            if self.hw_display_active {
                self.suppressed_when_inactive = self.suppressed_when_inactive.saturating_add(1);
            }
            self.abandon_inflight_acquire();
            intents.extend(self.take_deferred_releases(None));
            if let Some(release) = self.plan_lease_release() {
                intents.push(release);
            }
            return Ok(intents);
        }

        let desired = Self::desired_tier(view);
        if self.has_active_lease() && self.active_tier != Some(desired) {
            if let Some(release) = self.plan_lease_release() {
                intents.push(release);
            }
        }
        if let Some(acquire) =
            self.plan_lease_acquire(desired, view.owner_pid, view.owner_pidversion, view.now_ms)
        {
            intents.push(acquire);
        }
        if self.active_tier == Some(desired) && self.has_active_lease() {
            self.push_current_frame(view, &mut intents)?;
        } else if desired == HW_TIER_AMBIENT {
            self.push_ambient_upload_only(view, &mut intents)?;
        }
        Ok(intents)
    }

    /// Advances lease renewal, 3 Hz ambient cadence, and lease-error backoff retry.
    pub fn tick(&mut self, view: &BuddyHwView<'_>) -> Result<Vec<HwIntent>, BuddyError> {
        let mut intents = Vec::new();
        if !self.projection_active(view) {
            return Ok(intents);
        }
        let desired = Self::desired_tier(view);
        let needs_acquire = !self.has_active_lease()
            || self.active_tier != Some(desired)
            || self.needs_lease_renewal(view.now_ms);
        if needs_acquire {
            if self.has_active_lease() && self.active_tier != Some(desired) {
                if let Some(release) = self.plan_lease_release() {
                    intents.push(release);
                }
            }
            if let Some(acquire) =
                self.plan_lease_acquire(desired, view.owner_pid, view.owner_pidversion, view.now_ms)
            {
                intents.push(acquire);
            }
        }
        if view.minigame_frame.is_some() {
            if self.active_tier == Some(HW_TIER_INTERACTIVE) && self.has_active_lease() {
                self.push_current_frame(view, &mut intents)?;
            }
            return Ok(intents);
        }
        if self.active_tier == Some(HW_TIER_AMBIENT) && self.has_active_lease() {
            let anim_due = ambient_animation_frames(view) > 1
                && view.now_ms.saturating_sub(self.last_ambient_draw_ms) >= AMBIENT_ANIM_STEP_MS;
            if anim_due {
                self.ambient_frame_idx = self.ambient_frame_idx.wrapping_add(1);
                self.last_ambient_draw_ms = view.now_ms;
                self.push_current_frame(view, &mut intents)?;
            }
        }
        Ok(intents)
    }

    /// Applies a typed hardware reply, drawing immediately or releasing a stale grant.
    pub fn on_reply(
        &mut self,
        reply: HwReply,
        view: &BuddyHwView<'_>,
    ) -> Result<Vec<HwIntent>, BuddyError> {
        match reply {
            HwReply::LeaseAcquired {
                requested_tier,
                resolved_tier,
                lease_id,
                generation,
            } => {
                let inflight_matches = self.inflight_matches(requested_tier, generation);
                let held_same_lease = self.active_lease_id.as_deref() == Some(lease_id.as_str());
                if !inflight_matches && !held_same_lease {
                    return Ok(self.stash_or_release_unmatched_grant(lease_id));
                }
                let accepted_lease_id = lease_id.clone();
                self.record_lease_acquired(resolved_tier, lease_id, view.now_ms);
                let mut intents = self.take_deferred_releases(Some(accepted_lease_id.as_str()));
                let desired = Self::desired_tier(view);
                let should_release = !self.projection_active(view)
                    || (resolved_tier == HW_TIER_INTERACTIVE && view.minigame_frame.is_none())
                    || (resolved_tier != desired
                        && view.minigame_frame.is_none()
                        && resolved_tier == HW_TIER_INTERACTIVE);
                if should_release || !self.projection_active(view) {
                    if let Some(release) = self.plan_lease_release() {
                        intents.push(release);
                    }
                    return Ok(intents);
                }
                if resolved_tier != desired {
                    intents.extend(self.sync(view, false)?);
                    return Ok(intents);
                }
                if resolved_tier == HW_TIER_AMBIENT {
                    self.last_ambient_draw_ms = view.now_ms;
                }
                self.push_current_frame(view, &mut intents)?;
                Ok(intents)
            }
            HwReply::LeaseAcquireFailed {
                requested_tier,
                generation,
            } => {
                let matched = self.inflight_matches(requested_tier, generation);
                self.record_lease_acquire_failed(requested_tier, generation, view.now_ms);
                if matched {
                    let keep = self.active_lease_id.clone();
                    Ok(self.take_deferred_releases(keep.as_deref()))
                } else {
                    Ok(Vec::new())
                }
            }
            HwReply::AssetUploadFailed { digest } => {
                self.rollback_asset_upload(&digest);
                Ok(Vec::new())
            }
            HwReply::DrawFailed { lease_id } => {
                if self.active_lease_id.as_deref() == Some(lease_id.as_str()) {
                    self.clear_lease();
                }
                Ok(Vec::new())
            }
        }
    }

    /// Releases any held lease on daemon shutdown.
    pub fn shutdown(&mut self) -> Vec<HwIntent> {
        let mut intents = self.take_deferred_releases(None);
        intents.extend(self.plan_lease_release());
        intents
    }

    /// Next hardware deadline in milliseconds from `view.now_ms`, or `None` when idle.
    #[must_use]
    pub fn next_deadline_ms(&self, view: &BuddyHwView<'_>) -> Option<u64> {
        if !self.projection_active(view) {
            return None;
        }
        let mut next: Option<u64> = None;
        let mut consider = |remain: u64| {
            let clamped = remain.max(1);
            next = Some(match next {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        if let Some(acquired_ms) = self.lease_acquired_mono_ms {
            if self.active_lease_id.is_some() {
                let elapsed = view.now_ms.saturating_sub(acquired_ms);
                consider(HW_LEASE_RENEW_AFTER_MS.saturating_sub(elapsed));
            }
        }
        if view.minigame_frame.is_none()
            && self.active_tier == Some(HW_TIER_AMBIENT)
            && ambient_animation_frames(view) > 1
        {
            let elapsed = view.now_ms.saturating_sub(self.last_ambient_draw_ms);
            consider(AMBIENT_ANIM_STEP_MS.saturating_sub(elapsed));
        }
        if let Some((_, _, sent_ms)) = self.lease_acquire_inflight {
            let elapsed = view.now_ms.saturating_sub(sent_ms);
            consider(HW_LEASE_INFLIGHT_TIMEOUT_MS.saturating_sub(elapsed));
        }
        if view.now_ms < self.lease_retry_after_ms {
            consider(self.lease_retry_after_ms.saturating_sub(view.now_ms));
        }
        next
    }

    fn push_current_frame(
        &mut self,
        view: &BuddyHwView<'_>,
        intents: &mut Vec<HwIntent>,
    ) -> Result<(), BuddyError> {
        if let Some(frame) = view.minigame_frame {
            let sprite_hash = self.plan_minigame_sprite_upload(view, frame, intents)?;
            if let Some(draw) =
                self.plan_interactive_draw_with_sprite(frame, sprite_hash.as_deref())?
            {
                intents.push(draw);
            }
            return Ok(());
        }
        self.push_ambient(view, intents)
    }

    fn push_ambient_upload_only(
        &mut self,
        view: &BuddyHwView<'_>,
        intents: &mut Vec<HwIntent>,
    ) -> Result<(), BuddyError> {
        let _ = self.prepare_ambient_sprite(view, intents)?;
        Ok(())
    }

    fn push_ambient(
        &mut self,
        view: &BuddyHwView<'_>,
        intents: &mut Vec<HwIntent>,
    ) -> Result<(), BuddyError> {
        let sprite = self.prepare_ambient_sprite(view, intents)?;
        if let Some(draw) = self.plan_ambient_draw(
            view.buddy_label,
            view.pose,
            view.biome_id,
            view.quip,
            view.stats,
            Some((sprite.digest.as_str(), sprite.bob)),
        )? {
            intents.push(draw);
        }
        Ok(())
    }

    fn prepare_ambient_sprite(
        &mut self,
        view: &BuddyHwView<'_>,
        intents: &mut Vec<HwIntent>,
    ) -> Result<PreparedSprite, BuddyError> {
        let palette = resolve_oled_biome_palette(view.biome_id);
        let sprite = self
            .extract_active_buddy_frame(
                view,
                view.pose,
                view.animation,
                self.ambient_frame_idx,
                palette.bg_rgb,
            )
            .unwrap_or_else(|| {
                let accent = rgb8_to_rgb565(
                    palette.accent_rgb.0,
                    palette.accent_rgb.1,
                    palette.accent_rgb.2,
                );
                ExtractedSpriteFrame {
                    width: 16,
                    height: 16,
                    pixels: vec![accent; 16 * 16],
                    bob: (0, 0),
                }
            });
        let digest = if let Some((digest, upload_opt)) =
            self.plan_asset_upload(sprite.width, sprite.height, &sprite.pixels)?
        {
            if let Some(upload) = upload_opt {
                intents.push(upload);
            }
            digest
        } else {
            compute_hw_asset_blake3(sprite.width, sprite.height, &sprite.pixels)
        };
        Ok(PreparedSprite {
            digest,
            bob: sprite.bob,
        })
    }

    fn plan_minigame_sprite_upload(
        &mut self,
        view: &BuddyHwView<'_>,
        frame: &MiniGameFrame,
        intents: &mut Vec<HwIntent>,
    ) -> Result<Option<String>, BuddyError> {
        if !self.projection_active(view) {
            return Ok(None);
        }
        let (pose, anim) = if frame.jumping || frame.game_over {
            ("alarmed", "alarmed")
        } else {
            ("working", "typing")
        };
        let frame_col = (frame.tick / 3) as u16;
        let Some(sprite) =
            self.extract_active_buddy_frame(view, pose, anim, frame_col, (16, 22, 34))
        else {
            return Ok(None);
        };
        let Some((digest, upload_opt)) =
            self.plan_asset_upload(sprite.width, sprite.height, &sprite.pixels)?
        else {
            return Ok(None);
        };
        if let Some(upload) = upload_opt {
            intents.push(upload);
        }
        Ok(Some(digest))
    }

    fn extract_active_buddy_frame(
        &mut self,
        view: &BuddyHwView<'_>,
        pose: &str,
        animation: &str,
        frame_col: u16,
        bg_rgb: (u8, u8, u8),
    ) -> Option<ExtractedSpriteFrame> {
        let buddy = view.snapshot.buddies.get(view.buddy_id)?;
        let dir_rel = view
            .snapshot
            .dir_to_pack
            .iter()
            .find_map(|(rel, (kind, id))| {
                (*kind == owo_packs::PackKind::Buddy && id == view.buddy_id).then_some(rel.as_str())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| format!("global/buddies/{}", view.buddy_id));
        let rel_asset = format!("{dir_rel}/{}", buddy.sprite.sheet_path);
        let digest = view
            .snapshot
            .assets
            .get(&rel_asset)
            .map(|e| e.blake3.clone())
            .unwrap_or_default();
        let anim_spec = buddy.sprite.animations.get(animation);
        let row = anim_spec.and_then(|a| u16::try_from(a.row).ok());
        let anim_frames = anim_spec
            .and_then(|a| u16::try_from(a.frames).ok())
            .unwrap_or(1)
            .max(1);
        self.ambient_frame_count = anim_frames;
        let col = frame_col % anim_frames;
        let bob_offset = anim_spec
            .and_then(|a| a.bob.as_ref())
            .filter(|b| !b.is_empty())
            .and_then(|b| b.get(usize::from(col) % b.len()))
            .map_or((0i16, 0i16), |offset| {
                let dx = i16::try_from(offset.dx.clamp(-8, 8)).unwrap_or(0);
                let dy = i16::try_from(offset.dy.clamp(-8, 8)).unwrap_or(0);
                (dx, dy)
            });
        let fw = u16::try_from(buddy.sprite.frame_w).unwrap_or(64).max(1);
        let fh = u16::try_from(buddy.sprite.frame_h).unwrap_or(64).max(1);
        let sheet_path = view
            .buddy_root
            .join(&dir_rel)
            .join(&buddy.sprite.sheet_path);
        let cache_key = if digest.is_empty() { rel_asset } else { digest };
        let cache_hit = self
            .cached_sheet
            .as_ref()
            .is_some_and(|c| c.buddy_id == view.buddy_id && c.sheet_blake3 == cache_key);
        if !cache_hit {
            let bytes = read_regular_file_nofollow(&sheet_path, 16 * 1024 * 1024)?;
            let decoded = decode_png_rgba8(&bytes).ok()?;
            self.cached_sheet = Some(CachedBuddySheet {
                buddy_id: view.buddy_id.to_owned(),
                sheet_blake3: cache_key,
                decoded,
            });
        }
        let cached = self.cached_sheet.as_ref()?;
        let (width, height, pixels) =
            extract_pose_frame_rgb565(&cached.decoded, pose, animation, row, col, (fw, fh), bg_rgb)
                .ok()?;
        Some(ExtractedSpriteFrame {
            width,
            height,
            pixels,
            bob: bob_offset,
        })
    }
}

struct PreparedSprite {
    digest: String,
    bob: (i16, i16),
}

fn ambient_animation_frames(view: &BuddyHwView<'_>) -> u16 {
    view.snapshot
        .buddies
        .get(view.buddy_id)
        .and_then(|buddy| buddy.sprite.animations.get(view.animation))
        .and_then(|anim| u16::try_from(anim.frames).ok())
        .unwrap_or(1)
        .max(1)
}

fn read_regular_file_nofollow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > u64::try_from(max_bytes).ok()? {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    let n = file
        .take(u64::try_from(max_bytes).ok()?.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    (n <= max_bytes).then_some(buf)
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
// Why: OLED heart painter takes geometry, fill state, and biome palette colors as separate draw inputs.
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
            b'O' => Some(if filled {
                outline_filled
            } else {
                outline_empty
            }),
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
        let HwIntent::Draw { commands: cmds, .. } = call else {
            return Err("expected HwIntent::Draw".into());
        };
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
        let HwIntent::Draw {
            commands: full_cmds,
            ..
        } = full_call
        else {
            return Err("expected full-hearts HwIntent::Draw".into());
        };
        assert!(
            full_cmds.len() <= 255,
            "OLED ambient frame command count {} exceeds wire byte cap",
            full_cmds.len()
        );
        // Conservative COBS wire estimate: each FillRect=11B, DrawRect=12B, BlitAsset=37B, Clear=3B, Present=1B, DrawText=8+len.
        let estimated_wire_bytes: usize = 2 + full_cmds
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

    fn empty_snapshot() -> PackIndexSnapshot {
        PackIndexSnapshot::default()
    }

    fn test_view<'a>(
        snapshot: &'a PackIndexSnapshot,
        habitat_active: bool,
        now_ms: u64,
        minigame_frame: Option<&'a MiniGameFrame>,
    ) -> BuddyHwView<'a> {
        BuddyHwView {
            habitat_active,
            minigame_frame,
            buddy_id: "pincer",
            buddy_label: "Pincer",
            pose: "working",
            animation: "typing",
            biome_id: "ancient-temple",
            quip: None,
            stats: TamagotchiStats::default(),
            buddy_root: Path::new("/tmp/owo-hw-push-test-root"),
            snapshot,
            owner_pid: 42,
            owner_pidversion: 1,
            now_ms,
        }
    }

    #[test]
    fn fsm_gates_uploads_and_draws_until_habitat_and_display_are_active(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        let view = test_view(&snapshot, false, 1_000, None);
        let idle = pusher.sync(&view, false)?;
        assert!(idle.is_empty());
        assert_eq!(pusher.status().upload_calls, 0);
        assert_eq!(pusher.status().draw_calls, 0);

        pusher.set_display_active(true);
        let display_only = pusher.sync(&view, false)?;
        assert!(display_only.is_empty());

        let habitat_view = test_view(&snapshot, true, 1_000, None);
        let acquire = pusher.sync(&habitat_view, false)?;
        assert!(
            acquire
                .iter()
                .any(|intent| matches!(intent, HwIntent::LeaseAcquire { tier: 1, .. })),
            "habitat+display must acquire Tier 1; got {acquire:?}"
        );
        assert!(
            acquire
                .iter()
                .all(|intent| !matches!(intent, HwIntent::Draw { .. })),
            "draws stay gated until the lease is confirmed"
        );
        Ok(())
    }

    #[test]
    fn stale_draw_failed_does_not_clobber_newer_tier1_lease(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let view = test_view(&snapshot, true, 5_000, None);
        pusher.record_lease_acquired(2, "lease_t2_old".to_owned(), 5_000);
        pusher.record_lease_acquired(1, "lease_t1_new".to_owned(), 5_100);
        let ignored = pusher.on_reply(
            HwReply::DrawFailed {
                lease_id: "lease_t2_old".to_owned(),
            },
            &view,
        )?;
        assert!(ignored.is_empty());
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_t1_new")
        );
        Ok(())
    }

    #[test]
    fn stale_or_rejected_lease_acquire_failed_keeps_unrelated_lease(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let view = test_view(&snapshot, true, 8_000, None);
        pusher.record_lease_acquired(1, "lease_t1_active".to_owned(), 8_000);
        let tier2 = pusher
            .plan_lease_acquire(2, 42, 1, 8_000)
            .ok_or("expected tier 2 acquire")?;
        let tier2_generation = tier2
            .lease_acquire_generation()
            .ok_or("expected tier 2 generation")?;
        let _ = pusher.on_reply(
            HwReply::LeaseAcquireFailed {
                requested_tier: 2,
                generation: tier2_generation,
            },
            &view,
        )?;
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_t1_active")
        );

        pusher.record_lease_acquired(2, "lease_t2_active".to_owned(), 8_100);
        let _ = pusher.on_reply(
            HwReply::LeaseAcquireFailed {
                requested_tier: 1,
                generation: 1,
            },
            &test_view(&snapshot, true, 8_100, None),
        )?;
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_t2_active")
        );
        Ok(())
    }

    #[test]
    fn stale_lease_acquired_does_not_clobber_newer_tier1_lease(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let view = test_view(&snapshot, true, 6_000, None);
        let _ = pusher.sync(&view, false)?;
        pusher.record_lease_acquired(1, "lease_t1_new".to_owned(), 6_000);
        let released = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 2,
                resolved_tier: 2,
                lease_id: "lease_t2_old".to_owned(),
                generation: 1,
            },
            &view,
        )?;
        assert!(matches!(
            released.as_slice(),
            [HwIntent::LeaseRelease { lease_id, .. }] if lease_id == "lease_t2_old"
        ));
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_t1_new")
        );
        Ok(())
    }

    fn lease_acquire_generation(intents: &[HwIntent]) -> Result<u64, Box<dyn std::error::Error>> {
        intents
            .iter()
            .find_map(HwIntent::lease_acquire_generation)
            .ok_or_else(|| "expected hw.lease_acquire generation".into())
    }

    #[test]
    fn stale_same_tier_lease_acquired_after_inflight_retry_keeps_newer_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 1_000, None), false)?;
        let stale_generation = lease_acquire_generation(&first)?;
        let retry = pusher.tick(&test_view(&snapshot, true, 3_100, None))?;
        let newer_generation = lease_acquire_generation(&retry)?;
        assert_ne!(stale_generation, newer_generation);

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_stale_A".to_owned(),
                generation: stale_generation,
            },
            &test_view(&snapshot, true, 3_150, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "stale distinct-id grant must wait for the current acquire reply; got {stale:?}"
        );
        assert!(pusher.status().active_lease_id.is_none());

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_newer_B".to_owned(),
                generation: newer_generation,
            },
            &test_view(&snapshot, true, 3_200, None),
        )?;
        assert!(
            released_lease_ids(&newer).contains(&"lease_stale_A"),
            "newer grant must release the stashed stale id; got {newer:?}"
        );
        assert!(
            !released_lease_ids(&newer).contains(&"lease_newer_B"),
            "newer same-tier grant must not be released; got {newer:?}"
        );
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_newer_B")
        );
        Ok(())
    }

    #[test]
    fn stale_same_tier_lease_acquired_after_display_recycle_keeps_newer_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 4_000, None), false)?;
        let stale_generation = lease_acquire_generation(&first)?;

        pusher.set_display_active(false);
        pusher.set_display_active(true);
        let recycled = pusher.sync(&test_view(&snapshot, true, 4_050, None), false)?;
        let newer_generation = lease_acquire_generation(&recycled)?;
        assert_ne!(stale_generation, newer_generation);

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_old_display".to_owned(),
                generation: stale_generation,
            },
            &test_view(&snapshot, true, 4_100, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "display-recycle stale grant must wait for the current acquire reply; got {stale:?}"
        );
        assert!(pusher.status().active_lease_id.is_none());

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_new_display".to_owned(),
                generation: newer_generation,
            },
            &test_view(&snapshot, true, 4_150, None),
        )?;
        assert!(
            released_lease_ids(&newer).contains(&"lease_old_display"),
            "display-recycle grant must release the stashed stale id; got {newer:?}"
        );
        assert!(
            !released_lease_ids(&newer).contains(&"lease_new_display"),
            "display-recycle grant must stay held; got {newer:?}"
        );
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_new_display")
        );
        Ok(())
    }

    #[test]
    fn stale_same_tier_lease_acquire_failed_keeps_held_lease_during_retry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        pusher.record_lease_acquired(1, "lease_held".to_owned(), 10_000);
        let renew = pusher.tick(&test_view(&snapshot, true, 30_000, None))?;
        let stale_generation = lease_acquire_generation(&renew)?;
        let retry = pusher.tick(&test_view(&snapshot, true, 32_100, None))?;
        let newer_generation = lease_acquire_generation(&retry)?;
        assert_ne!(stale_generation, newer_generation);

        let ignored = pusher.on_reply(
            HwReply::LeaseAcquireFailed {
                requested_tier: 1,
                generation: stale_generation,
            },
            &test_view(&snapshot, true, 32_150, None),
        )?;
        assert!(ignored.is_empty());
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_held")
        );

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_renew_newer".to_owned(),
                generation: newer_generation,
            },
            &test_view(&snapshot, true, 32_200, None),
        )?;
        assert!(
            newer
                .iter()
                .all(|intent| !matches!(intent, HwIntent::LeaseRelease { .. })),
            "newer renewal grant must not be released; got {newer:?}"
        );
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_renew_newer")
        );
        Ok(())
    }

    #[test]
    fn habitat_off_abandons_inflight_acquire_generation() -> Result<(), Box<dyn std::error::Error>>
    {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 7_000, None), false)?;
        let abandoned = lease_acquire_generation(&first)?;
        let _ = pusher.sync(&test_view(&snapshot, false, 7_050, None), false)?;
        let resumed = pusher.sync(&test_view(&snapshot, true, 7_100, None), false)?;
        let current = lease_acquire_generation(&resumed)?;
        assert_ne!(abandoned, current);

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_habitat_abandoned".to_owned(),
                generation: abandoned,
            },
            &test_view(&snapshot, true, 7_150, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "abandoned grant must wait while the resumed acquire is in flight; got {stale:?}"
        );
        assert!(pusher.status().active_lease_id.is_none());

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_habitat_current".to_owned(),
                generation: current,
            },
            &test_view(&snapshot, true, 7_200, None),
        )?;
        assert!(
            released_lease_ids(&newer).contains(&"lease_habitat_abandoned"),
            "resumed grant must release the abandoned id; got {newer:?}"
        );
        assert_eq!(
            pusher.status().active_lease_id.as_deref(),
            Some("lease_habitat_current")
        );
        Ok(())
    }

    fn released_lease_ids(intents: &[HwIntent]) -> Vec<&str> {
        intents
            .iter()
            .filter_map(|intent| match intent {
                HwIntent::LeaseRelease { lease_id, .. } => Some(lease_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn stale_same_tier_shared_lease_id_after_inflight_retry_does_not_release_live_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 1_000, None), false)?;
        let stale_generation = lease_acquire_generation(&first)?;
        let retry = pusher.tick(&test_view(&snapshot, true, 3_100, None))?;
        let newer_generation = lease_acquire_generation(&retry)?;
        assert_ne!(stale_generation, newer_generation);
        let shared = "lease_t1_000001";

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: stale_generation,
            },
            &test_view(&snapshot, true, 3_150, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "stale shared-id grant must not release the live broker lease; got {stale:?}"
        );

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: newer_generation,
            },
            &test_view(&snapshot, true, 3_200, None),
        )?;
        assert!(
            !released_lease_ids(&newer).contains(&shared),
            "newer shared-id grant must keep the live broker lease; got {newer:?}"
        );
        assert_eq!(pusher.status().active_lease_id.as_deref(), Some(shared));
        Ok(())
    }

    #[test]
    fn stale_same_tier_shared_lease_id_after_display_recycle_does_not_release_live_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 4_000, None), false)?;
        let stale_generation = lease_acquire_generation(&first)?;
        pusher.set_display_active(false);
        pusher.set_display_active(true);
        let recycled = pusher.sync(&test_view(&snapshot, true, 4_050, None), false)?;
        let newer_generation = lease_acquire_generation(&recycled)?;
        assert_ne!(stale_generation, newer_generation);
        let shared = "lease_t1_000001";

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: stale_generation,
            },
            &test_view(&snapshot, true, 4_100, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "display-recycle stale shared-id grant must not release; got {stale:?}"
        );

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: newer_generation,
            },
            &test_view(&snapshot, true, 4_150, None),
        )?;
        assert!(
            !released_lease_ids(&newer).contains(&shared),
            "display-recycle shared-id grant must stay held; got {newer:?}"
        );
        assert_eq!(pusher.status().active_lease_id.as_deref(), Some(shared));
        Ok(())
    }

    #[test]
    fn stale_same_tier_shared_lease_id_after_habitat_recycle_does_not_release_live_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let first = pusher.sync(&test_view(&snapshot, true, 7_000, None), false)?;
        let abandoned = lease_acquire_generation(&first)?;
        let _ = pusher.sync(&test_view(&snapshot, false, 7_050, None), false)?;
        let resumed = pusher.sync(&test_view(&snapshot, true, 7_100, None), false)?;
        let current = lease_acquire_generation(&resumed)?;
        assert_ne!(abandoned, current);
        let shared = "lease_t1_000001";

        let stale = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: abandoned,
            },
            &test_view(&snapshot, true, 7_150, None),
        )?;
        assert!(
            released_lease_ids(&stale).is_empty(),
            "habitat-recycle stale shared-id grant must not release; got {stale:?}"
        );

        let newer = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: shared.to_owned(),
                generation: current,
            },
            &test_view(&snapshot, true, 7_200, None),
        )?;
        assert!(
            !released_lease_ids(&newer).contains(&shared),
            "habitat-recycle shared-id grant must stay held; got {newer:?}"
        );
        assert_eq!(pusher.status().active_lease_id.as_deref(), Some(shared));
        Ok(())
    }

    #[test]
    fn inflight_lease_acquired_after_habitat_off_releases_immediately(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = empty_snapshot();
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        let active = test_view(&snapshot, true, 9_000, None);
        let acquire = pusher.sync(&active, false)?;
        let generation = lease_acquire_generation(&acquire)?;
        let inactive = test_view(&snapshot, false, 9_050, None);
        let _ = pusher.sync(&inactive, false)?;
        let released = pusher.on_reply(
            HwReply::LeaseAcquired {
                requested_tier: 1,
                resolved_tier: 1,
                lease_id: "lease_inflight_stale".to_owned(),
                generation,
            },
            &inactive,
        )?;
        assert!(matches!(
            released.as_slice(),
            [HwIntent::LeaseRelease { lease_id, .. }] if lease_id == "lease_inflight_stale"
        ));
        assert!(pusher.status().active_lease_id.is_none());
        Ok(())
    }

    fn pincer_snapshot() -> Result<PackIndexSnapshot, Box<dyn std::error::Error>> {
        let spec = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .ok_or("workspace root")?
            .join("spec/buddies/pincer/buddy.json");
        let buddy: owo_packs::BuddyPersonality =
            serde_json::from_str(&std::fs::read_to_string(spec)?)?;
        let mut snapshot = PackIndexSnapshot::default();
        snapshot.buddies.insert("pincer".to_owned(), buddy);
        snapshot.dir_to_pack.insert(
            "global/buddies/pincer".to_owned(),
            (owo_packs::PackKind::Buddy, "pincer".to_owned()),
        );
        Ok(snapshot)
    }

    #[test]
    fn next_deadline_uses_ambient_cadence_and_lease_renewal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = pincer_snapshot()?;
        let mut pusher = HwDisplayPusher::default();
        pusher.set_display_active(true);
        pusher.record_lease_acquired(1, "lease_t1_deadline".to_owned(), 10_000);
        pusher.last_ambient_draw_ms = 10_000;
        let view_now = test_view(&snapshot, true, 10_000, None);
        assert_eq!(pusher.next_deadline_ms(&view_now), Some(330));
        let view_later = test_view(&snapshot, true, 10_200, None);
        assert_eq!(pusher.next_deadline_ms(&view_later), Some(130));

        let mut static_buddy = snapshot.buddies.get("pincer").cloned().ok_or("pincer")?;
        if let Some(typing) = static_buddy.sprite.animations.get_mut("typing") {
            typing.frames = 1;
        }
        let mut static_snapshot = snapshot.clone();
        static_snapshot
            .buddies
            .insert("pincer".to_owned(), static_buddy);
        let static_view = test_view(&static_snapshot, true, 10_000, None);
        assert_eq!(pusher.next_deadline_ms(&static_view), Some(20_000));
        Ok(())
    }

    #[test]
    fn hw_intent_round_trips_to_service_call_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let acquire = HwIntent::LeaseAcquire {
            tier: 2,
            generation: 4,
            owner_id: HW_OWNER_ID.to_owned(),
            owner_pid: 7,
            pidversion: 1,
            ttl_ms: DEFAULT_HW_LEASE_TTL_MS,
            audio_policy: "allow".to_owned(),
        };
        let args = acquire.to_arguments()?;
        assert_eq!(args.get("tier").and_then(Value::as_u64), Some(2));
        assert!(
            args.get("generation").is_none(),
            "acquire generation must stay local and off the broker wire"
        );
        let draw = HwIntent::Draw {
            lease_id: "lease_draw".to_owned(),
            commands: vec![DrawCmd::Present],
        };
        let draw_args = draw.to_arguments()?;
        assert_eq!(
            draw_args.get("lease_id").and_then(Value::as_str),
            Some("lease_draw")
        );
        Ok(())
    }

    #[test]
    fn fsm_fuzz_stale_replies_never_clobber_newer_lease() -> Result<(), Box<dyn std::error::Error>>
    {
        let snapshot = empty_snapshot();
        let mut rng = 0xC0FFEE_u64;
        let mut next = || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            rng
        };
        for case in 0..128u64 {
            let mut pusher = HwDisplayPusher::default();
            pusher.set_display_active(true);
            let mut now = 1_000 + case;
            let view = test_view(&snapshot, true, now, None);
            let _ = pusher.sync(&view, false)?;
            pusher.record_lease_acquired(2, format!("lease_t2_{case}"), now);
            now = now.saturating_add(10);
            pusher.record_lease_acquired(1, format!("lease_t1_{case}"), now);
            let held = format!("lease_t1_{case}");
            for _ in 0..8 {
                let view = test_view(&snapshot, true, now, None);
                match next() % 5 {
                    0 => {
                        let _ = pusher.on_reply(
                            HwReply::DrawFailed {
                                lease_id: format!("lease_t2_{case}"),
                            },
                            &view,
                        )?;
                    }
                    1 => {
                        let _ = pusher.on_reply(
                            HwReply::LeaseAcquireFailed {
                                requested_tier: 2,
                                generation: 1,
                            },
                            &view,
                        )?;
                    }
                    2 => {
                        let _ = pusher.tick(&view)?;
                    }
                    3 => {
                        let _ = pusher.sync(&view, false)?;
                    }
                    _ => {
                        now = now.saturating_add(next() % 400);
                    }
                }
                assert_eq!(
                    pusher.status().active_lease_id.as_deref(),
                    Some(held.as_str()),
                    "stale replies must keep the newer Tier 1 lease in case {case}"
                );
            }
        }
        Ok(())
    }
}
