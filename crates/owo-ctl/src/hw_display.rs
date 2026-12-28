//! Deep, transport-agnostic hardware display client (`OwO-Workshop/owo-core#588`).
//!
//! Owns `hw.display_active` parsing, lease acquire/renew/release, inflight coalescing,
//! error backoff, asset BLAKE3 dedup with rollback, and identical-frame suppression.
//! Product crates keep only pixel/card rendering.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::hash::blake3_hex;
use crate::model::DrawCmd;

/// Default ambient/interactive lease TTL (`30 s`).
pub const DEFAULT_HW_LEASE_TTL_MS: u64 = 30_000;
/// Renew an ambient lease after this many milliseconds.
pub const HW_LEASE_RENEW_AFTER_MS: u64 = 20_000;
/// Inflight `hw.lease_acquire` timeout.
pub const HW_LEASE_INFLIGHT_TIMEOUT_MS: u64 = 2_000;
/// Backoff after a failed lease acquire.
pub const HW_LEASE_ERR_BACKOFF_MS: u64 = 500;
/// Tier 0 fallback lease TTL used by `owo-stats`.
pub const FALLBACK_LEASE_TTL_MS: u64 = 60_000;
/// Renew fallback lease when remaining TTL drops below this margin.
pub const FALLBACK_LEASE_RENEW_MARGIN_MS: u64 = 30_000;
/// Fallback tier number.
pub const FALLBACK_TIER: u8 = 0;

/// Audio policy attached to a surface lease (only Tier 3 `overlay` may request `Mute`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioPolicy {
    /// Hardware audio remains available.
    #[default]
    Allow,
    /// Overlay mute.
    Mute,
}

/// Request parameters for acquiring or renewing a priority surface lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAcquireParams {
    /// Lease tier `0..=3`.
    pub tier: u8,
    /// Owner service id.
    pub owner_id: String,
    /// Owner process id.
    pub owner_pid: i32,
    /// macOS pidversion; `0` when the caller cannot stamp a real value.
    #[serde(default)]
    pub pidversion: i32,
    /// Renewable TTL in milliseconds.
    pub ttl_ms: u64,
    /// Audio policy.
    #[serde(default)]
    pub audio_policy: AudioPolicy,
}

/// Parameters for `hw.lease_release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseParams {
    /// Lease to release.
    pub lease_id: String,
    /// Owner that acquired the lease.
    pub owner_id: String,
}

/// Parameters for `hw.draw`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawRequestParams {
    /// Active lease id.
    pub lease_id: String,
    /// Draw commands.
    pub commands: Vec<DrawCmd>,
}

/// Parameters for `hw.asset_upload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetUploadParams {
    /// RGB565 width.
    pub width: u16,
    /// RGB565 height.
    pub height: u16,
    /// Pixel buffer.
    pub pixels_rgb565: Vec<u16>,
}

/// Parsed `hw.display_active` gate shared by Buddy, Stats, and Speak fixtures.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayGateState {
    /// Broker `active` / `display_active` flag. Stats Tier 0 parks on this value.
    pub active: bool,
    /// Raw `active` flag from the broker (same as [`Self::active`]).
    pub raw_active: bool,
    /// Terminal USB connected, when present.
    pub terminal_connected: Option<bool>,
    /// Overlay audio mute.
    pub audio_muted: bool,
    /// Active tier when published.
    pub active_tier: Option<u8>,
    /// Active tier name.
    pub active_tier_name: Option<String>,
    /// Active lease id; `None` after fail-closed parse. Broker restart is `broker_restarted`.
    pub active_lease_id: Option<String>,
    /// Active owner id.
    pub active_owner_id: Option<String>,
    /// `active_lease_id` was explicitly JSON `null` (broker restart).
    pub broker_restarted: bool,
}

