//! Pure, `Clone`-clean, deterministic in-process ledger for contested session CWD and
//! telemetry precedence with atomic lifecycle operations (`OwO-Workshop/owo-core#526`).
//!
//! Owns ONLY contested domain precedence truth (unifying the 5 CWD maps, 2 telemetry maps,
//! and precedence fields previously scattered across `BoringShell` and `MuxRuntime`).
//! Single-owner bridge, cache, and VT terminal maps stay outside [`SessionLedger`].
//!
//! Invariants:
//! - Zero filesystem/network I/O, zero mutexes, zero wall-clock calls (`now_ms: u64` injected).
//! - Zero `unwrap` / `expect` / `panic!` in production code.
//! - Fail-closed validation on `session_id`, CWD paths, and `SessionTelemetry`.
//! - Bounded untracked/orphan cardinality cap ([`MAX_UNTRACKED_SESSIONS`]).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use owo_ctl::agent_profile::{
    canonical_profile_id, normalize_agent_slug, profile_by_id, OscProgramStatusState,
    SessionTelemetry, SessionTelemetryError, TelemetrySource, MAX_TELEMETRY_SHORT_FIELD_BYTES,
};

use crate::clock::is_within_window;
use crate::left_rail::SessionStatus;
use crate::live_data::is_placeholder_cwd;
use crate::shell::{explicit_status_to_session_status, SessionVtTelemetry};

/// Maximum number of untracked/orphan sessions allowed in [`SessionLedger`] at once so
/// unbounded session churn cannot leak memory (`#480`, `#526`).
pub const MAX_UNTRACKED_SESSIONS: usize = 128;

/// Layer-A VT footer/OSC `ctx_pct` freshness window in milliseconds (`#400`).
pub const LAYER_A_CTX_TTL_MS: u64 = 15_000;

/// Maximum UTF-8 byte length accepted for a session CWD path or workspace URI.
pub const MAX_CWD_BYTES: usize = 4_096;

#[must_use]
const fn is_control_or_bidi_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

#[must_use]
fn contains_control_or_bidi(raw: &str) -> bool {
    raw.chars().any(is_control_or_bidi_char)
}

/// Fail-closed `session_id` trust-boundary validator.
///
/// Rejects empty strings, leading/trailing whitespace, lengths exceeding
/// [`MAX_TELEMETRY_SHORT_FIELD_BYTES`], and any ASCII/Unicode control or bidi override character.
#[must_use]
pub fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.trim() == session_id
        && session_id.len() <= MAX_TELEMETRY_SHORT_FIELD_BYTES
        && !contains_control_or_bidi(session_id)
}

/// Returns `true` when `path` is a logical workspace URI (such as `local:scratch`) rather than
/// an absolute filesystem path (`#453`).
#[must_use]
pub fn is_workspace_uri(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|raw| raw.contains(':') && !raw.starts_with('/'))
}

/// Pure, zero-I/O lexical path equality (ignores trailing slashes and `.` segments, while
/// preserving logical workspace URIs verbatim).
#[must_use]
pub fn lexical_paths_equal(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if is_workspace_uri(a) || is_workspace_uri(b) {
        return false;
    }
    let mut ia = a
        .components()
        .filter(|c| !matches!(c, Component::CurDir));
    let mut ib = b
        .components()
        .filter(|c| !matches!(c, Component::CurDir));
    ia.by_ref().eq(ib.by_ref())
}

#[must_use]
fn is_valid_cwd_path(path: &Path, allow_workspace_uri: bool) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if raw.is_empty() || raw.len() > MAX_CWD_BYTES || contains_control_or_bidi(raw) {
        return false;
    }
    if is_workspace_uri(path) {
        return allow_workspace_uri && !raw.trim().is_empty() && raw.trim() == raw;
    }
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

/// Authoritative provenance of a session's resolved working directory.
///
/// Precedence (highest to lowest):
/// `LocalOsc7` > `ExplicitPtydBaseline` (until a real `cd` diverges from baseline) > `LiveProbe` >
/// `PtydReported` > `Seeded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CwdSource {
    /// Initial/persisted fallback CWD before live runtime signals arrive.
    Seeded,
    /// Last raw CWD reported by `owo-ptyd` (`session_list` / `session_create`).
    PtydReported,
    /// Live OS process CWD (`PROC_PIDVNODEPATHINFO` / `LiveDataPoller`).
    LiveProbe,
    /// Authoritative `ptyd` CWD (e.g. CLI/MCP `ptyd.session_set_cwd`, cold-start divergent
    /// `ptyd` CWD, or `ptyd` OSC 7) protected by a `child_pid` baseline until a real `cd`.
    ExplicitPtydBaseline,
    /// Authoritative local terminal `OSC 7` notification; persists across `cd /` until respawn.
    LocalOsc7,
}

/// Outcome of applying a CWD signal to [`SessionLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CwdUpdate {
    /// Input was rejected (invalid ID/path, untracked cap, remote/offline, or lower precedence).
    Ignored,
    /// Input was accepted and matched the already-effective CWD.
    Unchanged,
    /// Effective CWD changed; `should_sync_ptyd` indicates whether to emit `ptyd.session_set_cwd`.
    Changed { cwd: PathBuf, should_sync_ptyd: bool },
}

/// Input snapshot for reconciling one `owo-ptyd` `session_list` CWD record against [`CwdSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtydCwdSync<'a> {
    pub raw_ptyd_cwd: Option<&'a Path>,
    pub child_pid: Option<u32>,
    pub live: bool,
    pub is_local_connected: bool,
    pub probed_cwd: Option<&'a Path>,
}

/// Contested per-session CWD precedence state unifying `session_cwds`, `live_probed_cwds`,
/// `osc7_cwds`, `ptyd_reported_cwds`, and `explicit_ptyd_cwd_baselines`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CwdSlot {
    effective: Option<PathBuf>,
    source: Option<CwdSource>,
    ptyd_reported: Option<PathBuf>,
    live_probed: Option<PathBuf>,
    /// True only when `live_probed` came from a live descendant/poller probe rather than a
    /// `reconcile_ptyd_session_cwd` `raw == probed` `child_pid` echo, preventing a subsequent
    /// real `cd` from being misclassified as an authoritative `ptyd` divergence.
    live_probed_from_live_update: bool,
    explicit_ptyd_baseline: Option<PathBuf>,
    child_pid: Option<u32>,
}

impl CwdSlot {
    #[must_use]
    const fn is_empty(&self) -> bool {
        self.effective.is_none()
            && self.source.is_none()
            && self.ptyd_reported.is_none()
            && self.live_probed.is_none()
            && self.explicit_ptyd_baseline.is_none()
            && self.child_pid.is_none()
    }

    /// Returns the resolved effective CWD for this session, if known.
    #[must_use]
    pub fn effective(&self) -> Option<&Path> {
        self.effective.as_deref()
    }

    /// Returns the authoritative provenance of [`Self::effective`].
    #[must_use]
    pub const fn source(&self) -> Option<CwdSource> {
        self.source
    }

    /// Returns `true` while local terminal `OSC 7` owns this session's CWD.
    #[must_use]
    pub const fn is_osc7_owned(&self) -> bool {
        matches!(self.source, Some(CwdSource::LocalOsc7))
    }

    /// Returns the cached live-probed OS CWD (`PROC_PIDVNODEPATHINFO`), if any.
    #[must_use]
    pub fn live_probed(&self) -> Option<&Path> {
        self.live_probed.as_deref()
    }

    /// Returns the `child_pid` probe baseline suppressing stale echoes over an explicit `ptyd` CWD.
    #[must_use]
    pub fn explicit_ptyd_baseline(&self) -> Option<&Path> {
        self.explicit_ptyd_baseline.as_deref()
    }

    fn has_workspace_uri(&self) -> bool {
        self.effective.as_deref().is_some_and(is_workspace_uri)
            || self.ptyd_reported.as_deref().is_some_and(is_workspace_uri)
    }

    /// Clears stale OSC 7 ownership, probe caches, and baselines when a PTY respawns or exits,
    /// preserving the invariant `effective.is_some() == source.is_some()`.
    fn reset_tracking_for_respawn(&mut self, same_dir: &impl Fn(&Path, &Path) -> bool) {
        if matches!(
            self.source,
            Some(CwdSource::LocalOsc7 | CwdSource::LiveProbe | CwdSource::ExplicitPtydBaseline)
        ) {
            self.source = self.effective.as_ref().map(|eff| {
                if self
                    .ptyd_reported
                    .as_deref()
                    .is_some_and(|p| same_dir(p, eff))
                {
                    CwdSource::PtydReported
                } else {
                    CwdSource::Seeded
                }
            });
        }
        self.live_probed = None;
        self.live_probed_from_live_update = false;
        self.explicit_ptyd_baseline = None;
    }
}

/// Rejection reason for fail-closed explicit telemetry writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelemetryRejectReason {
    InvalidSessionId,
    UntrackedCapacityExceeded,
    InvalidTelemetry(SessionTelemetryError),
}

impl fmt::Display for TelemetryRejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSessionId => write!(f, "invalid session_id"),
            Self::UntrackedCapacityExceeded => {
                write!(
                    f,
                    "untracked session capacity limit ({MAX_UNTRACKED_SESSIONS}) exceeded"
                )
            }
            Self::InvalidTelemetry(err) => write!(f, "invalid telemetry: {err}"),
        }
    }
}

impl std::error::Error for TelemetryRejectReason {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidTelemetry(err) => Some(err),
            Self::InvalidSessionId | Self::UntrackedCapacityExceeded => None,
        }
    }
}

/// Outcome of reconciling an incremental `ptyd.usage` summary against [`TelemetrySlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplicitUsageOutcome {
    /// Fresh usage projection applied (`changed == true` when stored state changed).
    Applied { changed: bool },
    /// Packet had an older/equal non-zero `updated_unix_ms` and was ignored without side effects.
    IgnoredStale,
}

/// Input snapshot for reconciling a Layer B (`LiveDataPoller`) telemetry tick against
/// [`TelemetrySlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerBProbe<'a> {
    pub current_agent_slug: &'a str,
    pub probed_agent_profile: &'a str,
    pub probed_ctx_pct: Option<u8>,
    pub now_ms: u64,
}

/// Resolution outcome of a Layer B (`LiveDataPoller`) probe against [`TelemetrySlot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerBOutcome {
    /// Rejected due to invalid `session_id` or untracked cardinality cap.
    Rejected,
    /// Explicit telemetry (`ptyd.telemetry` / `ptyd.usage`) owns this session; probe ignored.
    IgnoredExplicitActive,
    /// Layer B probe reconciled against Layer-A TTL and custom-agent non-downgrade rules.
    Applied {
        effective_agent: String,
        agent_changed: bool,
        effective_ctx_pct: Option<u8>,
        ctx_changed: bool,
    },
}

/// Contested per-session telemetry precedence state unifying `session_telemetry`,
/// `session_vt_telemetry`, and precedence fields from `session_activity`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TelemetrySlot {
    explicit: Option<SessionTelemetry>,
    /// True when the active explicit snapshot set `ctx_pct: null`, preventing stale `tokens`
    /// counters or Layer A/B fallbacks from resurrecting a cleared context percentage (`#480`).
    explicit_ctx_cleared: bool,
    vt: Option<SessionVtTelemetry>,
    fallback_ctx_pct: Option<u8>,
    layer_a_ctx_ms: Option<u64>,
    explicit_vt_status: Option<OscProgramStatusState>,
    needs_attention: bool,
    last_emitted_status: Option<SessionStatus>,
}

impl TelemetrySlot {
    #[must_use]
    const fn is_empty(&self) -> bool {
        self.explicit.is_none()
            && !self.explicit_ctx_cleared
            && self.vt.is_none()
            && self.fallback_ctx_pct.is_none()
            && self.layer_a_ctx_ms.is_none()
            && self.explicit_vt_status.is_none()
            && !self.needs_attention
            && self.last_emitted_status.is_none()
    }

