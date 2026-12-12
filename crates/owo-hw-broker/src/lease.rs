//! 4-tier priority surface lease stack (`3 overlay > 2 interactive > 1 ambient > 0 fallback`),
//! per-tier shadow buffers for 0-RTT resume, `CLOCK_UPTIME_RAW` TTL enforcement, and macOS
//! `kqueue` `EVFILT_PROC` `NOTE_EXIT` owner monitoring stamped with `(owner_pid, pidversion)`.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use owo_ctl::{DrawCmd, set_fd_cloexec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cobs::PsramAssetCache;
use crate::error::HwError;
use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH, Rgb565Framebuffer};

/// Maximum renewable TTL permitted for Tier 3 (`overlay`) leases (`60 s`, `CHARTER.md` §6).
pub const MAX_OVERLAY_TTL_MS: u64 = 60_000;

/// Maximum renewable TTL permitted for Tiers `0..=2` leases (`1 h`).
pub const MAX_LEASE_TTL_MS: u64 = 3_600_000;

/// Generic 4-tier priority surface lease level (`3 > 2 > 1 > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum LeaseTier {
    Fallback = 0,
    Ambient = 1,
    Interactive = 2,
    Overlay = 3,
}

impl LeaseTier {
    /// Converts a raw numeric tier (`0..=3`) into a [`LeaseTier`].
    pub fn from_u8(raw: u8) -> Result<Self, HwError> {
        match raw {
            0 => Ok(Self::Fallback),
            1 => Ok(Self::Ambient),
            2 => Ok(Self::Interactive),
            3 => Ok(Self::Overlay),
            other => Err(HwError::InvalidParams(format!(
                "lease tier {other} outside 0..=3"
            ))),
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::Ambient => "ambient",
            Self::Interactive => "interactive",
            Self::Overlay => "overlay",
        }
    }
}

/// Audio policy attached to a surface lease (only Tier 3 `overlay` may request `Mute`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioPolicy {
    #[default]
    Allow,
    Mute,
}

/// Kernel-verified `(owner_pid, pidversion)` identity defeating PID reuse on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LeaseOwnerIdentity {
    pub pid: i32,
    pub pidversion: i32,
}

impl LeaseOwnerIdentity {
    #[must_use]
    pub const fn new(pid: i32, pidversion: i32) -> Self {
        Self { pid, pidversion }
    }
}

/// Request parameters for acquiring or renewing a priority surface lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAcquireParams {
    pub tier: u8,
    pub owner_id: String,
    pub owner_pid: i32,
    #[serde(default)]
    pub pidversion: i32,
    pub ttl_ms: u64,
    #[serde(default)]
    pub audio_policy: AudioPolicy,
}

/// Active surface lease record held in one slot of the 4-tier priority stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceLease {
    pub lease_id: String,
    pub tier: u8,
    pub tier_name: String,
    pub owner_id: String,
    pub owner: LeaseOwnerIdentity,
    pub ttl_ms: u64,
    pub acquired_at_ms: u64,
    pub expires_at_ms: u64,
    pub audio_policy: AudioPolicy,
}

/// Result of a lease acquire, release, expiry, or process-exit sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseTransition {
    pub active_tier_changed: bool,
    pub new_active_tier: Option<LeaseTier>,
    pub shadow_resumed: bool,
    pub resume_cmds: Vec<DrawCmd>,
    pub released_lease_ids: Vec<String>,
}

/// Generic `hw.display_active` state payload published to `owod` `StateTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayActiveState {
    pub active: bool,
    pub active_tier: Option<u8>,
    pub active_tier_name: Option<String>,
    pub active_lease_id: Option<String>,
    pub active_owner_id: Option<String>,
    pub audio_muted: bool,
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub shadow_resumes: u64,
}

impl DisplayActiveState {
    /// Serializes this snapshot into a JSON object map suitable for `state.publish`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, HwError> {
        let val = serde_json::to_value(self).map_err(|err| {
            HwError::InvalidParams(format!("serialize hw.display_active: {err}"))
        })?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(HwError::InvalidParams(
                "hw.display_active did not serialize to object".into(),
            )),
        }
    }
}