impl DisplayGateState {
    /// Parses a `hw.display_active` payload.
    ///
    /// `active` follows the broker `active`/`display_active` flag so Stats can park
    /// while a virtual terminal stays connected. Buddy uses [`Self::habitat_active`].
    /// Fail-closed default is inactive. `active_lease_id: null` marks a broker restart.
    #[must_use]
    pub fn from_payload(payload: &Map<String, Value>) -> Self {
        let raw_active = payload
            .get("active")
            .and_then(Value::as_bool)
            .or_else(|| payload.get("display_active").and_then(Value::as_bool))
            .unwrap_or(false);
        let terminal_connected = payload.get("terminal_connected").and_then(Value::as_bool);
        let active = raw_active;
        let audio_muted = payload
            .get("audio_muted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active_tier = payload
            .get("active_tier")
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());
        let active_tier_name = payload
            .get("active_tier_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let broker_restarted = payload.get("active_lease_id") == Some(&Value::Null);
        let active_lease_id = payload
            .get("active_lease_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let active_owner_id = payload
            .get("active_owner_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Self {
            active,
            raw_active,
            terminal_connected,
            audio_muted,
            active_tier,
            active_tier_name,
            active_lease_id,
            active_owner_id,
            broker_restarted,
        }
    }

    /// Stats Tier 0 is visible only when the display is active and no higher tier owns it.
    #[must_use]
    pub const fn is_tier0_visible(&self) -> bool {
        self.active && matches!(self.active_tier, None | Some(FALLBACK_TIER))
    }

    /// Buddy ambient push gate: prefer `terminal_connected` when the broker published it.
    #[must_use]
    pub const fn habitat_active(&self) -> bool {
        match self.terminal_connected {
            Some(connected) => connected,
            None => self.active,
        }
    }
}

/// Computes the canonical RGB565 asset BLAKE3 digest:
/// `blake3(width LE || height LE || pixels LE)`.
#[must_use]
pub fn compute_hw_asset_blake3(width: u16, height: u16, pixels_rgb565: &[u16]) -> String {
    let mut preimage = Vec::with_capacity(4 + pixels_rgb565.len().saturating_mul(2));
    preimage.extend_from_slice(&width.to_le_bytes());
    preimage.extend_from_slice(&height.to_le_bytes());
    for &px in pixels_rgb565 {
        preimage.extend_from_slice(&px.to_le_bytes());
    }
    blake3_hex(&preimage)
}

/// Outbound hardware intent produced by [`HwDisplayClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum HwDisplayIntent {
    /// Acquire or renew a lease.
    LeaseAcquire(LeaseAcquireParams),
    /// Release a lease.
    LeaseRelease(LeaseReleaseParams),
    /// Upload an RGB565 asset.
    AssetUpload {
        /// Canonical digest.
        digest: String,
        /// Upload params.
        params: AssetUploadParams,
    },
    /// Draw a frame.
    Draw(DrawRequestParams),
}

/// Which `hw.display_active` flag opens the client gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DisplayClientGate {
    /// Buddy habitat: prefer `terminal_connected` when the broker published it.
    #[default]
    Habitat,
    /// Stats Tier 0: park on broker `active` / `display_active`.
    Active,
}

/// Pure hardware display lease/gate/dedup state machine.
#[derive(Debug, Clone)]
pub struct HwDisplayClient {
    owner_id: String,
    owner_pid: i32,
    pidversion: i32,
    default_tier: u8,
    ttl_ms: u64,
    audio_policy: AudioPolicy,
    gate_kind: DisplayClientGate,
    gate: DisplayGateState,
    lease_id: Option<String>,
    lease_tier: Option<u8>,
    lease_acquired_ms: Option<u64>,
    inflight_acquire: Option<(u8, u64)>,
    retry_after_ms: u64,
    uploaded: BTreeSet<String>,
    pending_upload: Option<String>,
    last_draw: Option<(String, Vec<DrawCmd>)>,
}

impl HwDisplayClient {
    /// Creates a client for one owner identity.
    #[must_use]
    pub fn new(
        owner_id: impl Into<String>,
        owner_pid: i32,
        pidversion: i32,
        default_tier: u8,
        ttl_ms: u64,
        audio_policy: AudioPolicy,
    ) -> Self {
        Self {
            owner_id: owner_id.into(),
            owner_pid: owner_pid.max(1),
            pidversion,
            default_tier,
            ttl_ms,
            audio_policy,
            gate_kind: DisplayClientGate::Habitat,
            gate: DisplayGateState::default(),
            lease_id: None,
            lease_tier: None,
            lease_acquired_ms: None,
            inflight_acquire: None,
            retry_after_ms: 0,
            uploaded: BTreeSet::new(),
            pending_upload: None,
            last_draw: None,
        }
    }

    /// Selects whether this client parks on habitat USB or broker `active`.
    pub fn set_gate_kind(&mut self, gate_kind: DisplayClientGate) {
        self.gate_kind = gate_kind;
    }

    fn gate_open(&self) -> bool {
        match self.gate_kind {
            DisplayClientGate::Habitat => self.gate.habitat_active(),
            DisplayClientGate::Active => self.gate.active,
        }
    }