    /// Returns active explicit [`SessionTelemetry`], if present.
    ///
    /// Prefer [`Self::effective_ctx_pct`] (or [`SessionLedger::effective_ctx_pct`]) for reading
    /// context usage; `explicit_ctx_null` also strips `context_used`/`context_window` so direct
    /// reads never resurrect a cleared `ctx_pct`.
    #[must_use]
    pub const fn explicit(&self) -> Option<&SessionTelemetry> {
        self.explicit.as_ref()
    }

    /// Returns `true` while explicit telemetry owns this session.
    #[must_use]
    pub const fn has_explicit(&self) -> bool {
        self.explicit.is_some()
    }

    /// Returns `true` when the active explicit telemetry record explicitly cleared `ctx_pct`.
    #[must_use]
    pub const fn is_explicit_ctx_cleared(&self) -> bool {
        self.explicit.is_some() && self.explicit_ctx_cleared
    }

    /// Returns orthogonal in-band VT OSC metadata (`OSC 7501`/`9;4`/`7577`), if present.
    #[must_use]
    pub const fn vt(&self) -> Option<&SessionVtTelemetry> {
        self.vt.as_ref()
    }

    /// Returns the resolved context-window percentage respecting explicit ownership and
    /// `ctx_pct: null` non-resurrection.
    #[must_use]
    pub fn effective_ctx_pct(&self) -> Option<u8> {
        if let Some(ref explicit) = self.explicit {
            if self.explicit_ctx_cleared {
                None
            } else {
                explicit.effective_ctx_pct()
            }
        } else {
            self.fallback_ctx_pct
        }
    }

    /// Returns `true` when a Layer-A VT CTX reading is within [`LAYER_A_CTX_TTL_MS`] of `now_ms`.
    #[must_use]
    pub const fn is_layer_a_ctx_fresh(&self, now_ms: u64) -> bool {
        match self.layer_a_ctx_ms {
            Some(ts) => is_within_window(ts, now_ms, LAYER_A_CTX_TTL_MS),
            None => false,
        }
    }

    /// Returns the explicit in-band VT status (`OSC 7501`), if set.
    #[must_use]
    pub const fn explicit_vt_status(&self) -> Option<OscProgramStatusState> {
        self.explicit_vt_status
    }

    /// Resolves explicit status precedence: in-band VT `OSC 7501` > `ptyd.telemetry` status.
    #[must_use]
    pub fn effective_explicit_status(&self) -> Option<SessionStatus> {
        self.explicit_vt_status
            .or_else(|| self.explicit.as_ref().and_then(|t| t.status))
            .and_then(explicit_status_to_session_status)
    }

    /// Returns whether this session currently has an uncleared bell/attention flag.
    #[must_use]
    pub const fn needs_attention(&self) -> bool {
        self.needs_attention
    }

    /// Returns the last status emitted to the left rail / buddy reaction detector.
    #[must_use]
    pub const fn last_emitted_status(&self) -> Option<SessionStatus> {
        self.last_emitted_status
    }

    /// Resolves the effective normalized agent slug without downgrading custom agents (`#479`).
    #[must_use]
    pub fn effective_agent_slug(&self, session_agent_type: &str) -> String {
        self.explicit
            .as_ref()
            .and_then(|t| t.agent.as_deref())
            .map(normalize_agent_slug)
            .filter(|s| s != "shell" && s != "print")
            .unwrap_or_else(|| normalize_agent_slug(session_agent_type))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
struct SessionEntry {
    tracked: bool,
    cwd: CwdSlot,
    telemetry: TelemetrySlot,
}

impl SessionEntry {
    const fn is_empty(&self) -> bool {
        self.cwd.is_empty() && self.telemetry.is_empty()
    }
}

/// Pure, `Clone`-clean, deterministic ledger owning contested per-session CWD and telemetry
/// precedence with atomic `rekey`, `remove`, and `retain_live` lifecycle operations.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionLedger {
    entries: HashMap<String, SessionEntry>,
}

impl SessionLedger {
    /// Creates an empty [`SessionLedger`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when the ledger contains no session entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of currently stored untracked/orphan entries (capped at
    /// [`MAX_UNTRACKED_SESSIONS`]).
    #[must_use]
    pub fn untracked_count(&self) -> usize {
        self.entries.values().filter(|e| !e.tracked).count()
    }

    /// Returns `true` when `session_id` is registered as a tracked live or print session.
    #[must_use]
    pub fn is_tracked(&self, session_id: &str) -> bool {
        self.entries.get(session_id).is_some_and(|e| e.tracked)
    }

    /// Registers `session_id` as tracked (exempt from the [`MAX_UNTRACKED_SESSIONS`] orphan cap).
    /// Returns `false` fail-closed if `session_id` is invalid.
    pub fn mark_tracked(&mut self, session_id: &str) -> bool {
        if !is_valid_session_id(session_id) {
            return false;
        }
        self.entries.entry(session_id.to_owned()).or_default().tracked = true;
        true
    }

    #[must_use]
    fn can_mutate_session(&self, session_id: &str) -> bool {
        is_valid_session_id(session_id)
            && (self.entries.contains_key(session_id)
                || self.untracked_count() < MAX_UNTRACKED_SESSIONS)
    }

    fn prune_if_empty_untracked(&mut self, session_id: &str) {
        let should_remove = self
            .entries
            .get(session_id)
            .is_some_and(|e| !e.tracked && e.is_empty());
        if should_remove {
            self.entries.remove(session_id);
        }
    }

    fn set_telemetry_field<T: PartialEq>(
        &mut self,
        session_id: &str,
        next: T,
        is_cleared: bool,
        field: fn(&mut TelemetrySlot) -> &mut T,
    ) -> bool {
        if is_cleared {
            let Some(entry) = self.entries.get_mut(session_id) else {
                return false;
            };
            let target = field(&mut entry.telemetry);
            if *target == next {
                return false;
            }
            *target = next;
            self.prune_if_empty_untracked(session_id);
            return true;
        }
        if !self.can_mutate_session(session_id) {
            return false;
        }
        let target = field(
            &mut self
                .entries
                .entry(session_id.to_owned())
                .or_default()
                .telemetry,
        );
        if *target == next {
            return false;
        }
        *target = next;
        true
    }

    // -------------------------------------------------------------------------
    // Read-only slot & hot facade getters
    // -------------------------------------------------------------------------

    /// Returns the [`CwdSlot`] for `session_id`, if present.
    #[must_use]
    pub fn cwd_slot(&self, session_id: &str) -> Option<&CwdSlot> {
        self.entries.get(session_id).map(|e| &e.cwd)
    }

    /// Returns the [`TelemetrySlot`] for `session_id`, if present.
    #[must_use]
    pub fn telemetry_slot(&self, session_id: &str) -> Option<&TelemetrySlot> {
        self.entries.get(session_id).map(|e| &e.telemetry)
    }

    /// Returns the resolved effective CWD for `session_id`, if known.
    #[must_use]
    pub fn cwd(&self, session_id: &str) -> Option<&Path> {
        self.entries.get(session_id).and_then(|e| e.cwd.effective())
    }

    /// Returns active explicit [`SessionTelemetry`] for `session_id`, if present.
    ///
    /// Prefer [`Self::effective_ctx_pct`] when reading context percentage.
    #[must_use]
    pub fn explicit_telemetry(&self, session_id: &str) -> Option<&SessionTelemetry> {
        self.entries
            .get(session_id)
            .and_then(|e| e.telemetry.explicit())
    }

    /// Returns `true` while explicit `ptyd.telemetry`/`ptyd.usage` owns `session_id`.
    #[must_use]
    pub fn has_explicit_telemetry(&self, session_id: &str) -> bool {
        self.entries
            .get(session_id)
            .is_some_and(|e| e.telemetry.has_explicit())
    }

    /// Returns all session IDs currently holding explicit telemetry records.
    #[must_use]
    pub fn explicit_telemetry_session_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.telemetry.has_explicit())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns `true` if any session holds explicit or in-band VT telemetry.
    #[must_use]
    pub fn has_any_telemetry(&self) -> bool {
        self.entries
            .values()
            .any(|e| e.telemetry.has_explicit() || e.telemetry.vt().is_some())
    }

    /// Returns orthogonal in-band VT OSC metadata for `session_id`, if present.
    #[must_use]
    pub fn vt_telemetry(&self, session_id: &str) -> Option<&SessionVtTelemetry> {
        self.entries.get(session_id).and_then(|e| e.telemetry.vt())
    }

    /// Returns resolved `ctx_pct` for `session_id` respecting explicit ownership and
    /// `ctx_pct: null` non-resurrection.
    #[must_use]
    pub fn effective_ctx_pct(&self, session_id: &str) -> Option<u8> {
        self.entries
            .get(session_id)
            .and_then(|e| e.telemetry.effective_ctx_pct())
    }

    // -------------------------------------------------------------------------
    // CWD precedence operations
    // -------------------------------------------------------------------------

    /// Seeds an initial or persisted CWD (or logical workspace URI such as `local:scratch`)
    /// without overriding any higher-precedence source (`LocalOsc7`, `ExplicitPtydBaseline`,
    /// `LiveProbe`, or `PtydReported`).
    pub fn seed_cwd(&mut self, session_id: &str, cwd: impl Into<PathBuf>) -> CwdUpdate {
        let path = cwd.into();
        if !self.can_mutate_session(session_id) || !is_valid_cwd_path(&path, true) {
            return CwdUpdate::Ignored;
        }
        let slot = &mut self.entries.entry(session_id.to_owned()).or_default().cwd;
        if matches!(
            slot.source,
            Some(
                CwdSource::LocalOsc7
                    | CwdSource::ExplicitPtydBaseline
                    | CwdSource::LiveProbe
                    | CwdSource::PtydReported
            )
        ) {
            return CwdUpdate::Ignored;
        }
        let prev_effective = slot.effective.clone();
        slot.effective = Some(path.clone());
        slot.source = Some(CwdSource::Seeded);
        Self::finish_cwd_update(prev_effective.as_deref(), path, false, &lexical_paths_equal)
    }

    /// Records an authoritative local terminal `OSC 7` CWD update (highest precedence).
    ///
    /// Accepts root `"/"` (`cd /`), rejects relative paths, `..` traversal, workspace URIs,
    /// and control/bidi characters, and clears lower-precedence probe/baseline state.
    pub fn record_osc7_cwd(&mut self, session_id: &str, raw_path: impl AsRef<Path>) -> CwdUpdate {
        let path = raw_path.as_ref();
        if !self.can_mutate_session(session_id) || !is_valid_cwd_path(path, false) {
            return CwdUpdate::Ignored;
        }
        let slot = &mut self.entries.entry(session_id.to_owned()).or_default().cwd;
        let prev_effective = slot.effective.clone();
        let owned = path.to_path_buf();
        slot.live_probed = None;
        slot.live_probed_from_live_update = false;
        slot.explicit_ptyd_baseline = None;
        slot.effective = Some(owned.clone());
        slot.source = Some(CwdSource::LocalOsc7);
        Self::finish_cwd_update(prev_effective.as_deref(), owned, true, &lexical_paths_equal)
    }

    /// Records an explicit `ptyd.session_set_cwd` (or in-flight CWD replay) with an optional
    /// `child_pid` probe baseline.
    ///
    /// Preserves local `OSC 7` ownership (higher precedence) and `local:*` workspace URIs.
    /// While `explicit_ptyd_baseline` matches subsequent probes (including `"/"`), stale
    /// `PROC_PIDVNODEPATHINFO` ticks cannot clobber `cwd` until the shell genuinely `cd`s away.
    pub fn record_explicit_ptyd_cwd(
        &mut self,
        session_id: &str,
        cwd: impl Into<PathBuf>,
        probe_baseline: Option<PathBuf>,
    ) -> CwdUpdate {
        let path = cwd.into();
        if !self.can_mutate_session(session_id) || !is_valid_cwd_path(&path, true) {
            return CwdUpdate::Ignored;
        }
        let slot = &mut self.entries.entry(session_id.to_owned()).or_default().cwd;
        if slot.is_osc7_owned() {
            return CwdUpdate::Ignored;
        }
        let prev_effective = slot.effective.clone();
        slot.ptyd_reported = Some(path.clone());
        slot.live_probed = None;
        slot.live_probed_from_live_update = false;
        if is_workspace_uri(&path) {
            slot.explicit_ptyd_baseline = None;
            slot.source = Some(CwdSource::PtydReported);
        } else {
            slot.explicit_ptyd_baseline = probe_baseline
                .filter(|base| is_valid_cwd_path(base, false) && !lexical_paths_equal(base, &path));
            slot.source = Some(if slot.explicit_ptyd_baseline.is_some() {
                CwdSource::ExplicitPtydBaseline
            } else {
                CwdSource::PtydReported
            });
        }
        slot.effective = Some(path.clone());
        Self::finish_cwd_update(prev_effective.as_deref(), path, false, &lexical_paths_equal)
    }