/// Real macOS `kqueue` `EVFILT_PROC` (`NOTE_EXIT`) watcher with `pidversion` stamped in `udata`.
#[derive(Debug)]
pub struct LeaseProcWatcher {
    #[cfg(target_os = "macos")]
    kq_fd: OwnedFd,
    watched: HashSet<LeaseOwnerIdentity>,
    live_os_watch: bool,
}

impl LeaseProcWatcher {
    /// Creates a real OS `kqueue` `EVFILT_PROC` watcher (`FD_CLOEXEC`).
    pub fn new(live_os_watch: bool) -> Result<Self, HwError> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `kqueue()` takes no arguments and returns a fresh fd or `-1`.
            let raw = unsafe { libc::kqueue() };
            if raw < 0 {
                return Err(HwError::Io(io::Error::last_os_error()));
            }
            // SAFETY: `raw >= 0` is newly allocated and owned solely by `OwnedFd`.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            set_fd_cloexec(kq_fd.as_raw_fd())?;
            Ok(Self {
                kq_fd,
                watched: HashSet::new(),
                live_os_watch,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                watched: HashSet::new(),
                live_os_watch,
            })
        }
    }

    /// Registers `EVFILT_PROC` `NOTE_EXIT` for `owner`. Returns `Ok(false)` when `ESRCH`
    /// indicates the process already exited before registration.
    pub fn watch(&mut self, owner: LeaseOwnerIdentity) -> Result<bool, HwError> {
        if owner.pid <= 0 {
            return Err(HwError::InvalidParams(format!(
                "owner_pid must be >= 1, got {}",
                owner.pid
            )));
        }
        if !self.live_os_watch {
            self.watched.insert(owner);
            return Ok(true);
        }

        #[cfg(target_os = "macos")]
        {
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = owner.pid as libc::uintptr_t;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT;
            change.fflags = libc::NOTE_EXIT;
            // Opaque integer cookie storing `pidversion` (never dereferenced).
            change.udata = (owner.pidversion as u32 as usize) as *mut libc::c_void;

            let changes = [change];
            let mut empty_out: [libc::kevent; 0] = [];
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `changes` has len 1, `empty_out` has len 0, `zero_ts` is stack-allocated.
            let rc = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    changes.as_ptr(),
                    1,
                    empty_out.as_mut_ptr(),
                    0,
                    &zero_ts,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(false);
                }
                return Err(HwError::Io(err));
            }
            self.watched.insert(owner);
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.watched.insert(owner);
            Ok(true)
        }
    }

    /// Unwatches `owner` when no remaining leases belong to it.
    pub fn unwatch(&mut self, owner: LeaseOwnerIdentity) {
        self.watched.remove(&owner);
        #[cfg(target_os = "macos")]
        if self.live_os_watch
            && owner.pid > 0
            && !self.watched.iter().any(|w| w.pid == owner.pid)
        {
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = owner.pid as libc::uintptr_t;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_DELETE;
            let changes = [change];
            let mut empty_out: [libc::kevent; 0] = [];
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: Deleting an already-fired oneshot filter returns ENOENT (ignored).
            let _ = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    changes.as_ptr(),
                    1,
                    empty_out.as_mut_ptr(),
                    0,
                    &zero_ts,
                )
            };
        }
    }

    /// Polls `kqueue` for exited watched owners up to `timeout`.
    pub fn poll_exited(&mut self, timeout: Duration) -> Result<Vec<LeaseOwnerIdentity>, HwError> {
        if !self.live_os_watch {
            return Ok(Vec::new());
        }
        #[cfg(target_os = "macos")]
        {
            let empty_in: [libc::kevent; 0] = [];
            let zero_ev: libc::kevent = unsafe { std::mem::zeroed() };
            let mut events = [zero_ev; 32];
            let clamped_secs = timeout.as_secs().min(libc::time_t::MAX as u64) as libc::time_t;
            let ts = libc::timespec {
                tv_sec: clamped_secs,
                tv_nsec: i64::from(timeout.subsec_nanos()) as libc::c_long,
            };
            loop {
                // SAFETY: `empty_in` has len 0, `events` has len 32, `ts` is valid.
                let rc = unsafe {
                    libc::kevent(
                        self.kq_fd.as_raw_fd(),
                        empty_in.as_ptr(),
                        0,
                        events.as_mut_ptr(),
                        events.len() as libc::c_int,
                        &ts,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(HwError::Io(err));
                }
                let mut exited = Vec::new();
                let count = (rc as usize).min(events.len());
                for ev in &events[..count] {
                    if ev.filter == libc::EVFILT_PROC && (ev.fflags & libc::NOTE_EXIT) != 0 {
                        if let Ok(pid) = i32::try_from(ev.ident) {
                            let pidversion = (ev.udata as usize as u32) as i32;
                            let owner = LeaseOwnerIdentity::new(pid, pidversion);
                            if self.watched.remove(&owner) {
                                exited.push(owner);
                            }
                        }
                    }
                }
                return Ok(exited);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = timeout;
            Ok(Vec::new())
        }
    }
}

#[derive(Debug, Clone)]
struct TierSlot {
    lease: SurfaceLease,
    shadow_fb: Rgb565Framebuffer,
    shadow_cmds: Vec<DrawCmd>,
    has_drawn: bool,
}

/// Authoritative 4-tier priority surface lease stack with per-tier shadow buffers for 0-RTT
/// resume, `CLOCK_UPTIME_RAW` TTL enforcement, and `EVFILT_PROC` owner tracking.
#[derive(Debug)]
pub struct SurfaceLeaseStack {
    slots: [Option<TierSlot>; 4],
    live_fb: Rgb565Framebuffer,
    proc_watcher: LeaseProcWatcher,
    next_lease_seq: u64,
    frame_seq: u64,
    shadow_resumes: u64,
}

impl SurfaceLeaseStack {
    /// Creates an empty 4-tier lease stack. Set `live_os_watch = true` in production daemons
    /// (and real-PID `EVFILT_PROC` integration tests) or `false` for pure synthetic-PID unit tests.
    pub fn new(live_os_watch: bool) -> Result<Self, HwError> {
        Ok(Self {
            slots: [None, None, None, None],
            live_fb: Rgb565Framebuffer::default(),
            proc_watcher: LeaseProcWatcher::new(live_os_watch)?,
            next_lease_seq: 1,
            frame_seq: 0,
            shadow_resumes: 0,
        })
    }

    /// Returns the currently visible framebuffer (`600x450` RGB565).
    #[must_use]
    pub const fn live_framebuffer(&self) -> &Rgb565Framebuffer {
        &self.live_fb
    }

    /// Mutable access to the live framebuffer (e.g., burn-in shift updates).
    pub fn live_framebuffer_mut(&mut self) -> &mut Rgb565Framebuffer {
        &mut self.live_fb
    }

    /// Returns the highest currently active tier, if any.
    #[must_use]
    pub fn active_tier(&self) -> Option<LeaseTier> {
        for raw in (0..4u8).rev() {
            if self.slots[usize::from(raw)].is_some() {
                return LeaseTier::from_u8(raw).ok();
            }
        }
        None
    }

    /// Returns the currently active (highest-priority) lease, if any.
    #[must_use]
    pub fn active_lease(&self) -> Option<&SurfaceLease> {
        self.active_tier()
            .and_then(|t| self.slots[t.index()].as_ref())
            .map(|slot| &slot.lease)
    }

    /// Returns all currently held leases ordered from highest tier (`3`) to lowest (`0`).
    #[must_use]
    pub fn list_leases(&self) -> Vec<SurfaceLease> {
        let mut out = Vec::new();
        for raw in (0..4u8).rev() {
            if let Some(slot) = &self.slots[usize::from(raw)] {
                out.push(slot.lease.clone());
            }
        }
        out
    }

    /// Returns whether fail-closed audio mute is currently requested by an active Tier 3 overlay.
    #[must_use]
    pub fn audio_muted(&self) -> bool {
        self.slots[LeaseTier::Overlay.index()]
            .as_ref()
            .is_some_and(|s| s.lease.audio_policy == AudioPolicy::Mute)
    }

    #[must_use]
    pub const fn shadow_resumes(&self) -> u64 {
        self.shadow_resumes
    }

    #[must_use]
    pub const fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// Builds the generic `hw.display_active` state projection published to `owod` `StateTable`.
    #[must_use]
    pub fn display_active_state(&self) -> DisplayActiveState {
        let active_lease = self.active_lease();
        DisplayActiveState {
            active: active_lease.is_some(),
            active_tier: active_lease.map(|l| l.tier),
            active_tier_name: active_lease.map(|l| l.tier_name.clone()),
            active_lease_id: active_lease.map(|l| l.lease_id.clone()),
            active_owner_id: active_lease.map(|l| l.owner_id.clone()),
            audio_muted: self.audio_muted(),
            width: DISPLAY_WIDTH,
            height: DISPLAY_HEIGHT,
            frame_seq: self.frame_seq,
            shadow_resumes: self.shadow_resumes,
        }
    }

    /// Acquires or renews a lease at `params.tier` using monotonic `now_mono_ms`.
    pub fn acquire(
        &mut self,
        params: &LeaseAcquireParams,
        now_mono_ms: u64,
    ) -> Result<(SurfaceLease, LeaseTransition), HwError> {
        let tier = LeaseTier::from_u8(params.tier)?;
        validate_owner_id(&params.owner_id)?;
        if params.owner_pid <= 0 {
            return Err(HwError::InvalidParams(format!(
                "owner_pid must be >= 1, got {}",
                params.owner_pid
            )));
        }
        if params.ttl_ms == 0 {
            return Err(HwError::InvalidParams("lease ttl_ms must be >= 1".into()));
        }
        if tier == LeaseTier::Overlay && params.ttl_ms > MAX_OVERLAY_TTL_MS {
            return Err(HwError::InvalidParams(format!(
                "tier 3 (overlay) ttl_ms {} exceeds hard ceiling {MAX_OVERLAY_TTL_MS}",
                params.ttl_ms
            )));
        }
        if params.ttl_ms > MAX_LEASE_TTL_MS {
            return Err(HwError::InvalidParams(format!(
                "lease ttl_ms {} exceeds maximum {MAX_LEASE_TTL_MS}",
                params.ttl_ms
            )));
        }
        if tier != LeaseTier::Overlay && params.audio_policy == AudioPolicy::Mute {
            return Err(HwError::InvalidParams(
                "audio_policy 'mute' is only permitted on tier 3 (overlay) leases".into(),
            ));
        }

        // First expire any stale leases so a dead TTL never blocks a new acquisition.
        let _ = self.sweep_expired(now_mono_ms);

        let owner = LeaseOwnerIdentity::new(params.owner_pid, params.pidversion);
        let prev_active = self.active_tier();

        // Check same-tier slot conflict / renewal.
        if let Some(existing) = self.slots[tier.index()].as_mut() {
            if existing.lease.owner == owner && existing.lease.owner_id == params.owner_id {
                existing.lease.ttl_ms = params.ttl_ms;
                existing.lease.expires_at_ms = now_mono_ms.saturating_add(params.ttl_ms);
                existing.lease.audio_policy = params.audio_policy;
                let renewed = existing.lease.clone();
                return Ok((
                    renewed,
                    LeaseTransition {
                        active_tier_changed: false,
                        new_active_tier: self.active_tier(),
                        shadow_resumed: false,
                        resume_cmds: Vec::new(),
                        released_lease_ids: Vec::new(),
                    },
                ));
            }
            return Err(HwError::Conflict(format!(
                "tier {} ({}) is already leased by '{}' (pid={})",
                tier.as_u8(),
                tier.as_str(),
                existing.lease.owner_id,
                existing.lease.owner.pid
            )));
        }

        // Register `EVFILT_PROC` watch BEFORE inserting; if kernel reports `ESRCH`, fail closed.
        let alive = self.proc_watcher.watch(owner)?;
        if !alive {
            return Err(HwError::InvalidParams(format!(
                "lease owner pid {} already exited (ESRCH)",
                owner.pid
            )));
        }

        let seq = self.next_lease_seq;
        self.next_lease_seq = self.next_lease_seq.saturating_add(1);
        let lease = SurfaceLease {
            lease_id: format!("lease_t{}_{seq:06}", tier.as_u8()),
            tier: tier.as_u8(),
            tier_name: tier.as_str().to_owned(),
            owner_id: params.owner_id.clone(),
            owner,
            ttl_ms: params.ttl_ms,
            acquired_at_ms: now_mono_ms,
            expires_at_ms: now_mono_ms.saturating_add(params.ttl_ms),
            audio_policy: params.audio_policy,
        };

        self.slots[tier.index()] = Some(TierSlot {
            lease: lease.clone(),
            shadow_fb: Rgb565Framebuffer::default(),
            shadow_cmds: Vec::new(),
            has_drawn: false,
        });

        let new_active = self.active_tier();
        let active_tier_changed = new_active != prev_active;
        if active_tier_changed && new_active == Some(tier) {
            self.live_fb = Rgb565Framebuffer::default();
            self.frame_seq = self.frame_seq.saturating_add(1);
        }

        Ok((
            lease,
            LeaseTransition {
                active_tier_changed,
                new_active_tier: new_active,
                shadow_resumed: false,
                resume_cmds: Vec::new(),
                released_lease_ids: Vec::new(),
            },
        ))
    }

    /// Applies `cmds` to the shadow buffer owned by `lease_id`. If that lease is currently the
    /// highest active tier, immediately mirrors the rendered frame to `live_fb` and returns
    /// `Ok(true)` (`visible == true`); otherwise updates only the tier's shadow buffer and returns
    /// `Ok(false)`.
    pub fn apply_draw(
        &mut self,
        lease_id: &str,
        cmds: &[DrawCmd],
        assets: &PsramAssetCache,
        now_mono_ms: u64,
    ) -> Result<bool, HwError> {
        let _ = self.sweep_expired(now_mono_ms);
        let target_tier = self.find_lease_tier(lease_id).ok_or_else(|| {
            HwError::NotFound(format!("unknown or expired lease_id '{lease_id}'"))
        })?;
        let active = self.active_tier();

        let slot = self.slots[target_tier.index()]
            .as_mut()
            .ok_or_else(|| HwError::NotFound(format!("lease '{lease_id}' no longer active")))?;

        let _ = slot.shadow_fb.apply_cmds(cmds, assets)?;
        slot.shadow_cmds = cmds.to_vec();
        slot.has_drawn = true;

        let visible = active == Some(target_tier);
        if visible {
            self.live_fb = slot.shadow_fb.clone();
            self.frame_seq = self.frame_seq.saturating_add(1);
        }
        Ok(visible)
    }

    /// Releases a held lease by `lease_id` (optionally verifying `owner_id`) and triggers 0-RTT
    /// shadow-buffer resume if the active tier stepped down to a lower held lease.
    pub fn release(
        &mut self,
        lease_id: &str,
        owner_id: Option<&str>,
    ) -> Result<LeaseTransition, HwError> {
        let tier = self
            .find_lease_tier(lease_id)
            .ok_or_else(|| HwError::NotFound(format!("unknown lease_id '{lease_id}'")))?;
        if let Some(expected_owner) = owner_id {
            if let Some(slot) = &self.slots[tier.index()] {
                if slot.lease.owner_id != expected_owner {
                    return Err(HwError::Forbidden(format!(
                        "lease '{lease_id}' is owned by '{}', not '{expected_owner}'",
                        slot.lease.owner_id
                    )));
                }
            }
        }

        let prev_active = self.active_tier();
        let removed = self.slots[tier.index()].take();
        let mut released_ids = Vec::new();
        if let Some(slot) = removed {
            released_ids.push(slot.lease.lease_id);
            self.maybe_unwatch_owner(slot.lease.owner);
        }
        Ok(self.finalize_transition(prev_active, released_ids))
    }

    /// Sweeps all leases whose `CLOCK_UPTIME_RAW` `expires_at_ms <= now_mono_ms`.
    pub fn sweep_expired(&mut self, now_mono_ms: u64) -> LeaseTransition {
        let prev_active = self.active_tier();
        let mut released_ids = Vec::new();
        let mut released_owners = Vec::new();

        for slot_opt in &mut self.slots {
            if let Some(slot) = slot_opt {
                if now_mono_ms >= slot.lease.expires_at_ms {
                    released_ids.push(slot.lease.lease_id.clone());
                    released_owners.push(slot.lease.owner);
                    *slot_opt = None;
                }
            }
        }
        for owner in released_owners {
            self.maybe_unwatch_owner(owner);
        }
        self.finalize_transition(prev_active, released_ids)
    }

    /// Polls macOS `kqueue` `EVFILT_PROC` for exited lease owners and releases their leases.
    pub fn poll_exited_owners(&mut self, timeout: Duration) -> Result<LeaseTransition, HwError> {
        let exited = self.proc_watcher.poll_exited(timeout)?;
        if exited.is_empty() {
            return Ok(LeaseTransition {
                active_tier_changed: false,
                new_active_tier: self.active_tier(),
                shadow_resumed: false,
                resume_cmds: Vec::new(),
                released_lease_ids: Vec::new(),
            });
        }
        let mut combined_released = Vec::new();
        let prev_active = self.active_tier();
        for owner in exited {
            for slot_opt in &mut self.slots {
                if let Some(slot) = slot_opt {
                    if slot.lease.owner == owner {
                        combined_released.push(slot.lease.lease_id.clone());
                        *slot_opt = None;
                    }
                }
            }
            self.proc_watcher.unwatch(owner);
        }
        Ok(self.finalize_transition(prev_active, combined_released))
    }

    /// Releases every lease matching exact `(owner.pid, owner.pidversion)` (PID-reuse safe).
    pub fn handle_owner_exit(&mut self, owner: LeaseOwnerIdentity) -> LeaseTransition {
        let prev_active = self.active_tier();
        let mut released_ids = Vec::new();
        for slot_opt in &mut self.slots {
            if let Some(slot) = slot_opt {
                if slot.lease.owner == owner {
                    released_ids.push(slot.lease.lease_id.clone());
                    *slot_opt = None;
                }
            }
        }
        if !released_ids.is_empty() {
            self.maybe_unwatch_owner(owner);
        }
        self.finalize_transition(prev_active, released_ids)
    }

    fn find_lease_tier(&self, lease_id: &str) -> Option<LeaseTier> {
        for raw in 0..4u8 {
            if let Some(slot) = &self.slots[usize::from(raw)] {
                if slot.lease.lease_id == lease_id {
                    return LeaseTier::from_u8(raw).ok();
                }
            }
        }
        None
    }

    fn maybe_unwatch_owner(&mut self, owner: LeaseOwnerIdentity) {
        let still_held = self
            .slots
            .iter()
            .flatten()
            .any(|slot| slot.lease.owner == owner);
        if !still_held {
            self.proc_watcher.unwatch(owner);
        }
    }

    fn finalize_transition(
        &mut self,
        prev_active: Option<LeaseTier>,
        released_lease_ids: Vec<String>,
    ) -> LeaseTransition {
        let new_active = self.active_tier();
        let active_tier_changed = new_active != prev_active;
        if !active_tier_changed {
            return LeaseTransition {
                active_tier_changed: false,
                new_active_tier: new_active,
                shadow_resumed: false,
                resume_cmds: Vec::new(),
                released_lease_ids,
            };
        }

        match new_active {
            Some(tier) => {
                if let Some(slot) = &self.slots[tier.index()] {
                    // 0-RTT shadow-buffer resume of the lower priority tier!
                    self.live_fb = slot.shadow_fb.clone();
                    self.frame_seq = self.frame_seq.saturating_add(1);
                    let shadow_resumed = slot.has_drawn;
                    if shadow_resumed {
                        self.shadow_resumes = self.shadow_resumes.saturating_add(1);
                    }
                    let resume_cmds = slot.shadow_cmds.clone();
                    return LeaseTransition {
                        active_tier_changed: true,
                        new_active_tier: Some(tier),
                        shadow_resumed,
                        resume_cmds,
                        released_lease_ids,
                    };
                }
            }
            None => {
                self.live_fb = Rgb565Framebuffer::default();
                self.frame_seq = self.frame_seq.saturating_add(1);
            }
        }

        LeaseTransition {
            active_tier_changed: true,
            new_active_tier: new_active,
            shadow_resumed: false,
            resume_cmds: Vec::new(),
            released_lease_ids,
        }
    }
}

fn validate_owner_id(owner_id: &str) -> Result<(), HwError> {
    if owner_id.is_empty() || owner_id.len() > 64 {
        return Err(HwError::InvalidParams(format!(
            "owner_id length {} outside 1..=64",
            owner_id.len()
        )));
    }
    if owner_id.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(HwError::InvalidParams(
            "owner_id contains control characters".into(),
        ));
    }
    Ok(())
}