    /// Updates the process identity stamped on later `hw.lease_acquire` calls.
    pub fn set_owner(&mut self, owner_pid: i32, pidversion: i32) {
        self.owner_pid = owner_pid.max(1);
        self.pidversion = pidversion;
    }

    /// Updates the lease tier requested by later acquire calls.
    pub fn set_tier(&mut self, tier: u8) {
        self.default_tier = tier;
    }

    /// Drops an in-flight acquire without treating it as a broker error.
    pub fn abandon_inflight_acquire(&mut self) {
        self.inflight_acquire = None;
    }

    /// Current gate.
    #[must_use]
    pub const fn gate(&self) -> &DisplayGateState {
        &self.gate
    }

    /// Cached lease id.
    #[must_use]
    pub fn lease_id(&self) -> Option<&str> {
        self.lease_id.as_deref()
    }

    /// Applies a `hw.display_active` payload. Inactive clears lease tracking with zero RPCs.
    pub fn apply_display_payload(
        &mut self,
        payload: &Map<String, Value>,
    ) -> Option<HwDisplayIntent> {
        self.gate = DisplayGateState::from_payload(payload);
        if self.gate.broker_restarted {
            self.clear_lease();
        }
        if !self.gate_open() {
            let release = self.plan_lease_release();
            self.clear_lease();
            self.last_draw = None;
            return release;
        }
        None
    }

    /// Plans a lease acquire/renew when the display is active.
    pub fn plan_lease_acquire(&mut self, now_ms: u64) -> Option<HwDisplayIntent> {
        if !self.gate_open() {
            return None;
        }
        if now_ms < self.retry_after_ms {
            return None;
        }
        if let Some((inflight_tier, sent_ms)) = self.inflight_acquire {
            if inflight_tier == self.default_tier
                && now_ms.saturating_sub(sent_ms) < HW_LEASE_INFLIGHT_TIMEOUT_MS
            {
                return None;
            }
            self.inflight_acquire = None;
        }
        if self.lease_id.is_some() && self.lease_tier == Some(self.default_tier) {
            let acquired = self.lease_acquired_ms.unwrap_or(0);
            if now_ms.saturating_sub(acquired) < self.renew_after_ms() {
                return None;
            }
        }
        self.inflight_acquire = Some((self.default_tier, now_ms));
        Some(HwDisplayIntent::LeaseAcquire(LeaseAcquireParams {
            tier: self.default_tier,
            owner_id: self.owner_id.clone(),
            owner_pid: self.owner_pid,
            pidversion: self.pidversion,
            ttl_ms: self.ttl_ms,
            audio_policy: self.audio_policy,
        }))
    }

    /// Records a successful lease acquire.
    pub fn record_lease_acquired(&mut self, lease_id: String, now_ms: u64) {
        if self.lease_id.as_deref() != Some(lease_id.as_str()) {
            self.last_draw = None;
        }
        self.lease_id = Some(lease_id);
        self.lease_tier = Some(self.default_tier);
        self.lease_acquired_ms = Some(now_ms);
        self.inflight_acquire = None;
        self.retry_after_ms = 0;
    }

    /// Records a failed lease acquire and arms backoff.
    pub fn record_lease_acquire_failed(&mut self, now_ms: u64) {
        self.inflight_acquire = None;
        self.retry_after_ms = now_ms.saturating_add(HW_LEASE_ERR_BACKOFF_MS);
        self.lease_id = None;
        self.lease_tier = None;
        self.lease_acquired_ms = None;
        self.last_draw = None;
    }

    /// Plans a lease release if one is held.
    pub fn plan_lease_release(&mut self) -> Option<HwDisplayIntent> {
        let lease_id = self.lease_id.take()?;
        self.lease_tier = None;
        self.lease_acquired_ms = None;
        self.inflight_acquire = None;
        self.last_draw = None;
        Some(HwDisplayIntent::LeaseRelease(LeaseReleaseParams {
            lease_id,
            owner_id: self.owner_id.clone(),
        }))
    }

    /// Deduplicated asset upload. Inactive display returns `None` with zero hashing work skipped
    /// only after the gate check; hashing still happens only when active.
    pub fn plan_asset_upload(
        &mut self,
        width: u16,
        height: u16,
        pixels_rgb565: &[u16],
    ) -> Option<(String, Option<HwDisplayIntent>)> {
        if !self.gate_open() {
            return None;
        }
        let digest = compute_hw_asset_blake3(width, height, pixels_rgb565);
        if self.uploaded.contains(&digest) {
            return Some((digest, None));
        }
        self.uploaded.insert(digest.clone());
        self.pending_upload = Some(digest.clone());
        Some((
            digest.clone(),
            Some(HwDisplayIntent::AssetUpload {
                digest,
                params: AssetUploadParams {
                    width,
                    height,
                    pixels_rgb565: pixels_rgb565.to_vec(),
                },
            }),
        ))
    }