    /// Records a live OS `PROC_PIDVNODEPATHINFO` / `LiveDataPoller` CWD probe using pure
    /// lexical path comparison.
    pub fn record_live_probe_cwd(
        &mut self,
        session_id: &str,
        probed_path: impl AsRef<Path>,
        is_local_connected: bool,
    ) -> CwdUpdate {
        self.record_live_probe_cwd_with(
            session_id,
            probed_path,
            is_local_connected,
            lexical_paths_equal,
        )
    }

    /// Like [`Self::record_live_probe_cwd`] with an injected path-equivalence predicate (so
    /// callers at the I/O edge can compare macOS `/var` <-> `/private/var` symlinks without
    /// mutating display paths or adding filesystem I/O inside [`SessionLedger`]).
    pub fn record_live_probe_cwd_with<F>(
        &mut self,
        session_id: &str,
        probed_path: impl AsRef<Path>,
        is_local_connected: bool,
        same_dir: F,
    ) -> CwdUpdate
    where
        F: Fn(&Path, &Path) -> bool,
    {
        let probed = probed_path.as_ref();
        if !is_local_connected
            || !self.can_mutate_session(session_id)
            || !is_valid_cwd_path(probed, false)
        {
            return CwdUpdate::Ignored;
        }
        let slot = &mut self.entries.entry(session_id.to_owned()).or_default().cwd;
        if slot.is_osc7_owned() || slot.has_workspace_uri() {
            return CwdUpdate::Ignored;
        }
        // Check `explicit_ptyd_baseline` BEFORE `is_placeholder_cwd` so an explicit ptyd CWD
        // baselined against a shell sitting at `"/"` is not clobbered by stale `"/"` probes.
        if slot
            .explicit_ptyd_baseline
            .as_deref()
            .is_some_and(|base| same_dir(base, probed))
        {
            return CwdUpdate::Ignored;
        }
        slot.explicit_ptyd_baseline = None;

        if is_placeholder_cwd(probed) {
            let was_placeholder = slot.effective.as_deref().is_some_and(is_placeholder_cwd);
            slot.live_probed = None;
            slot.live_probed_from_live_update = false;
            let root = PathBuf::from("/");
            slot.effective = Some(root.clone());
            slot.source = Some(CwdSource::LiveProbe);
            return if was_placeholder {
                CwdUpdate::Unchanged
            } else {
                CwdUpdate::Changed {
                    cwd: root,
                    should_sync_ptyd: true,
                }
            };
        }

        if let Some(cur) = slot
            .effective
            .as_ref()
            .filter(|c| !is_placeholder_cwd(c) && same_dir(c, probed))
            .cloned()
        {
            slot.live_probed = Some(cur);
            slot.live_probed_from_live_update = true;
            slot.source = Some(CwdSource::LiveProbe);
            return CwdUpdate::Unchanged;
        }
        let owned = probed.to_path_buf();
        slot.live_probed = Some(owned.clone());
        slot.live_probed_from_live_update = true;
        slot.effective = Some(owned.clone());
        slot.source = Some(CwdSource::LiveProbe);
        CwdUpdate::Changed {
            cwd: owned,
            should_sync_ptyd: true,
        }
    }

    /// Reconciles one `owo-ptyd` `session_list` hydration record against [`CwdSlot`] using
    /// injected `probed_cwd` and pure lexical path comparison.
    pub fn reconcile_ptyd_session_cwd(
        &mut self,
        session_id: &str,
        sync: PtydCwdSync<'_>,
    ) -> CwdUpdate {
        self.reconcile_ptyd_session_cwd_with(session_id, sync, lexical_paths_equal)
    }

    /// Like [`Self::reconcile_ptyd_session_cwd`] with an injected path-equivalence predicate.
    pub fn reconcile_ptyd_session_cwd_with<F>(
        &mut self,
        session_id: &str,
        sync: PtydCwdSync<'_>,
        same_dir: F,
    ) -> CwdUpdate
    where
        F: Fn(&Path, &Path) -> bool,
    {
        if !self.can_mutate_session(session_id) {
            return CwdUpdate::Ignored;
        }
        let valid_ptyd = sync.raw_ptyd_cwd.filter(|p| is_valid_cwd_path(p, true));
        let valid_probe = sync.probed_cwd.filter(|p| is_valid_cwd_path(p, false));

        if !self.entries.contains_key(session_id)
            && valid_ptyd.is_none()
            && valid_probe.is_none()
            && (!sync.live || sync.child_pid.is_none())
        {
            return CwdUpdate::Ignored;
        }

        let update = self.reconcile_ptyd_cwd_inner(
            session_id,
            valid_ptyd,
            valid_probe,
            sync,
            &same_dir,
        );
        self.prune_if_empty_untracked(session_id);
        update
    }

    fn reconcile_ptyd_cwd_inner<F>(
        &mut self,
        session_id: &str,
        valid_ptyd: Option<&Path>,
        valid_probe: Option<&Path>,
        sync: PtydCwdSync<'_>,
        same_dir: &F,
    ) -> CwdUpdate
    where
        F: Fn(&Path, &Path) -> bool,
    {
        let slot = &mut self.entries.entry(session_id.to_owned()).or_default().cwd;
        let prev_effective = slot.effective.clone();

        // PID-respawn or non-live transition resets stale OSC 7 / probe / baseline tracking.
        let pid_changed = slot
            .child_pid
            .is_some_and(|prev| Some(prev) != sync.child_pid);
        if !sync.live || pid_changed {
            slot.reset_tracking_for_respawn(same_dir);
        }
        slot.child_pid = if sync.live { sync.child_pid } else { None };

        let prev_ptyd_cwd = slot.ptyd_reported.clone();
        slot.ptyd_reported = valid_ptyd.map(Path::to_path_buf);

        if slot.is_osc7_owned() {
            return CwdUpdate::Unchanged;
        }

        if let Some(uri) = valid_ptyd.filter(|p| is_workspace_uri(p)) {
            let owned = uri.to_path_buf();
            slot.live_probed = None;
            slot.live_probed_from_live_update = false;
            slot.explicit_ptyd_baseline = None;
            slot.effective = Some(owned.clone());
            slot.source = Some(CwdSource::PtydReported);
            return Self::finish_cwd_update(prev_effective.as_deref(), owned, false, same_dir);
        }
        if valid_ptyd.is_none() && slot.effective.as_deref().is_some_and(is_workspace_uri) {
            return CwdUpdate::Unchanged;
        }

        if !sync.live || !sync.is_local_connected {
            if let Some(raw) = valid_ptyd {
                let owned = raw.to_path_buf();
                slot.effective = Some(owned.clone());
                slot.source = Some(CwdSource::PtydReported);
                return Self::finish_cwd_update(prev_effective.as_deref(), owned, false, same_dir);
            }
            return CwdUpdate::Unchanged;
        }

        match valid_probe {
            Some(probed) => {
                if slot
                    .explicit_ptyd_baseline
                    .as_deref()
                    .is_some_and(|base| same_dir(base, probed))
                {
                    if let Some(raw) = valid_ptyd.filter(|r| !is_placeholder_cwd(r)) {
                        let owned = raw.to_path_buf();
                        if same_dir(raw, probed) {
                            slot.explicit_ptyd_baseline = None;
                            slot.live_probed = Some(owned.clone());
                            slot.live_probed_from_live_update = false;
                            slot.source = Some(CwdSource::LiveProbe);
                        } else {
                            slot.source = Some(CwdSource::ExplicitPtydBaseline);
                        }
                        slot.effective = Some(owned.clone());
                        return Self::finish_cwd_update(
                            prev_effective.as_deref(),
                            owned,
                            false,
                            same_dir,
                        );
                    }
                    return CwdUpdate::Unchanged;
                }

                if let Some(raw) = valid_ptyd.filter(|r| !is_placeholder_cwd(r)) {
                    if same_dir(raw, probed) {
                        let owned = raw.to_path_buf();
                        slot.explicit_ptyd_baseline = None;
                        slot.live_probed = Some(owned.clone());
                        slot.live_probed_from_live_update = false;
                        slot.effective = Some(owned.clone());
                        slot.source = Some(CwdSource::LiveProbe);
                        return Self::finish_cwd_update(
                            prev_effective.as_deref(),
                            owned,
                            false,
                            same_dir,
                        );
                    }
                    let ptyd_authoritative = prev_ptyd_cwd
                        .as_deref()
                        .is_none_or(|prev| !same_dir(prev, raw))
                        || (slot.live_probed_from_live_update
                            && slot.live_probed.as_deref().is_some_and(|p| same_dir(p, raw)));
                    if ptyd_authoritative {
                        let owned = raw.to_path_buf();
                        slot.explicit_ptyd_baseline = Some(probed.to_path_buf());
                        slot.live_probed = None;
                        slot.live_probed_from_live_update = false;
                        slot.effective = Some(owned.clone());
                        slot.source = Some(CwdSource::ExplicitPtydBaseline);
                        return Self::finish_cwd_update(
                            prev_effective.as_deref(),
                            owned,
                            false,
                            same_dir,
                        );
                    }
                }

                // Real `cd` (including explicit `cd /`) or placeholder `raw_ptyd_cwd`: probe wins.
                slot.explicit_ptyd_baseline = None;
                let (owned, should_sync) = if is_placeholder_cwd(probed) {
                    slot.live_probed = None;
                    slot.live_probed_from_live_update = false;
                    let sync_needed = valid_ptyd.is_some_and(|r| !is_placeholder_cwd(r));
                    (PathBuf::from("/"), sync_needed)
                } else {
                    let next = probed.to_path_buf();
                    slot.live_probed = Some(next.clone());
                    slot.live_probed_from_live_update = false;
                    (next, true)
                };
                slot.effective = Some(owned.clone());
                slot.source = Some(CwdSource::LiveProbe);
                Self::finish_cwd_update(prev_effective.as_deref(), owned, should_sync, same_dir)
            }
            None => {
                if valid_ptyd.is_none_or(is_placeholder_cwd) {
                    if let Some(cached) = slot.live_probed.clone() {
                        slot.effective = Some(cached.clone());
                        slot.source = Some(CwdSource::LiveProbe);
                        return Self::finish_cwd_update(
                            prev_effective.as_deref(),
                            cached,
                            false,
                            same_dir,
                        );
                    }
                }
                if let Some(raw) = valid_ptyd {
                    let owned = raw.to_path_buf();
                    if slot
                        .explicit_ptyd_baseline
                        .as_deref()
                        .is_some_and(|base| same_dir(base, raw))
                    {
                        slot.explicit_ptyd_baseline = None;
                    }
                    slot.source = Some(if slot.explicit_ptyd_baseline.is_some() {
                        CwdSource::ExplicitPtydBaseline
                    } else {
                        CwdSource::PtydReported
                    });
                    slot.effective = Some(owned.clone());
                    return Self::finish_cwd_update(
                        prev_effective.as_deref(),
                        owned,
                        false,
                        same_dir,
                    );
                }
                CwdUpdate::Unchanged
            }
        }
    }

