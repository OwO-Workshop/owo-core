//! Hardware OLED display push planner (`hw.lease_acquire`, `hw.lease_release`,
//! `hw.asset_upload`, `hw.draw`) strictly gated on `hw.display_active == true`.
//!
//! When `hw.display_active == false`, this module performs `0` asset hashes/uploads and emits
//! `0` hardware RPC calls (`0%` HW CPU).

use std::collections::BTreeSet;

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::care::TamagotchiStats;
use crate::error::BuddyError;
use crate::hash::{blake3_hex, rgb8_to_rgb565};
use crate::minigame::MiniGameFrame;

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
    uploaded_asset_hashes: BTreeSet<String>,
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
        }
    }

    /// Records the confirmed `lease_id` returned by `hw.lease_acquire`.
    pub fn record_lease_acquired(&mut self, tier: u8, lease_id: String, now_mono_ms: u64) {
        self.active_tier = Some(tier);
        self.active_lease_id = Some(lease_id);
        self.lease_acquired_mono_ms = Some(now_mono_ms);
    }

    /// Clears the cached lease (called when `hw.draw` or `hw.lease_acquire` fails with `ResErr`).
    pub fn clear_lease(&mut self) {
        self.active_tier = None;
        self.active_lease_id = None;
        self.lease_acquired_mono_ms = None;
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
        quip: Option<&str>,
        stats: TamagotchiStats,
        badge_asset_blake3: Option<&str>,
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

        let bg = rgb8_to_rgb565(18, 22, 32);
        let accent = rgb8_to_rgb565(255, 106, 92);
        let text = rgb8_to_rgb565(241, 245, 249);
        let dim = rgb8_to_rgb565(148, 163, 184);

        let mut commands = Vec::with_capacity(6);
        commands.push(DrawCmd::Clear { color_rgb565: bg });
        if let Some(hash) = badge_asset_blake3 {
            commands.push(DrawCmd::BlitAsset {
                asset_blake3: hash.to_owned(),
                x: 24,
                y: 24,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            });
        }
        commands.push(DrawCmd::DrawText {
            x: 84,
            y: 30,
            text: format!(
                "{} [{}]",
                sanitize_oled_text(buddy_label, 20),
                sanitize_oled_text(pose, 16)
            ),
            color_rgb565: accent,
            scale: Some(2),
        });
        if let Some(line) = quip {
            commands.push(DrawCmd::DrawText {
                x: 24,
                y: 120,
                text: sanitize_oled_text(line, 40),
                color_rgb565: text,
                scale: Some(1),
            });
        }
        commands.push(DrawCmd::DrawText {
            x: 24,
            y: 390,
            text: format!(
                "HAPPY {}  ENERGY {}  XP {}",
                stats.happiness, stats.energy, stats.focus_xp
            ),
            color_rgb565: dim,
            scale: Some(1),
        });
        commands.push(DrawCmd::Present);

        self.build_draw_call(lease_id, &commands).map(Some)
    }

    /// Plans a Tier 2 `interactive` `hw.draw` call for an active mini-game frame, strictly gated
    /// on `hw.display_active == true` and an active confirmed Tier 2 lease.
    pub fn plan_interactive_draw(
        &mut self,
        frame: &MiniGameFrame,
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
        let cmds = frame.to_hw_draw_cmds();
        self.build_draw_call(lease_id, &cmds).map(Some)
    }

    fn build_draw_call(
        &mut self,
        lease_id: String,
        commands: &[DrawCmd],
    ) -> Result<OutboundHwCall, BuddyError> {
        for cmd in commands {
            cmd.validate()?;
        }
        self.draw_calls = self.draw_calls.saturating_add(1);
        let mut args = Map::new();
        args.insert("lease_id".into(), Value::String(lease_id));
        args.insert(
            "commands".into(),
            serde_json::to_value(commands)
                .map_err(|err| BuddyError::json("serialize hw.draw commands", err))?,
        );
        Ok(OutboundHwCall {
            service_id: HW_SERVICE_ID.to_owned(),
            action: "draw".to_owned(),
            arguments: args,
            asset_digest: None,
        })
    }
}

fn sanitize_oled_text(input: &str, max_chars: usize) -> String {
    input
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .take(max_chars)
        .collect()
}