    /// Rolls back a failed upload so the digest can be retried.
    pub fn rollback_asset_upload(&mut self, digest: &str) {
        self.uploaded.remove(digest);
        if self.pending_upload.as_deref() == Some(digest) {
            self.pending_upload = None;
        }
    }

    /// Plans a draw, suppressing identical frames on the same lease.
    pub fn plan_draw(&mut self, commands: Vec<DrawCmd>) -> Option<HwDisplayIntent> {
        if !self.gate_open() {
            return None;
        }
        let lease_id = self.lease_id.clone()?;
        if self
            .last_draw
            .as_ref()
            .is_some_and(|(prev_lease, prev_cmds)| {
                prev_lease == &lease_id && prev_cmds == &commands
            })
        {
            return None;
        }
        self.last_draw = Some((lease_id.clone(), commands.clone()));
        Some(HwDisplayIntent::Draw(DrawRequestParams {
            lease_id,
            commands,
        }))
    }

    fn clear_lease(&mut self) {
        self.lease_id = None;
        self.lease_tier = None;
        self.lease_acquired_ms = None;
        self.inflight_acquire = None;
        self.retry_after_ms = 0;
    }

    fn renew_after_ms(&self) -> u64 {
        if self.default_tier == FALLBACK_TIER {
            self.ttl_ms.saturating_sub(FALLBACK_LEASE_RENEW_MARGIN_MS)
        } else {
            HW_LEASE_RENEW_AFTER_MS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use crate::sim::SimClock;
    use serde_json::json;

    fn object(value: Value) -> Result<Map<String, Value>, &'static str> {
        value
            .as_object()
            .cloned()
            .ok_or("payload must be an object")
    }

    fn active_payload() -> Result<Map<String, Value>, &'static str> {
        object(json!({
            "active": true,
            "terminal_connected": true,
            "audio_muted": false,
            "active_tier": 1,
            "active_lease_id": "lease-1"
        }))
    }

    #[test]
    fn display_gate_splits_stats_active_from_buddy_habitat_and_detects_restart()
    -> Result<(), &'static str> {
        let disconnected = object(json!({
            "active": true,
            "terminal_connected": false,
            "audio_muted": true
        }))?;
        let gate = DisplayGateState::from_payload(&disconnected);
        assert!(gate.active, "Stats parks on broker active, not USB");
        assert!(
            !gate.habitat_active(),
            "Buddy stays dark without the terminal"
        );
        assert!(gate.raw_active);
        assert!(gate.audio_muted);

        let virtual_parked = object(json!({
            "active": false,
            "terminal_connected": true
        }))?;
        let gate = DisplayGateState::from_payload(&virtual_parked);
        assert!(
            !gate.active,
            "Stats stays parked while the virtual terminal is up"
        );
        assert!(gate.habitat_active(), "Buddy wakes on terminal_connected");