    fn finish_cwd_update<F>(
        prev_effective: Option<&Path>,
        next: PathBuf,
        should_sync_ptyd: bool,
        same_dir: &F,
    ) -> CwdUpdate
    where
        F: Fn(&Path, &Path) -> bool,
    {
        if prev_effective.is_some_and(|cur| same_dir(cur, &next)) {
            CwdUpdate::Unchanged
        } else {
            CwdUpdate::Changed {
                cwd: next,
                should_sync_ptyd,
            }
        }
    }

    // -------------------------------------------------------------------------
    // Telemetry precedence operations
    // -------------------------------------------------------------------------

    /// Stores validated explicit [`SessionTelemetry`] (`ptyd.telemetry` / `ptyd.usage`), failing
    /// closed on invalid `session_id`, untracked cap overflow, or invalid payload without
    /// mutating prior valid state.
    ///
    /// When `explicit_ctx_null` is `true`, clears `ctx_pct` and strips `tokens.context_used` /
    /// `tokens.context_window` (preserving input/output/cache counts) so neither stale token
    /// derivation nor Layer A/B probes can ever resurrect a cleared context percentage (`#480`).
    pub fn set_explicit_telemetry(
        &mut self,
        session_id: &str,
        mut telemetry: SessionTelemetry,
        explicit_ctx_null: bool,
    ) -> Result<bool, TelemetryRejectReason> {
        if !is_valid_session_id(session_id) {
            return Err(TelemetryRejectReason::InvalidSessionId);
        }
        if !self.entries.contains_key(session_id)
            && self.untracked_count() >= MAX_UNTRACKED_SESSIONS
        {
            return Err(TelemetryRejectReason::UntrackedCapacityExceeded);
        }
        telemetry.source = TelemetrySource::Explicit;
        let mut valid = telemetry
            .validate_and_normalize()
            .map_err(TelemetryRejectReason::InvalidTelemetry)?;
        if explicit_ctx_null {
            valid.ctx_pct = None;
            if let Some(ref mut tokens) = valid.tokens {
                tokens.context_used = None;
                tokens.context_window = None;
            }
        }
        let slot = &mut self
            .entries
            .entry(session_id.to_owned())
            .or_default()
            .telemetry;
        let prev_eff_ctx = slot.effective_ctx_pct();
        let changed = slot.explicit.as_ref() != Some(&valid)
            || slot.explicit_ctx_cleared != explicit_ctx_null
            || slot.fallback_ctx_pct.is_some()
            || slot.layer_a_ctx_ms.is_some();
        slot.explicit = Some(valid);
        slot.explicit_ctx_cleared = explicit_ctx_null;
        slot.fallback_ctx_pct = None;
        slot.layer_a_ctx_ms = None;
        Ok(changed || prev_eff_ctx != slot.effective_ctx_pct())
    }

    /// Reconciles an incremental `ptyd.usage` summary against any prior `ptyd.telemetry` record:
    /// - Returns [`ExplicitUsageOutcome::IgnoredStale`] on stale `updated_unix_ms`.
    /// - Preserves non-usage fields (`attention_kind`, `attention_message`, `progress`,
    ///   `resume_id`) and omitted `quota` pace/reset metadata from any prior explicit record.
    /// - Enforces `ctx_pct: null` non-resurrection (`#480`).
    pub fn apply_explicit_usage(
        &mut self,
        session_id: &str,
        mut incoming: SessionTelemetry,
        explicit_ctx_null: bool,
    ) -> Result<ExplicitUsageOutcome, TelemetryRejectReason> {
        if let Some(existing) = self.explicit_telemetry(session_id) {
            if existing.updated_unix_ms > 0
                && incoming.updated_unix_ms > 0
                && existing.updated_unix_ms >= incoming.updated_unix_ms
            {
                return Ok(ExplicitUsageOutcome::IgnoredStale);
            }
            if incoming.attention_kind.is_none() {
                incoming.attention_kind = existing.attention_kind;
            }
            if incoming.attention_message.is_none() {
                incoming.attention_message = existing.attention_message.clone();
            }
            if incoming.progress.is_none() {
                incoming.progress = existing.progress;
            }
            if incoming.resume_id.is_none() {
                incoming.resume_id = existing.resume_id.clone();
            }
            if let (Some(ref mut next_q), Some(ref prev_q)) = (&mut incoming.quota, &existing.quota)
            {
                if next_q.pace_delta_pct.is_none() {
                    next_q.pace_delta_pct = prev_q.pace_delta_pct;
                }
                if next_q.five_h_resets_at_unix_ms.is_none() {
                    next_q.five_h_resets_at_unix_ms = prev_q.five_h_resets_at_unix_ms;
                }
                if next_q.seven_d_resets_at_unix_ms.is_none() {
                    next_q.seven_d_resets_at_unix_ms = prev_q.seven_d_resets_at_unix_ms;
                }
                if next_q.five_h_reset_label.is_none() {
                    next_q.five_h_reset_label = prev_q.five_h_reset_label.clone();
                }
                if next_q.seven_d_reset_label.is_none() {
                    next_q.seven_d_reset_label = prev_q.seven_d_reset_label.clone();
                }
            }
        }
        let changed = self.set_explicit_telemetry(session_id, incoming, explicit_ctx_null)?;
        Ok(ExplicitUsageOutcome::Applied { changed })
    }

    /// Clears explicit telemetry for `session_id`, resetting fallback CTX/TTL so legacy probes
    /// can resume cleanly without resurrecting old explicit percentages.
    pub fn clear_explicit_telemetry(&mut self, session_id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(session_id) else {
            return false;
        };
        let slot = &mut entry.telemetry;
        let changed = slot.explicit.take().is_some()
            || slot.explicit_ctx_cleared
            || slot.fallback_ctx_pct.take().is_some()
            || slot.layer_a_ctx_ms.take().is_some();
        slot.explicit_ctx_cleared = false;
        self.prune_if_empty_untracked(session_id);
        changed
    }

    /// Clears explicit telemetry across every session currently holding it, returning the cleared
    /// session IDs.
    pub fn clear_all_explicit_telemetry(&mut self) -> Vec<String> {
        let ids = self.explicit_telemetry_session_ids();
        let mut cleared = Vec::with_capacity(ids.len());
        for sid in ids {
            if self.clear_explicit_telemetry(&sid) {
                cleared.push(sid);
            }
        }
        cleared
    }

    /// Updates orthogonal in-band VT OSC metadata (`OSC 7501`/`9;4`/`7577`) without disabling
    /// legacy Layer A/B fallback.
    pub fn set_vt_telemetry(&mut self, session_id: &str, meta: SessionVtTelemetry) -> bool {
        let is_empty = meta.is_empty();
        self.set_telemetry_field(
            session_id,
            (!is_empty).then_some(meta),
            is_empty,
            |s| &mut s.vt,
        )
    }

    /// Records a Layer-A VT footer/OSC `ctx_pct` reading stamped at `now_ms`.
    /// Ignored while explicit telemetry owns `session_id`.
    pub fn record_layer_a_ctx(&mut self, session_id: &str, ctx_pct: u8, now_ms: u64) -> bool {
        if !self.can_mutate_session(session_id) {
            return false;
        }
        let slot = &mut self
            .entries
            .entry(session_id.to_owned())
            .or_default()
            .telemetry;
        if slot.has_explicit() {
            return false;
        }
        let clamped = ctx_pct.min(100);
        let changed = slot.fallback_ctx_pct != Some(clamped) || slot.layer_a_ctx_ms != Some(now_ms);
        slot.fallback_ctx_pct = Some(clamped);
        slot.layer_a_ctx_ms = Some(now_ms);
        changed
    }

    /// Sets fallback `ctx_pct` (e.g. from `ptyd.overview` or remote telemetry) without stamping
    /// `layer_a_ctx_ms`. Ignored while explicit telemetry owns `session_id`.
    pub fn set_fallback_ctx_pct(&mut self, session_id: &str, ctx_pct: u8) -> bool {
        if !self.can_mutate_session(session_id) {
            return false;
        }
        let slot = &mut self
            .entries
            .entry(session_id.to_owned())
            .or_default()
            .telemetry;
        if slot.has_explicit() {
            return false;
        }
        let clamped = ctx_pct.min(100);
        if slot.fallback_ctx_pct == Some(clamped) {
            return false;
        }
        slot.fallback_ctx_pct = Some(clamped);
        true
    }

    /// Clears fallback `ctx_pct` without disturbing explicit telemetry.
    pub fn clear_fallback_ctx_pct(&mut self, session_id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(session_id) else {
            return false;
        };
        let changed = entry.telemetry.fallback_ctx_pct.take().is_some();
        self.prune_if_empty_untracked(session_id);
        changed
    }

    /// Clears the Layer-A freshness timestamp for `session_id` (e.g. on agent profile change).
    pub fn clear_layer_a_ctx(&mut self, session_id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(session_id) else {
            return false;
        };
        let cleared = entry.telemetry.layer_a_ctx_ms.take().is_some();
        self.prune_if_empty_untracked(session_id);
        cleared
    }

    /// Reconciles a Layer B (`LiveDataPoller`) telemetry tick against [`TelemetrySlot`]:
    /// 1. Explicit telemetry non-wipe: returns [`LayerBOutcome::IgnoredExplicitActive`] without
    ///    clearing `ctx_pct` or downgrading `agent_type` (`#480`).
    /// 2. Custom agent non-downgrade: never downgrades a custom registered agent (such as `"pi"`)
    ///    to `"shell"` / `"generic_shell"` (`#479`).
    /// 3. Layer-A 15s TTL enforcement using injected `now_ms`, invoking `live_footer_ctx` lazily
    ///    only when a stale-TTL `None` probe needs a footer re-check (`#400`).
    pub fn apply_layer_b_probe<F>(
        &mut self,
        session_id: &str,
        probe: LayerBProbe<'_>,
        live_footer_ctx: F,
    ) -> LayerBOutcome
    where
        F: FnOnce(&str) -> Option<u8>,
    {
        if !self.can_mutate_session(session_id) {
            return LayerBOutcome::Rejected;
        }
        if self.has_explicit_telemetry(session_id) {
            return LayerBOutcome::IgnoredExplicitActive;
        }

        let prev_slug = normalize_agent_slug(probe.current_agent_slug);
        let next_slug = normalize_agent_slug(probe.probed_agent_profile);
        let would_downgrade_custom = next_slug == "shell"
            && prev_slug != "shell"
            && prev_slug != "print"
            && canonical_profile_id(&prev_slug) == "generic_shell";
        let effective_agent = if would_downgrade_custom {
            prev_slug.clone()
        } else {
            next_slug
        };
        let agent_changed = effective_agent != prev_slug;
        let next_canonical = canonical_profile_id(&effective_agent);
        let supports_ctx =
            profile_by_id(next_canonical).is_some_and(|p| p.capabilities().supports_ctx);

        let slot = &mut self
            .entries
            .entry(session_id.to_owned())
            .or_default()
            .telemetry;
        let prev_ctx = slot.fallback_ctx_pct;

        if effective_agent == "shell" || effective_agent == "print" || agent_changed || !supports_ctx
        {
            slot.layer_a_ctx_ms = None;
            slot.fallback_ctx_pct = None;
        }

        let layer_a_fresh = slot.is_layer_a_ctx_fresh(probe.now_ms);
        if supports_ctx {
            if let Some(pct) = probe.probed_ctx_pct {
                if !layer_a_fresh {
                    slot.fallback_ctx_pct = Some(pct.min(100));
                }
            } else if !layer_a_fresh {
                if let Some(footer_pct) = (!agent_changed)
                    .then(|| live_footer_ctx(next_canonical))
                    .flatten()
                {
                    slot.layer_a_ctx_ms = Some(probe.now_ms);
                    slot.fallback_ctx_pct = Some(footer_pct.min(100));
                } else {
                    slot.fallback_ctx_pct = None;
                    slot.layer_a_ctx_ms = None;
                }
            }
        }

        let effective_ctx_pct = slot.fallback_ctx_pct;
        let ctx_changed = effective_ctx_pct != prev_ctx;
        self.prune_if_empty_untracked(session_id);

        LayerBOutcome::Applied {
            effective_agent,
            agent_changed,
            effective_ctx_pct,
            ctx_changed,
        }
    }

    /// Resolves whether an incoming `ptyd.overview` agent profile should apply or be blocked to
    /// prevent downgrading an active explicit or non-shell agent (`#479`, `#480`).
    #[must_use]
    pub fn resolve_overview_agent_profile(
        &self,
        session_id: &str,
        current_agent_slug: &str,
        incoming_profile: &str,
    ) -> Option<String> {
        let trimmed = incoming_profile.trim();
        if trimmed.is_empty() {
            return None;
        }
        let incoming_slug = normalize_agent_slug(trimmed);
        let existing_slug = normalize_agent_slug(current_agent_slug);
        let has_explicit = self.has_explicit_telemetry(session_id);
        let would_downgrade =
            incoming_slug == "shell" && (has_explicit || existing_slug != "shell");
        if would_downgrade {
            None
        } else {
            Some(incoming_slug)
        }
    }

    /// Updates the in-band VT explicit program status (`OSC 7501`) for `session_id`.
    pub fn set_explicit_vt_status(
        &mut self,
        session_id: &str,
        status: Option<OscProgramStatusState>,
    ) -> bool {
        let filtered = status.filter(|s| *s != OscProgramStatusState::Clear);
        self.set_telemetry_field(session_id, filtered, filtered.is_none(), |s| {
            &mut s.explicit_vt_status
        })
    }

    /// Updates the `needs_attention` flag for `session_id`.
    pub fn set_needs_attention(&mut self, session_id: &str, needs_attention: bool) -> bool {
        self.set_telemetry_field(session_id, needs_attention, !needs_attention, |s| {
            &mut s.needs_attention
        })
    }

    /// Updates `last_emitted_status` for `session_id`.
    pub fn set_last_emitted_status(
        &mut self,
        session_id: &str,
        status: Option<SessionStatus>,
    ) -> bool {
        self.set_telemetry_field(session_id, status, status.is_none(), |s| {
            &mut s.last_emitted_status
        })
    }

    // -------------------------------------------------------------------------
    // Atomic lifecycle operations
    // -------------------------------------------------------------------------

    /// Atomically moves all [`CwdSlot`] + [`TelemetrySlot`] + tracked state from `old_id` to
    /// `new_id`, validating `new_id` fail-closed.
    ///
    /// Refuses collisions when `new_id` is already tracked (or when `old_id` is untracked).
    /// When `old_id` is a tracked optimistic UI session and an early untracked telemetry/CWD
    /// packet already arrived at `new_id`, merges cleanly so neither `old_id`'s CWD nor
    /// `new_id`'s early explicit telemetry is dropped (`#531`).
    pub fn rekey(&mut self, old_id: &str, new_id: &str) -> bool {
        if !is_valid_session_id(old_id) || !is_valid_session_id(new_id) || old_id == new_id {
            return false;
        }
        let Some(old_tracked) = self.entries.get(old_id).map(|e| e.tracked) else {
            return false;
        };
        if let Some(existing_new) = self.entries.get(new_id) {
            if existing_new.tracked || !old_tracked {
                return false;
            }
        }
        let Some(mut old_entry) = self.entries.remove(old_id) else {
            return false;
        };
        if let Some(early_new) = self.entries.remove(new_id) {
            if early_new.cwd.effective.is_some()
                && (old_entry.cwd.effective.is_none()
                    || (old_entry.cwd.source == Some(CwdSource::Seeded)
                        && early_new
                            .cwd
                            .source
                            .is_some_and(|s| s != CwdSource::Seeded)))
            {
                old_entry.cwd = early_new.cwd;
            }
            if early_new.telemetry.has_explicit() && !old_entry.telemetry.has_explicit() {
                old_entry.telemetry.explicit = early_new.telemetry.explicit;
                old_entry.telemetry.explicit_ctx_cleared = early_new.telemetry.explicit_ctx_cleared;
                old_entry.telemetry.fallback_ctx_pct = None;
                old_entry.telemetry.layer_a_ctx_ms = None;
            }
            if old_entry.telemetry.vt.is_none() {
                old_entry.telemetry.vt = early_new.telemetry.vt;
            }
        }
        self.entries.insert(new_id.to_owned(), old_entry);
        true
    }

    /// Atomically removes all [`CwdSlot`] + [`TelemetrySlot`] state for `session_id`.
    pub fn remove(&mut self, session_id: &str) -> bool {
        self.entries.remove(session_id).is_some()
    }