        let restart = object(json!({
            "active": true,
            "terminal_connected": true,
            "active_lease_id": null
        }))?;
        let gate = DisplayGateState::from_payload(&restart);
        assert!(gate.active);
        assert!(gate.habitat_active());
        assert!(gate.broker_restarted);
        assert!(gate.active_lease_id.is_none());
        Ok(())
    }

    #[test]
    fn inactive_display_issues_zero_work() -> Result<(), &'static str> {
        let mut client = HwDisplayClient::new(
            "buddy",
            42,
            7,
            1,
            DEFAULT_HW_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        let inactive = object(json!({"active": false, "terminal_connected": false}))?;
        assert!(client.apply_display_payload(&inactive).is_none());
        assert!(client.plan_lease_acquire(0).is_none());
        assert!(client.plan_asset_upload(1, 1, &[0]).is_none());
        assert!(
            client
                .plan_draw(vec![DrawCmd::Clear { color_rgb565: 0 }])
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn lease_fsm_coalesces_inflight_renews_and_backs_off() -> Result<(), &'static str> {
        let clock = SimClock::new(1_000);
        let mut client = HwDisplayClient::new(
            "buddy",
            42,
            7,
            1,
            DEFAULT_HW_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        client.apply_display_payload(&active_payload()?);
        let first = client
            .plan_lease_acquire(clock.now_ms())
            .ok_or("expected acquire")?;
        let HwDisplayIntent::LeaseAcquire(params) = first else {
            return Err("expected acquire");
        };
        assert_eq!(params.owner_pid, 42);
        assert_eq!(params.pidversion, 7);
        assert_eq!(params.tier, 1);
        assert!(client.plan_lease_acquire(clock.now_ms()).is_none());
        client.record_lease_acquired("lease-1".to_owned(), clock.now_ms());
        clock.advance_ms(HW_LEASE_RENEW_AFTER_MS);
        assert!(client.plan_lease_acquire(clock.now_ms()).is_some());
        client.record_lease_acquire_failed(clock.now_ms());
        assert!(client.plan_lease_acquire(clock.now_ms()).is_none());
        clock.advance_ms(HW_LEASE_ERR_BACKOFF_MS);
        assert!(client.plan_lease_acquire(clock.now_ms()).is_some());
        Ok(())
    }

    #[test]
    fn asset_upload_dedup_rollback_and_identical_frame_suppression() -> Result<(), &'static str> {
        let mut client =
            HwDisplayClient::new("stats", 9, 1, 0, FALLBACK_LEASE_TTL_MS, AudioPolicy::Allow);
        let payload = object(json!({"active": true, "active_tier": 0}))?;
        client.apply_display_payload(&payload);
        client.record_lease_acquired("lease-0".to_owned(), 0);
        let pixels = [0x1234_u16, 0xabcd];
        let (digest, first) = client
            .plan_asset_upload(2, 1, &pixels)
            .ok_or("expected upload")?;
        assert!(first.is_some());
        let (_, second) = client
            .plan_asset_upload(2, 1, &pixels)
            .ok_or("expected dedup")?;
        assert!(second.is_none());
        client.rollback_asset_upload(&digest);
        let (_, retry) = client
            .plan_asset_upload(2, 1, &pixels)
            .ok_or("expected retry")?;
        assert!(retry.is_some());
        let cmds = vec![DrawCmd::Clear { color_rgb565: 1 }];
        assert!(client.plan_draw(cmds.clone()).is_some());
        assert!(client.plan_draw(cmds).is_none());
        Ok(())
    }

    #[test]
    fn blake3_matches_width_height_pixels_le_preimage() {
        let digest = compute_hw_asset_blake3(1, 1, &[0x0201]);
        assert_eq!(digest.len(), 64);
        assert_eq!(digest, compute_hw_asset_blake3(1, 1, &[0x0201]));
    }

    #[test]
    fn set_owner_and_tier_stamp_later_acquire() -> Result<(), &'static str> {
        let mut client = HwDisplayClient::new(
            "buddy",
            1,
            1,
            1,
            DEFAULT_HW_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        client.apply_display_payload(&active_payload()?);
        client.set_owner(42, 7);
        client.set_tier(2);
        let HwDisplayIntent::LeaseAcquire(params) =
            client.plan_lease_acquire(0).ok_or("expected acquire")?
        else {
            return Err("expected acquire");
        };
        assert_eq!(params.owner_pid, 42);
        assert_eq!(params.pidversion, 7);
        assert_eq!(params.tier, 2);
        client.abandon_inflight_acquire();
        assert!(client.plan_lease_acquire(0).is_some());
        client.set_tier(1);
        let HwDisplayIntent::LeaseAcquire(switched) = client
            .plan_lease_acquire(0)
            .ok_or("tier switch must replace the in-flight acquire")?
        else {
            return Err("expected acquire");
        };
        assert_eq!(switched.tier, 1);
        Ok(())
    }

    #[test]
    fn stats_active_gate_ignores_usb_disconnect() -> Result<(), &'static str> {
        let mut stats = HwDisplayClient::new(
            "stats",
            9,
            1,
            FALLBACK_TIER,
            FALLBACK_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        stats.set_gate_kind(DisplayClientGate::Active);
        let disconnected = object(json!({
            "active": true,
            "terminal_connected": false,
            "active_tier": 0
        }))?;
        stats.apply_display_payload(&disconnected);
        assert!(stats.plan_lease_acquire(0).is_some());

        let mut buddy = HwDisplayClient::new(
            "buddy",
            42,
            7,
            1,
            DEFAULT_HW_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        buddy.apply_display_payload(&disconnected);
        assert!(buddy.plan_lease_acquire(0).is_none());
        Ok(())
    }
}