    /// Atomically prunes dead sessions across both [`CwdSlot`] and [`TelemetrySlot`] while
    /// preserving all live PTY sessions (`live_ids`) and non-PTY sessions (`non_pty_ids`, i.e.
    /// `SessionKind::Print` and `SessionKind::ExternalApp`) across `ptyd` refreshes (`#455`,
    /// `#526`, `#553`).
    ///
    /// Invalid session IDs in `live_ids`/`non_pty_ids` are ignored fail-closed. Valid IDs are
    /// marked tracked so live/non-PTY sessions never consume the [`MAX_UNTRACKED_SESSIONS`] orphan
    /// budget. Returns the number of dead entries pruned.
    pub fn retain_live<'a, L, P>(&mut self, live_ids: L, non_pty_ids: P) -> usize
    where
        L: IntoIterator<Item = &'a str>,
        P: IntoIterator<Item = &'a str>,
    {
        let mut keep: HashSet<&'a str> = HashSet::new();
        for id in live_ids.into_iter().chain(non_pty_ids) {
            if is_valid_session_id(id) {
                keep.insert(id);
            }
        }
        let before = self.entries.len();
        self.entries.retain(|id, entry| {
            if keep.contains(id.as_str()) {
                entry.tracked = true;
                true
            } else {
                false
            }
        });
        let pruned = before.saturating_sub(self.entries.len());
        for id in keep {
            self.entries.entry(id.to_owned()).or_default().tracked = true;
        }
        pruned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::agent_profile::{OscProgramStatusKind, ProviderQuotaReading, TokenUsage};

    fn explicit_telemetry(
        agent: &str,
        ctx_pct: Option<u8>,
        updated_unix_ms: u64,
    ) -> SessionTelemetry {
        SessionTelemetry {
            source: TelemetrySource::Explicit,
            agent: Some(agent.to_owned()),
            ctx_pct,
            updated_unix_ms,
            ..SessionTelemetry::default()
        }
    }

    fn assert_cwd_invariant(ledger: &SessionLedger, sid: &str) {
        if let Some(slot) = ledger.cwd_slot(sid) {
            assert_eq!(
                slot.effective().is_some(),
                slot.source().is_some(),
                "CwdSlot effective/source invariant broken for {sid}: {slot:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Fail-closed validation, purity & Clone isolation
    // -------------------------------------------------------------------------

    #[test]
    fn fail_closed_rejects_invalid_bidi_and_control_session_ids() {
        let mut ledger = SessionLedger::new();
        let invalid_ids = [
            "",
            " ",
            " sess-1",
            "sess-1 ",
            "sess\0id",
            "sess\nid",
            "sess\rid",
            "sess\tid",
            "sess\x1b[31m",
            "sess\x7fid",
            "sess\u{0085}id",
            "sess\u{061C}id",
            "sess\u{200E}id",
            "sess\u{200F}id",
            "sess\u{2028}id",
            "sess\u{2029}id",
            "sess\u{202A}id",
            "sess\u{202E}id",
            "sess\u{2066}id",
            "sess\u{2069}id",
        ];
        for bad in invalid_ids {
            assert!(!is_valid_session_id(bad), "expected reject for {bad:?}");
            assert!(!ledger.mark_tracked(bad));
            assert_eq!(ledger.seed_cwd(bad, "/workspace/a"), CwdUpdate::Ignored);
            assert_eq!(ledger.record_osc7_cwd(bad, "/workspace/a"), CwdUpdate::Ignored);
            assert_eq!(
                ledger.record_explicit_ptyd_cwd(bad, "/workspace/a", None),
                CwdUpdate::Ignored
            );
            assert_eq!(
                ledger.record_live_probe_cwd(bad, "/workspace/a", true),
                CwdUpdate::Ignored
            );
            assert_eq!(
                ledger.reconcile_ptyd_session_cwd(
                    bad,
                    PtydCwdSync {
                        raw_ptyd_cwd: Some(Path::new("/workspace/a")),
                        child_pid: Some(10),
                        live: true,
                        is_local_connected: true,
                        probed_cwd: Some(Path::new("/workspace/a")),
                    },
                ),
                CwdUpdate::Ignored
            );
            assert_eq!(
                ledger.set_explicit_telemetry(bad, explicit_telemetry("pi", Some(40), 1), false),
                Err(TelemetryRejectReason::InvalidSessionId)
            );
            assert_eq!(
                ledger.apply_explicit_usage(bad, explicit_telemetry("pi", Some(40), 1), false),
                Err(TelemetryRejectReason::InvalidSessionId)
            );
            assert!(!ledger.record_layer_a_ctx(bad, 40, 1_000));
            assert!(!ledger.set_fallback_ctx_pct(bad, 40));
            assert_eq!(
                ledger.apply_layer_b_probe(
                    bad,
                    LayerBProbe {
                        current_agent_slug: "claude",
                        probed_agent_profile: "claude",
                        probed_ctx_pct: Some(40),
                        now_ms: 1_000,
                    },
                    |_| None,
                ),
                LayerBOutcome::Rejected
            );
            assert!(!ledger.set_explicit_vt_status(bad, Some(OscProgramStatusState::Working)));
            assert!(!ledger.set_needs_attention(bad, true));
            assert!(!ledger.set_last_emitted_status(bad, Some(SessionStatus::Running)));
        }

        let overlong = "a".repeat(MAX_TELEMETRY_SHORT_FIELD_BYTES + 1);
        assert!(!is_valid_session_id(&overlong));
        assert_eq!(
            ledger.set_explicit_telemetry(&overlong, explicit_telemetry("pi", Some(10), 1), false),
            Err(TelemetryRejectReason::InvalidSessionId)
        );
        assert!(
            ledger.is_empty(),
            "invalid session_ids must never insert or mutate ledger state"
        );
    }

    #[test]
    fn ledger_is_clone_clean_and_isolated() -> Result<(), Box<dyn std::error::Error>> {
        let mut a = SessionLedger::new();
        a.mark_tracked("sess-1");
        let _ = a.record_osc7_cwd("sess-1", "/workspace/alpha");
        let _ = a.set_explicit_telemetry("sess-1", explicit_telemetry("pi", Some(55), 10), false)?;

        let mut b = a.clone();
        let _ = b.record_osc7_cwd("sess-1", "/workspace/beta");
        let _ = b.clear_explicit_telemetry("sess-1");

        assert_eq!(a.cwd("sess-1"), Some(Path::new("/workspace/alpha")));
        assert_eq!(a.effective_ctx_pct("sess-1"), Some(55));
        assert_eq!(b.cwd("sess-1"), Some(Path::new("/workspace/beta")));
        assert_eq!(b.effective_ctx_pct("sess-1"), None);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Bounded untracked cardinality cap (128) & zero empty-slot leak
    // -------------------------------------------------------------------------

    #[test]
    fn bounded_untracked_cardinality_cap_at_128_and_tracked_exempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();

        // Empty/invalid reconcile_ptyd_session_cwd calls must NEVER consume orphan cap slots.
        for i in 0..MAX_UNTRACKED_SESSIONS {
            assert_eq!(
                ledger.reconcile_ptyd_session_cwd(
                    &format!("ghost-{i}"),
                    PtydCwdSync {
                        raw_ptyd_cwd: Some(Path::new("/bad\x00path")),
                        child_pid: None,
                        live: false,
                        is_local_connected: false,
                        probed_cwd: None,
                    },
                ),
                CwdUpdate::Ignored
            );
        }
        assert_eq!(ledger.untracked_count(), 0);

        for i in 0..MAX_UNTRACKED_SESSIONS {
            let sid = format!("orphan-{i}");
            if i % 2 == 0 {
                assert_eq!(
                    ledger.record_osc7_cwd(&sid, "/workspace/repo"),
                    CwdUpdate::Changed {
                        cwd: PathBuf::from("/workspace/repo"),
                        should_sync_ptyd: true
                    }
                );
            } else {
                assert_eq!(
                    ledger.set_explicit_telemetry(
                        &sid,
                        explicit_telemetry("pi", Some(25), 1),
                        false
                    ),
                    Ok(true)
                );
            }
        }
        assert_eq!(ledger.untracked_count(), MAX_UNTRACKED_SESSIONS);

        // 129th untracked session is rejected fail-closed for both CWD and telemetry.
        assert_eq!(
            ledger.record_osc7_cwd("orphan-overflow", "/workspace/repo"),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.record_live_probe_cwd("orphan-overflow", "/workspace/repo", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.set_explicit_telemetry(
                "orphan-overflow",
                explicit_telemetry("pi", Some(25), 1),
                false
            ),
            Err(TelemetryRejectReason::UntrackedCapacityExceeded)
        );
        assert_eq!(ledger.untracked_count(), MAX_UNTRACKED_SESSIONS);

        // Updating an already-present untracked session still succeeds.
        assert_eq!(
            ledger.record_osc7_cwd("orphan-0", "/workspace/repo-2"),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/repo-2"),
                should_sync_ptyd: true
            }
        );

        // Clearing an empty untracked session frees a slot in the 128 cap.
        assert!(ledger.clear_explicit_telemetry("orphan-1"));
        assert_eq!(ledger.untracked_count(), MAX_UNTRACKED_SESSIONS - 1);
        assert_eq!(
            ledger.set_explicit_telemetry(
                "orphan-replacement",
                explicit_telemetry("pi", Some(33), 2),
                false
            ),
            Ok(true)
        );
        assert_eq!(ledger.untracked_count(), MAX_UNTRACKED_SESSIONS);

        // Tracked live sessions are NEVER blocked by the untracked orphan cap.
        assert!(ledger.mark_tracked("live-session-1"));
        assert_eq!(
            ledger.set_explicit_telemetry(
                "live-session-1",
                explicit_telemetry("claude", Some(70), 3),
                false
            ),
            Ok(true)
        );
        assert_eq!(ledger.effective_ctx_pct("live-session-1"), Some(70));
        Ok(())
    }

    // -------------------------------------------------------------------------
    // #453 CWD precedence, PID respawn, local:* URI, explicit `cd /`, symlinks
    // -------------------------------------------------------------------------

    #[test]
    fn ticket_453_cwd_source_precedence_matrix_and_baselines() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-1");

        // 0. Seeded -> LiveProbe upgrades cleanly (Seeded never blocks LiveProbe).
        assert_eq!(
            ledger.seed_cwd("sess-1", "/workspace/seeded"),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/seeded"),
                should_sync_ptyd: false,
            }
        );
        assert_eq!(
            ledger.cwd_slot("sess-1").and_then(CwdSlot::source),
            Some(CwdSource::Seeded)
        );
        assert_eq!(
            ledger.record_live_probe_cwd("sess-1", "/workspace/probed-1", true),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/probed-1"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(
            ledger.cwd_slot("sess-1").and_then(CwdSlot::source),
            Some(CwdSource::LiveProbe)
        );

        // 1. Cold/authoritative explicit ptyd CWD while child_pid sits at `/home/dev`.
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-1",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/workspace/explicit-a")),
                    child_pid: Some(7001),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/home/dev")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/explicit-a"),
                should_sync_ptyd: false,
            }
        );
        assert_eq!(
            ledger.cwd_slot("sess-1").and_then(CwdSlot::source),
            Some(CwdSource::ExplicitPtydBaseline)
        );
        assert_eq!(
            ledger
                .cwd_slot("sess-1")
                .and_then(CwdSlot::explicit_ptyd_baseline),
            Some(Path::new("/home/dev"))
        );

        // Seeded cannot downgrade PtydReported / ExplicitPtydBaseline / LiveProbe / LocalOsc7.
        assert_eq!(
            ledger.seed_cwd("sess-1", "/workspace/stale-seed"),
            CwdUpdate::Ignored
        );

        // Interleaved probe still reporting baseline `/home/dev` is ignored (no ping-pong).
        assert_eq!(
            ledger.record_live_probe_cwd("sess-1", "/home/dev", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.cwd("sess-1"),
            Some(Path::new("/workspace/explicit-a"))
        );

        // Second external `ptyd.session_set_cwd` while baseline still matches `/home/dev` MUST
        // return `CwdUpdate::Changed` (never silently mutate with `Unchanged`).
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-1",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/workspace/explicit-b")),
                    child_pid: Some(7001),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/home/dev")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/explicit-b"),
                should_sync_ptyd: false,
            }
        );

        // Transient `probed_cwd: None` preserves `ExplicitPtydBaseline` source.
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-1",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/workspace/explicit-b")),
                    child_pid: Some(7001),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: None,
                },
            ),
            CwdUpdate::Unchanged
        );
        assert_eq!(
            ledger.cwd_slot("sess-1").and_then(CwdSlot::source),
            Some(CwdSource::ExplicitPtydBaseline)
        );

        // 2. Real `cd /workspace/next` breaks the baseline and updates via live probe.
        assert_eq!(
            ledger.record_live_probe_cwd("sess-1", "/workspace/next", true),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/next"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(
            ledger.cwd_slot("sess-1").and_then(CwdSlot::source),
            Some(CwdSource::LiveProbe)
        );
        assert_eq!(
            ledger
                .cwd_slot("sess-1")
                .and_then(CwdSlot::explicit_ptyd_baseline),
            None
        );

        // 3. Local OSC 7 takes highest precedence over both probe and explicit ptyd baseline.
        assert_eq!(
            ledger.record_osc7_cwd("sess-1", "/workspace/osc7"),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/osc7"),
                should_sync_ptyd: true,
            }
        );
        assert!(ledger.cwd_slot("sess-1").is_some_and(CwdSlot::is_osc7_owned));

        // Neither live probe nor explicit ptyd set_cwd can clobber active local OSC 7.
        assert_eq!(
            ledger.record_live_probe_cwd("sess-1", "/workspace/probe-clobber", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.record_explicit_ptyd_cwd(
                "sess-1",
                "/workspace/ptyd-clobber",
                Some(PathBuf::from("/home/dev"))
            ),
            CwdUpdate::Ignored
        );
        assert_eq!(ledger.cwd("sess-1"), Some(Path::new("/workspace/osc7")));

        // Duplicate OSC 7 path (including trailing slash) deduplicates cleanly.
        assert_eq!(
            ledger.record_osc7_cwd("sess-1", "/workspace/osc7/"),
            CwdUpdate::Unchanged
        );
        assert_cwd_invariant(&ledger, "sess-1");
    }

    #[test]
    fn ticket_453_real_cd_after_matching_reconcile_is_not_falsely_baselined() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-cd");

        // Tick 1: raw ptyd CWD and child_pid probe both agree on `/home/dev`.
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-cd",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/home/dev")),
                    child_pid: Some(100),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/home/dev")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/home/dev"),
                should_sync_ptyd: false,
            }
        );

        // Tick 2: user runs `cd /workspace/next`; reconcile sees stale raw `/home/dev` + live
        // probe `/workspace/next`. Must advance to `/workspace/next` (NOT baseline it!).
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-cd",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/home/dev")),
                    child_pid: Some(100),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/workspace/next")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/next"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(
            ledger
                .cwd_slot("sess-cd")
                .and_then(CwdSlot::explicit_ptyd_baseline),
            None
        );

        // Tick 3: user runs `cd /`; reconcile sees stale raw `/workspace/next` + live probe `/`.
        // Must advance to `/` with `should_sync_ptyd: true` instead of reverting to `/workspace/next`.
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-cd",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/workspace/next")),
                    child_pid: Some(100),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/workspace/next")),
                },
            ),
            CwdUpdate::Unchanged
        );
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-cd",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/workspace/next")),
                    child_pid: Some(100),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(ledger.cwd("sess-cd"), Some(Path::new("/")));
        assert_cwd_invariant(&ledger, "sess-cd");
    }

    #[test]
    fn ticket_453_pid_respawn_resets_osc7_even_without_ptyd_reported_cwd() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-a");

        // Initial hydration at PID 5001 with `raw_ptyd_cwd: None`, then OSC 7 takes ownership.
        let _ = ledger.reconcile_ptyd_session_cwd(
            "sess-a",
            PtydCwdSync {
                raw_ptyd_cwd: None,
                child_pid: Some(5001),
                live: true,
                is_local_connected: true,
                probed_cwd: None,
            },
        );
        assert_eq!(
            ledger.record_osc7_cwd("sess-a", "/workspace/osc7-repo"),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/osc7-repo"),
                should_sync_ptyd: true,
            }
        );
        assert!(ledger.cwd_slot("sess-a").is_some_and(CwdSlot::is_osc7_owned));

        // Same PID 5001 hydration keeps OSC 7 authoritative.
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-a",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/home/dev")),
                    child_pid: Some(5001),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/home/dev")),
                },
            ),
            CwdUpdate::Unchanged
        );
        assert!(ledger.cwd_slot("sess-a").is_some_and(CwdSlot::is_osc7_owned));

        // Respawn under same session_id with new PID 6001 and `raw_ptyd_cwd: None` preserves the
        // effective/source invariant and re-enables live probing cleanly.
        let _ = ledger.reconcile_ptyd_session_cwd(
            "sess-a",
            PtydCwdSync {
                raw_ptyd_cwd: None,
                child_pid: Some(6001),
                live: true,
                is_local_connected: true,
                probed_cwd: None,
            },
        );
        assert!(!ledger.cwd_slot("sess-a").is_some_and(CwdSlot::is_osc7_owned));
        assert_cwd_invariant(&ledger, "sess-a");
        assert_eq!(
            ledger.record_live_probe_cwd("sess-a", "/workspace/repo-b", true),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/repo-b"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(ledger.cwd("sess-a"), Some(Path::new("/workspace/repo-b")));
    }

    #[test]
    fn ticket_453_workspace_uri_local_preserved_against_probes_and_seeds() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-uri");

        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-uri",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("local:scratch")),
                    child_pid: Some(5003),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/workspace/repo-a")),
                },
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("local:scratch"),
                should_sync_ptyd: false,
            }
        );
        assert_eq!(ledger.cwd("sess-uri"), Some(Path::new("local:scratch")));

        // Neither live probes, stale seeds, nor `raw_ptyd_cwd: None` reconciles clobber `local:*`.
        assert_eq!(
            ledger.record_live_probe_cwd("sess-uri", "/workspace/repo-a", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.seed_cwd("sess-uri", "/workspace/stale"),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd(
                "sess-uri",
                PtydCwdSync {
                    raw_ptyd_cwd: None,
                    child_pid: Some(5003),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/workspace/repo-a")),
                },
            ),
            CwdUpdate::Unchanged
        );
        assert_eq!(ledger.cwd("sess-uri"), Some(Path::new("local:scratch")));
        assert!(!ledger.cwd_slot("sess-uri").is_some_and(CwdSlot::is_osc7_owned));
    }

    #[test]
    fn ticket_453_explicit_cd_root_and_root_baseline_and_custom_comparator() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-probe");
        ledger.mark_tracked("sess-osc7");
        ledger.mark_tracked("sess-root-base");

        // Probe path: `/workspace/repo-a` -> `cd /` -> `cd /workspace/repo-b` without bricking.
        let _ = ledger.record_live_probe_cwd("sess-probe", "/workspace/repo-a", true);
        assert_eq!(
            ledger.record_live_probe_cwd("sess-probe", "/", true),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(ledger.cwd("sess-probe"), Some(Path::new("/")));
        assert_eq!(
            ledger.cwd_slot("sess-probe").and_then(CwdSlot::live_probed),
            None
        );
        assert_eq!(
            ledger.record_live_probe_cwd("sess-probe", "/workspace/repo-b", true),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/repo-b"),
                should_sync_ptyd: true,
            }
        );

        // Explicit `ptyd.session_set_cwd` while shell sits at `"/"` resists stale `"/"` probes.
        assert_eq!(
            ledger.record_explicit_ptyd_cwd(
                "sess-root-base",
                "/workspace/app",
                Some(PathBuf::from("/"))
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/workspace/app"),
                should_sync_ptyd: false,
            }
        );
        assert_eq!(
            ledger.record_live_probe_cwd("sess-root-base", "/", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.cwd("sess-root-base"),
            Some(Path::new("/workspace/app"))
        );

        // OSC 7 path: `/workspace/osc7` -> OSC 7 `cd /` stays at `/` even if probe reports stale dir.
        let _ = ledger.record_osc7_cwd("sess-osc7", "/workspace/osc7");
        assert_eq!(
            ledger.record_osc7_cwd("sess-osc7", "/"),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/"),
                should_sync_ptyd: true,
            }
        );
        assert_eq!(ledger.cwd("sess-osc7"), Some(Path::new("/")));
        assert_eq!(
            ledger.record_live_probe_cwd("sess-osc7", "/workspace/osc7", true),
            CwdUpdate::Ignored
        );
        assert_eq!(
            ledger.record_osc7_cwd("sess-osc7", "/workspace/../etc"),
            CwdUpdate::Ignored
        );

        // Injected symlink-equivalent comparator preserves display path without false divergence.
        fn strip_private(p: &Path) -> &Path {
            p.to_str()
                .and_then(|s| s.strip_prefix("/private"))
                .filter(|s| s.starts_with('/'))
                .map_or(p, Path::new)
        }
        let symlink_eq = |a: &Path, b: &Path| lexical_paths_equal(strip_private(a), strip_private(b));
        ledger.mark_tracked("sess-sym");
        assert_eq!(
            ledger.reconcile_ptyd_session_cwd_with(
                "sess-sym",
                PtydCwdSync {
                    raw_ptyd_cwd: Some(Path::new("/var/work")),
                    child_pid: Some(9001),
                    live: true,
                    is_local_connected: true,
                    probed_cwd: Some(Path::new("/private/var/work")),
                },
                symlink_eq,
            ),
            CwdUpdate::Changed {
                cwd: PathBuf::from("/var/work"),
                should_sync_ptyd: false,
            }
        );
        assert_eq!(
            ledger.cwd_slot("sess-sym").and_then(CwdSlot::source),
            Some(CwdSource::LiveProbe)
        );
        assert_eq!(
            ledger.record_live_probe_cwd_with("sess-sym", "/private/var/work", true, symlink_eq),
            CwdUpdate::Unchanged
        );
        assert_eq!(ledger.cwd("sess-sym"), Some(Path::new("/var/work")));
    }

    // -------------------------------------------------------------------------
    // #400, #479, #480 Telemetry precedence, TTL, ctx_pct: null, non-downgrade
    // -------------------------------------------------------------------------

    #[test]
    fn ticket_480_explicit_telemetry_non_wipe_and_ctx_null_non_resurrection()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-pi");

        // Pre-existing Layer A reading at 72% must not resurrect after explicit `ctx_pct: null`.
        assert!(ledger.record_layer_a_ctx("sess-pi", 72, 10_000));
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), Some(72));

        // Set explicit telemetry for custom agent `"pi"` at 61% with quota reset metadata.
        let mut initial = explicit_telemetry("pi", Some(61), 100);
        initial.quota = Some(ProviderQuotaReading {
            provider: "pi".to_owned(),
            five_h_pct: Some(20),
            seven_d_pct: Some(10),
            pace_delta_pct: Some(-4),
            five_h_resets_at_unix_ms: Some(999_000),
            seven_d_resets_at_unix_ms: Some(1_999_000),
            five_h_reset_label: Some("in 2h".to_owned()),
            seven_d_reset_label: Some("in 3d".to_owned()),
            updated_unix_ms: 100,
        });
        assert_eq!(ledger.set_explicit_telemetry("sess-pi", initial, false), Ok(true));
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), Some(61));
        assert_eq!(
            ledger
                .telemetry_slot("sess-pi")
                .map(|s| s.effective_agent_slug("shell")),
            Some("pi".to_owned())
        );

        // LiveDataPoller (Layer B) probe returning generic_shell + ctx_pct: None must NOT wipe.
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-pi",
                LayerBProbe {
                    current_agent_slug: "pi",
                    probed_agent_profile: "generic_shell",
                    probed_ctx_pct: None,
                    now_ms: 12_000,
                },
                |_| None,
            ),
            LayerBOutcome::IgnoredExplicitActive
        );
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), Some(61));

        // Explicit `ptyd.usage` with `ctx_pct: null`, stale token counters, and partial quota
        // preserves prior quota pace/reset metadata AND never resurrects `ctx_pct` (not even via
        // direct `SessionTelemetry::effective_ctx_pct()`).
        let mut null_usage = explicit_telemetry("pi", None, 200);
        null_usage.tokens = Some(TokenUsage {
            input: Some(1_200),
            context_used: Some(50_000),
            context_window: Some(100_000),
            ..TokenUsage::default()
        });
        null_usage.quota = Some(ProviderQuotaReading {
            provider: "pi".to_owned(),
            five_h_pct: Some(35),
            seven_d_pct: Some(15),
            pace_delta_pct: None,
            five_h_resets_at_unix_ms: None,
            seven_d_resets_at_unix_ms: None,
            five_h_reset_label: None,
            seven_d_reset_label: None,
            updated_unix_ms: 200,
        });
        assert_eq!(
            ledger.apply_explicit_usage("sess-pi", null_usage, true),
            Ok(ExplicitUsageOutcome::Applied { changed: true })
        );
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), None);
        assert_eq!(
            ledger
                .explicit_telemetry("sess-pi")
                .and_then(SessionTelemetry::effective_ctx_pct),
            None,
            "direct SessionTelemetry::effective_ctx_pct must also not resurrect ctx_pct: null"
        );
        assert_eq!(
            ledger
                .explicit_telemetry("sess-pi")
                .and_then(|t| t.tokens)
                .and_then(|tok| tok.input),
            Some(1_200)
        );
        assert_eq!(
            ledger
                .explicit_telemetry("sess-pi")
                .and_then(|t| t.quota.as_ref())
                .and_then(|q| q.five_h_reset_label.as_deref()),
            Some("in 2h")
        );
        assert_eq!(
            ledger
                .explicit_telemetry("sess-pi")
                .and_then(|t| t.quota.as_ref())
                .and_then(|q| q.pace_delta_pct),
            Some(-4)
        );
        assert!(ledger
            .telemetry_slot("sess-pi")
            .is_some_and(TelemetrySlot::is_explicit_ctx_cleared));

        // Layer A, fallback setter, and Layer B ticks cannot resurrect `ctx_pct`.
        assert!(!ledger.record_layer_a_ctx("sess-pi", 88, 13_000));
        assert!(!ledger.set_fallback_ctx_pct("sess-pi", 88));
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-pi",
                LayerBProbe {
                    current_agent_slug: "pi",
                    probed_agent_profile: "claude",
                    probed_ctx_pct: Some(88),
                    now_ms: 14_000,
                },
                |_| Some(88),
            ),
            LayerBOutcome::IgnoredExplicitActive
        );
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), None);

        // Stale `updated_unix_ms` (<= 200) returns `IgnoredStale` cleanly.
        assert_eq!(
            ledger.apply_explicit_usage("sess-pi", explicit_telemetry("pi", Some(95), 150), false),
            Ok(ExplicitUsageOutcome::IgnoredStale)
        );
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), None);

        // Invalid explicit payload fails closed without wiping active explicit telemetry.
        let mut invalid_tele = explicit_telemetry("pi", Some(101), 300);
        invalid_tele.ctx_pct = Some(101);
        assert!(ledger
            .set_explicit_telemetry("sess-pi", invalid_tele, false)
            .is_err());
        assert!(ledger.has_explicit_telemetry("sess-pi"));

        // Explicit clear restores legacy fallback cleanly without leaking old explicit ctx_pct.
        assert!(ledger.clear_explicit_telemetry("sess-pi"));
        assert!(!ledger.has_explicit_telemetry("sess-pi"));
        assert_eq!(ledger.effective_ctx_pct("sess-pi"), None);
        Ok(())
    }

    #[test]
    fn ticket_479_custom_agent_pi_never_downgraded_to_shell()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-pi");

        // Even without explicit telemetry active, Layer B generic_shell never downgrades custom `pi`.
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-pi",
                LayerBProbe {
                    current_agent_slug: "pi",
                    probed_agent_profile: "generic_shell",
                    probed_ctx_pct: None,
                    now_ms: 1_000,
                },
                |_| None,
            ),
            LayerBOutcome::Applied {
                effective_agent: "pi".to_owned(),
                agent_changed: false,
                effective_ctx_pct: None,
                ctx_changed: false,
            }
        );

        // Overview downgrade guard also preserves custom `pi` (and explicit sessions).
        assert_eq!(
            ledger.resolve_overview_agent_profile("sess-pi", "pi", "generic_shell"),
            None
        );
        assert_eq!(
            ledger.resolve_overview_agent_profile("sess-pi", "pi", "shell"),
            None
        );
        assert_eq!(
            ledger.resolve_overview_agent_profile("sess-pi", "shell", "pi"),
            Some("pi".to_owned())
        );

        // While explicit telemetry is active, explicit `agent: "shell"` never downgrades `pi`.
        assert!(ledger.set_explicit_telemetry(
            "sess-pi",
            explicit_telemetry("shell", Some(20), 1),
            false
        )?);
        assert_eq!(
            ledger
                .telemetry_slot("sess-pi")
                .map(|s| s.effective_agent_slug("pi")),
            Some("pi".to_owned())
        );
        assert_eq!(
            ledger.resolve_overview_agent_profile("sess-pi", "shell", "shell"),
            None
        );
        Ok(())
    }

    #[test]
    fn ticket_400_layer_a_ttl_deterministic_and_clears_ctx_on_shell_transition() {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-a");
        ledger.mark_tracked("sess-b");

        assert!(ledger.record_layer_a_ctx("sess-a", 42, 10_000));
        assert_eq!(ledger.effective_ctx_pct("sess-a"), Some(42));
        assert_eq!(ledger.effective_ctx_pct("sess-b"), None);

        // At exact boundary `10_000 + 15_000 = 25_000`, Layer A is still fresh and blocks Layer B.
        assert!(ledger
            .telemetry_slot("sess-a")
            .is_some_and(|s| s.is_layer_a_ctx_fresh(25_000)));
        let mut footer_scans = 0usize;
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-a",
                LayerBProbe {
                    current_agent_slug: "claude",
                    probed_agent_profile: "claude",
                    probed_ctx_pct: Some(11),
                    now_ms: 25_000,
                },
                |_| {
                    footer_scans += 1;
                    Some(99)
                },
            ),
            LayerBOutcome::Applied {
                effective_agent: "claude".to_owned(),
                agent_changed: false,
                effective_ctx_pct: Some(42),
                ctx_changed: false,
            }
        );
        assert_eq!(footer_scans, 0, "fresh Layer A must not trigger footer scan");

        // Reverse timestamp (`now_ms < recorded_ms`) is NOT considered fresh.
        assert!(!ledger
            .telemetry_slot("sess-a")
            .is_some_and(|s| s.is_layer_a_ctx_fresh(9_999)));

        // At `25_001` (1ms past 15s TTL), Layer A expires and Layer B applies cleanly.
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-a",
                LayerBProbe {
                    current_agent_slug: "claude",
                    probed_agent_profile: "claude",
                    probed_ctx_pct: Some(19),
                    now_ms: 25_001,
                },
                |_| None,
            ),
            LayerBOutcome::Applied {
                effective_agent: "claude".to_owned(),
                agent_changed: false,
                effective_ctx_pct: Some(19),
                ctx_changed: true,
            }
        );
        assert_eq!(ledger.effective_ctx_pct("sess-a"), Some(19));

        // When Layer B reports `None` after TTL expiry, lazy live footer scan refreshes Layer A.
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-a",
                LayerBProbe {
                    current_agent_slug: "claude",
                    probed_agent_profile: "claude",
                    probed_ctx_pct: None,
                    now_ms: 50_000,
                },
                |canonical| {
                    assert_eq!(canonical, "claude");
                    footer_scans += 1;
                    Some(37)
                },
            ),
            LayerBOutcome::Applied {
                effective_agent: "claude".to_owned(),
                agent_changed: false,
                effective_ctx_pct: Some(37),
                ctx_changed: true,
            }
        );
        assert_eq!(footer_scans, 1);
        assert!(ledger
            .telemetry_slot("sess-a")
            .is_some_and(|s| s.is_layer_a_ctx_fresh(60_000)));

        // Transitioning `"claude"` -> `"shell"` clears `fallback_ctx_pct` even if a stale
        // `probed_ctx_pct: Some(37)` arrived alongside it!
        assert_eq!(
            ledger.apply_layer_b_probe(
                "sess-a",
                LayerBProbe {
                    current_agent_slug: "claude",
                    probed_agent_profile: "shell",
                    probed_ctx_pct: Some(37),
                    now_ms: 60_500,
                },
                |_| Some(37),
            ),
            LayerBOutcome::Applied {
                effective_agent: "shell".to_owned(),
                agent_changed: true,
                effective_ctx_pct: None,
                ctx_changed: true,
            }
        );
        assert_eq!(ledger.effective_ctx_pct("sess-a"), None);
        assert_eq!(ledger.effective_ctx_pct("sess-b"), None);
    }

    #[test]
    fn ticket_480_vt_telemetry_orthogonal_and_bulk_clear_and_fallback_helpers()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("sess-vt");

        // In-band VT telemetry does NOT disable Layer B fallback and counts toward has_any_telemetry.
        let vt = SessionVtTelemetry {
            attention_kind: Some(OscProgramStatusKind::Permission),
            attention_message: Some("Approve command".to_owned()),
            progress: Some(45),
            resume_id: Some("res-480".to_owned()),
        };
        assert!(!ledger.has_any_telemetry());
        assert!(ledger.set_vt_telemetry("sess-vt", vt.clone()));
        assert!(ledger.has_any_telemetry());
        assert_eq!(ledger.vt_telemetry("sess-vt"), Some(&vt));
        assert!(!ledger.has_explicit_telemetry("sess-vt"));

        // Direct fallback ctx_pct setter/clearer does not stamp layer_a_ctx_ms.
        assert!(ledger.set_fallback_ctx_pct("sess-vt", 28));
        assert_eq!(ledger.effective_ctx_pct("sess-vt"), Some(28));
        assert!(!ledger
            .telemetry_slot("sess-vt")
            .is_some_and(|s| s.is_layer_a_ctx_fresh(1_000)));
        assert!(ledger.clear_fallback_ctx_pct("sess-vt"));
        assert_eq!(ledger.effective_ctx_pct("sess-vt"), None);

        // `clear_layer_a_ctx` expires freshness without touching explicit telemetry.
        assert!(ledger.record_layer_a_ctx("sess-vt", 33, 5_000));
        assert!(ledger.clear_layer_a_ctx("sess-vt"));
        assert!(!ledger
            .telemetry_slot("sess-vt")
            .is_some_and(|s| s.is_layer_a_ctx_fresh(5_000)));

        // Status precedence: explicit VT OSC 7501 status > explicit ptyd.telemetry status.
        let mut tele = explicit_telemetry("claude", Some(50), 10);
        tele.status = Some(OscProgramStatusState::Working);
        assert!(ledger.set_explicit_telemetry("sess-vt", tele, false)?);
        assert_eq!(
            ledger
                .telemetry_slot("sess-vt")
                .and_then(TelemetrySlot::effective_explicit_status),
            Some(SessionStatus::Running)
        );
        assert!(ledger.set_explicit_vt_status("sess-vt", Some(OscProgramStatusState::Blocked)));
        assert_eq!(
            ledger
                .telemetry_slot("sess-vt")
                .and_then(TelemetrySlot::effective_explicit_status),
            Some(SessionStatus::NeedsAttention)
        );
        assert!(ledger.set_explicit_vt_status("sess-vt", Some(OscProgramStatusState::Clear)));
        assert_eq!(
            ledger
                .telemetry_slot("sess-vt")
                .and_then(TelemetrySlot::effective_explicit_status),
            Some(SessionStatus::Running)
        );

        // Bulk clear frees untracked explicit telemetry entries while preserving VT-only telemetry.
        assert!(ledger.set_explicit_telemetry(
            "orphan-exp",
            explicit_telemetry("pi", Some(40), 20),
            false
        )?);
        assert_eq!(ledger.untracked_count(), 1);
        let mut ids = ledger.explicit_telemetry_session_ids();
        ids.sort();
        assert_eq!(ids, vec!["orphan-exp".to_owned(), "sess-vt".to_owned()]);
        let mut cleared = ledger.clear_all_explicit_telemetry();
        cleared.sort();
        assert_eq!(cleared, vec!["orphan-exp".to_owned(), "sess-vt".to_owned()]);
        assert_eq!(ledger.untracked_count(), 0);
        assert!(ledger.has_any_telemetry(), "VT telemetry still present");
        assert!(ledger.set_vt_telemetry("sess-vt", SessionVtTelemetry::default()));
        assert!(!ledger.has_any_telemetry());
        Ok(())
    }

    // -------------------------------------------------------------------------
    // #450, #455 Atomic rekey (including early-telemetry merge), remove, retain_live
    // -------------------------------------------------------------------------

    #[test]
    fn ticket_450_atomic_rekey_migrates_all_state_and_merges_early_untracked_telemetry()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("ui-temp-1");
        let _ = ledger.record_osc7_cwd("ui-temp-1", "/workspace/project");
        let mut tele = explicit_telemetry("pi", Some(64), 400);
        tele.status = Some(OscProgramStatusState::Working);
        assert!(ledger.set_explicit_telemetry("ui-temp-1", tele, false)?);
        let vt = SessionVtTelemetry {
            progress: Some(80),
            resume_id: Some("tok-450".to_owned()),
            ..SessionVtTelemetry::default()
        };
        assert!(ledger.set_vt_telemetry("ui-temp-1", vt.clone()));
        assert!(ledger.set_explicit_vt_status("ui-temp-1", Some(OscProgramStatusState::Blocked)));
        assert!(ledger.set_needs_attention("ui-temp-1", true));
        assert!(ledger.set_last_emitted_status("ui-temp-1", Some(SessionStatus::Running)));

        // Fail-closed: invalid target ID leaves old_id untouched.
        assert!(!ledger.rekey("ui-temp-1", "pty\u{202E}bad"));
        assert!(!ledger.rekey("ui-temp-1", "pty\x00bad"));
        assert!(!ledger.rekey("ui-temp-1", "ui-temp-1"));
        assert!(ledger.cwd_slot("ui-temp-1").is_some_and(CwdSlot::is_osc7_owned));

        // Fail-closed: colliding tracked target ID leaves both entries untouched.
        ledger.mark_tracked("existing-pty");
        let _ = ledger.record_osc7_cwd("existing-pty", "/workspace/other");
        assert!(!ledger.rekey("ui-temp-1", "existing-pty"));
        assert_eq!(ledger.cwd("ui-temp-1"), Some(Path::new("/workspace/project")));
        assert_eq!(ledger.cwd("existing-pty"), Some(Path::new("/workspace/other")));

        // Atomic rekey moves every single field cleanly.
        assert!(ledger.rekey("ui-temp-1", "pty-real-450"));
        assert!(ledger.cwd_slot("ui-temp-1").is_none());
        assert!(ledger.telemetry_slot("ui-temp-1").is_none());
        assert!(ledger.is_tracked("pty-real-450"));
        assert!(ledger
            .cwd_slot("pty-real-450")
            .is_some_and(CwdSlot::is_osc7_owned));
        assert_eq!(
            ledger.cwd("pty-real-450"),
            Some(Path::new("/workspace/project"))
        );
        assert_eq!(ledger.effective_ctx_pct("pty-real-450"), Some(64));
        assert_eq!(ledger.vt_telemetry("pty-real-450"), Some(&vt));
        let slot = ledger
            .telemetry_slot("pty-real-450")
            .ok_or("missing rekeyed telemetry slot")?;
        assert_eq!(slot.explicit_vt_status(), Some(OscProgramStatusState::Blocked));
        assert!(slot.needs_attention());
        assert_eq!(slot.last_emitted_status(), Some(SessionStatus::Running));

        // Optimistic tracked session rekeying onto a target with early-arriving untracked
        // explicit telemetry merges cleanly without losing CWD or early telemetry (#531).
        ledger.mark_tracked("ui-opt-2");
        let _ = ledger.seed_cwd("ui-opt-2", "/workspace/new-sess");
        assert!(ledger.set_explicit_telemetry(
            "pty-early-2",
            explicit_telemetry("pi", Some(22), 500),
            false
        )?);
        assert!(!ledger.is_tracked("pty-early-2"));
        assert!(ledger.rekey("ui-opt-2", "pty-early-2"));
        assert!(ledger.is_tracked("pty-early-2"));
        assert_eq!(
            ledger.cwd("pty-early-2"),
            Some(Path::new("/workspace/new-sess"))
        );
        assert_eq!(ledger.effective_ctx_pct("pty-early-2"), Some(22));

        // Atomic remove clears everything for the rekeyed ID.
        assert!(ledger.remove("pty-real-450"));
        assert!(ledger.cwd_slot("pty-real-450").is_none());
        assert!(ledger.telemetry_slot("pty-real-450").is_none());
        assert!(!ledger.remove("pty-real-450"));
        Ok(())
    }

    #[test]
    fn ticket_455_retain_live_prunes_dead_sessions_and_preserves_print_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ledger = SessionLedger::new();
        ledger.mark_tracked("live-1");
        ledger.mark_tracked("dead-1");
        ledger.mark_tracked("print:bambu-a1");

        let _ = ledger.record_osc7_cwd("live-1", "/workspace/live");
        assert!(ledger.set_explicit_telemetry(
            "live-1",
            explicit_telemetry("claude", Some(45), 1),
            false
        )?);
        let _ = ledger.record_osc7_cwd("dead-1", "/workspace/dead");
        assert!(ledger.set_explicit_telemetry(
            "dead-1",
            explicit_telemetry("pi", Some(88), 2),
            false
        )?);
        let _ = ledger.seed_cwd("print:bambu-a1", "local:print");
        assert!(ledger.set_last_emitted_status("print:bambu-a1", Some(SessionStatus::Running)));
        assert!(ledger.set_explicit_telemetry(
            "orphan-dead",
            explicit_telemetry("codex", Some(12), 3),
            false
        )?);

        // Refresh reports only `live-1` (plus an invalid ID that must be ignored) while
        // `print:bambu-a1` is passed in `print_ids`.
        let pruned = ledger.retain_live(["live-1", "bad\u{202E}id"], ["print:bambu-a1"]);
        assert_eq!(pruned, 2, "must prune both dead-1 and orphan-dead");

        assert!(ledger.cwd_slot("dead-1").is_none());
        assert!(ledger.telemetry_slot("dead-1").is_none());
        assert!(ledger.telemetry_slot("orphan-dead").is_none());
        assert!(ledger.cwd_slot("bad\u{202E}id").is_none());

        assert_eq!(ledger.cwd("live-1"), Some(Path::new("/workspace/live")));
        assert_eq!(ledger.effective_ctx_pct("live-1"), Some(45));
        assert_eq!(ledger.cwd("print:bambu-a1"), Some(Path::new("local:print")));
        assert_eq!(
            ledger
                .telemetry_slot("print:bambu-a1")
                .and_then(TelemetrySlot::last_emitted_status),
            Some(SessionStatus::Running)
        );
        assert!(ledger.is_tracked("print:bambu-a1"));
        Ok(())
    }
}
