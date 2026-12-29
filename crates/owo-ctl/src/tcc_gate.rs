//! Pure (zero-I/O) macOS TCC protected-folder path classifier and fail-closed per-scope
//! circuit breaker (`TccScopeGate`) shared by `owo-mux`, `owo-authd`, and `owo-ptyd`.
//!
//! Strictly Zone B1 & `ADR-0002` compliant:
//! - Performs ZERO filesystem syscalls (never imports `std::fs`).
//! - Contains ZERO hardcoded personal/machine path literals.
//! - Fails closed whenever `!dr_stable`, unapproved/denied/not_determined/restricted permission,
//!   or `EPERM` (`ErrorKind::PermissionDenied`) is observed, unlocking only on explicit user unlock.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Shared TCC wire helpers, bundle aliases, why-copy, and Fleet Health aggregation.
#[path = "permissions.rs"]
pub mod permissions;

/// Canonical macOS TCC protected-folder scope classified purely from path structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccProtectedFolder {
    None,
    Documents,
    Downloads,
    Desktop,
    RemovableVolumes,
    NetworkVolumes,
}

impl TccProtectedFolder {
    /// Returns `true` when this variant represents a macOS TCC-protected folder scope.
    #[must_use]
    pub const fn is_protected(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Canonical `owo-authd` permission slug for this folder scope.
    #[must_use]
    pub const fn permission_slug(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Documents => Some("documents_folder"),
            Self::Downloads => Some("downloads_folder"),
            Self::Desktop => Some("desktop_folder"),
            Self::RemovableVolumes => Some("removable_volumes"),
            Self::NetworkVolumes => Some("network_volumes"),
        }
    }

    /// Plain-English macOS folder label for UI status banners and guided unlock prompts.
    #[must_use]
    pub const fn display_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Documents => Some("Documents"),
            Self::Downloads => Some("Downloads"),
            Self::Desktop => Some("Desktop"),
            Self::RemovableVolumes => Some("Removable Volumes"),
            Self::NetworkVolumes => Some("Network Volumes"),
        }
    }

    /// Parses a canonical or short folder permission slug into a [`TccProtectedFolder`].
    #[must_use]
    pub fn from_permission_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "documents" | "documents_folder" => Some(Self::Documents),
            "downloads" | "downloads_folder" => Some(Self::Downloads),
            "desktop" | "desktop_folder" => Some(Self::Desktop),
            "removable_volumes" | "removable" => Some(Self::RemovableVolumes),
            "network_volumes" | "network" => Some(Self::NetworkVolumes),
            _ => None,
        }
    }

    /// Purely classifies `path` using the process `$HOME` environment variable (zero FS syscalls).
    #[must_use]
    pub fn classify(path: &Path) -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::classify_with_home(path, home.as_deref())
    }

    /// Purely classifies `path` against an explicit `home` directory with ZERO filesystem syscalls.
    #[must_use]
    pub fn classify_with_home(path: &Path, home: Option<&Path>) -> Self {
        let Some(norm_path) = lexical_components_if_absolute(path) else {
            return Self::None;
        };

        // Strip macOS firmlink data-volume prefix (`System` / `Volumes` / `Data`) and `/private`
        // alias purely lexically (zero FS syscalls) so canonicalized paths match `$HOME` & mounts.
        fn strip_macos_prefixes(parts: &[String]) -> &[String] {
            let parts = match parts {
                [a, b, c, rest @ ..]
                    if a.eq_ignore_ascii_case("System")
                        && b.eq_ignore_ascii_case("Volumes")
                        && c.eq_ignore_ascii_case("Data") =>
                {
                    rest
                }
                other => other,
            };
            match parts {
                [p, rest @ ..] if p.eq_ignore_ascii_case("private") => rest,
                other => other,
            }
        }
        let effective = strip_macos_prefixes(&norm_path);

        if let Some(home_parts_raw) = home.and_then(lexical_components_if_absolute) {
            let home_parts = strip_macos_prefixes(&home_parts_raw);
            if !home_parts.is_empty()
                && effective.len() > home_parts.len()
                && effective[..home_parts.len()]
                    .iter()
                    .zip(home_parts.iter())
                    .all(|(p, h)| p.eq_ignore_ascii_case(h))
            {
                let child = effective[home_parts.len()].as_str();
                if child.eq_ignore_ascii_case("Documents") {
                    return Self::Documents;
                }
                if child.eq_ignore_ascii_case("Downloads") {
                    return Self::Downloads;
                }
                if child.eq_ignore_ascii_case("Desktop") {
                    return Self::Desktop;
                }
            }
        }

        if let [first, second, ..] = effective
            && !second.is_empty()
        {
            if first.eq_ignore_ascii_case("Volumes") {
                return Self::RemovableVolumes;
            }
            if first.eq_ignore_ascii_case("Network") || first.eq_ignore_ascii_case("net") {
                return Self::NetworkVolumes;
            }
        }

        Self::None
    }
}

/// Purely normalizes `.` and `..` segments on `path` without touching the filesystem.
#[must_use]
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    if let Some(parts) = lexical_components_if_absolute(path) {
        let mut out = PathBuf::from("/");
        for part in parts {
            out.push(part);
        }
        return out;
    }
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|p| p != "..") {
                    parts.pop();
                } else {
                    parts.push(std::ffi::OsString::from(".."));
                }
            }
            Component::Normal(seg) => parts.push(seg.to_os_string()),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    out
}

fn lexical_components_if_absolute(path: &Path) -> Option<Vec<String>> {
    if !path.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if !s.is_empty() {
                    parts.push(s.into_owned());
                }
            }
        }
    }
    Some(parts)
}

/// Normalized TCC permission status tracked per protected folder inside [`TccScopeGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccScopePermission {
    #[default]
    Unknown,
    Granted,
    Denied,
    NotDetermined,
    Restricted,
}

impl TccScopePermission {
    /// Parses a normalized status string from `permissions.local` / `auth.perm_list`.
    #[must_use]
    pub fn parse_status(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "granted" => Self::Granted,
            "denied" => Self::Denied,
            "not_determined" => Self::NotDetermined,
            "restricted" => Self::Restricted,
            _ => Self::Unknown,
        }
    }

    /// Strictness rank for fail-closed multi-bundle aggregation (higher wins).
    const fn restrictiveness_rank(self) -> u8 {
        match self {
            Self::Granted => 0,
            Self::Unknown => 1,
            Self::NotDetermined => 2,
            Self::Restricted => 3,
            Self::Denied => 4,
        }
    }
}

/// Fail-closed multi-bundle permission aggregator (most-restrictive wins):
/// `latched` > `Denied` > `Restricted` > `NotDetermined` > `Unknown` > `Granted`.
#[must_use]
pub fn aggregate_scope_permission(
    current: Option<(TccScopePermission, bool)>,
    next_perm: TccScopePermission,
    next_latched: bool,
) -> (TccScopePermission, bool) {
    match current {
        None => (next_perm, next_latched),
        Some((cur_perm, cur_latched)) => {
            let latched = cur_latched || next_latched;
            let perm = if next_perm.restrictiveness_rank() > cur_perm.restrictiveness_rank() {
                next_perm
            } else {
                cur_perm
            };
            (perm, latched)
        }
    }
}

/// Designated Requirement (DR) code-signing audit state tracked by [`TccScopeGate`].
///
/// Both [`Self::Unaudited`] and [`Self::Unstable`] fail closed on all protected folders so
/// background scans never probe protected directories without an affirmative stable signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccDrState {
    /// No verified code-signing DR audit has been recorded for this bundle yet (fail-closed).
    #[default]
    Unaudited,
    /// Code-signing DR was affirmatively audited stable (`dr_stable == true`).
    Stable,
    /// Code-signing DR was audited and found unstable, ad-hoc, or invalid (strictly fail-closed).
    Unstable,
}

/// Concrete reason why [`TccScopeGate`] blocked background access to a protected folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccGateBlockReason {
    /// Code-signing DR has not been audited yet (fail-closed until `auth.perm_audit` confirms stable).
    DrUnaudited,
    /// Code-signing DR was audited and failed stability verification (ad-hoc/invalid signature).
    DrUnstable,
    PermissionNotDetermined,
    PermissionDenied,
    PermissionRestricted,
    PermissionUnapproved,
    EpermLatched,
}

impl TccGateBlockReason {
    /// Canonical lowercase wire slug.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DrUnaudited => "dr_unaudited",
            Self::DrUnstable => "dr_unstable",
            Self::PermissionNotDetermined => "not_determined",
            Self::PermissionDenied => "denied",
            Self::PermissionRestricted => "restricted",
            Self::PermissionUnapproved => "unapproved",
            Self::EpermLatched => "eperm_latched",
        }
    }

    /// Parses a wire `tcc_reason` string into a [`TccGateBlockReason`].
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "dr_unaudited" => Self::DrUnaudited,
            "dr_unstable" => Self::DrUnstable,
            "not_determined" => Self::PermissionNotDetermined,
            "denied" => Self::PermissionDenied,
            "restricted" => Self::PermissionRestricted,
            "eperm_latched" => Self::EpermLatched,
            _ => Self::PermissionUnapproved,
        }
    }
}

/// Decision returned by [`TccScopeGate::check_path`] / [`TccScopeGate::gate_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccGateDecision {
    Allowed,
    Paused {
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    },
}

impl TccGateDecision {
    /// Returns `true` when background filesystem/process access is permitted.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// Returns `(folder, reason)` when access is paused.
    #[must_use]
    pub const fn paused_info(self) -> Option<(TccProtectedFolder, TccGateBlockReason)> {
        match self {
            Self::Allowed => None,
            Self::Paused { folder, reason } => Some((folder, reason)),
        }
    }
}

/// Returns `true` when an `io::Error` indicates macOS TCC / OS permission denial (`EPERM` / `EACCES`).
#[must_use]
pub fn is_permission_denied_io_error(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return code == libc::EPERM || code == libc::EACCES;
    }
    false
}

/// Returns `true` when a sanitized helper/subprocess error string indicates macOS TCC `EPERM`.
#[must_use]
pub fn is_permission_denied_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("operation not permitted") || lower.contains("permission denied")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScopeEntry {
    permission: TccScopePermission,
    eperm_latched: bool,
    user_unlocked: bool,
}

/// Per-scope fail-closed macOS TCC circuit breaker shared across background pollers.
///
/// Defaults fail-closed (`dr_state = TccDrState::Unaudited`) for protected folders until DR
/// stability and scope approval (or explicit user unlock) are confirmed. Unprotected paths
/// (`TccProtectedFolder::None`) are always allowed.
#[derive(Debug, Clone, Default)]
pub struct TccScopeGate {
    home_override: Option<PathBuf>,
    dr_state: TccDrState,
    scopes: BTreeMap<TccProtectedFolder, ScopeEntry>,
    paused_observed: BTreeSet<TccProtectedFolder>,
}

impl TccScopeGate {
    /// Creates a fail-closed gate (`dr_state = TccDrState::Unaudited`) classifying paths against `$HOME`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a gate with an explicit `home_override` (ideal for hermetic tests without env mutation).
    #[must_use]
    pub fn with_home(home_override: Option<PathBuf>) -> Self {
        Self {
            home_override,
            ..Self::default()
        }
    }

    /// Updates the optional home-directory override used for pure path classification.
    pub fn set_home_override(&mut self, home_override: Option<PathBuf>) {
        self.home_override = home_override;
    }

    /// Returns the tri-state Designated Requirement (DR) audit status.
    #[must_use]
    pub const fn dr_state(&self) -> TccDrState {
        self.dr_state
    }

    /// Returns whether code-signing Designated Requirement (DR) health is currently verified stable.
    #[must_use]
    pub const fn dr_stable(&self) -> bool {
        matches!(self.dr_state, TccDrState::Stable)
    }

    /// Updates the tri-state Designated Requirement (DR) status. Any non-`Stable` state
    /// (`Unaudited` or `Unstable`) immediately fails closed and clears ephemeral `user_unlocked` permits.
    pub fn set_dr_state(&mut self, state: TccDrState) {
        self.dr_state = state;
        if state != TccDrState::Stable {
            for entry in self.scopes.values_mut() {
                entry.user_unlocked = false;
            }
        }
    }

    /// Updates the Designated Requirement (DR) health flag. Setting `false` marks DR [`TccDrState::Unstable`]
    /// and immediately fails closed on all protected folders (clearing any ephemeral `user_unlocked` permits).
    pub fn set_dr_stable(&mut self, stable: bool) {
        self.set_dr_state(if stable {
            TccDrState::Stable
        } else {
            TccDrState::Unstable
        });
    }

    /// Purely classifies `path` using this gate's home configuration (zero FS syscalls).
    #[must_use]
    pub fn classify_path(&self, path: &Path) -> TccProtectedFolder {
        match self.home_override.as_deref() {
            Some(home) => TccProtectedFolder::classify_with_home(path, Some(home)),
            None => TccProtectedFolder::classify(path),
        }
    }

    /// Updates the known permission state for `folder`. Never silently clears a live `EPERM` latch
    /// (only [`Self::unlock_scope`] clears `eperm_latched`).
    pub fn set_scope_permission(
        &mut self,
        folder: TccProtectedFolder,
        permission: TccScopePermission,
    ) {
        if !folder.is_protected() {
            return;
        }
        let dr_stable = self.dr_stable();
        let entry = self.scopes.entry(folder).or_default();
        entry.permission = permission;
        match permission {
            TccScopePermission::Granted => {
                if dr_stable && !entry.eperm_latched {
                    self.paused_observed.remove(&folder);
                }
            }
            TccScopePermission::Denied
            | TccScopePermission::NotDetermined
            | TccScopePermission::Restricted => {
                entry.user_unlocked = false;
            }
            TccScopePermission::Unknown => {}
        }
    }

    /// Applies an aggregated `permissions.local` snapshot (`dr_state` + per-folder
    /// `(permission, latched)`) without letting stale periodic snapshots clobber an active
    /// explicit `user_unlocked` permit or silently unlatch a live `EPERM`.
    pub fn apply_permission_snapshot_with_dr_state(
        &mut self,
        dr_state: TccDrState,
        scopes: &BTreeMap<TccProtectedFolder, (TccScopePermission, bool)>,
    ) {
        self.set_dr_state(dr_state);
        for (&folder, &(perm, latched)) in scopes {
            if !folder.is_protected() {
                continue;
            }
            let entry = self.scopes.entry(folder).or_default();
            // Preserve an active explicit user unlock while awaiting the follow-up probe/report;
            // non-Stable DR already cleared `user_unlocked` in `set_dr_state` above.
            if entry.user_unlocked {
                if perm == TccScopePermission::Granted && !latched && !entry.eperm_latched {
                    entry.permission = TccScopePermission::Granted;
                    self.paused_observed.remove(&folder);
                }
                continue;
            }
            if latched {
                self.latch_eperm(folder);
            } else {
                self.set_scope_permission(folder, perm);
            }
        }
    }

    /// Applies an aggregated `permissions.local` snapshot (`dr_stable` + per-folder
    /// `(permission, latched)`), mapping `false` to [`TccDrState::Unstable`].
    pub fn apply_permission_snapshot(
        &mut self,
        dr_stable: bool,
        scopes: &BTreeMap<TccProtectedFolder, (TccScopePermission, bool)>,
    ) {
        self.apply_permission_snapshot_with_dr_state(
            if dr_stable {
                TccDrState::Stable
            } else {
                TccDrState::Unstable
            },
            scopes,
        );
    }

    /// Pure check returning whether background access to `folder` is currently permitted.
    #[must_use]
    pub fn check_folder(&self, folder: TccProtectedFolder) -> TccGateDecision {
        if !folder.is_protected() {
            return TccGateDecision::Allowed;
        }
        match self.dr_state {
            TccDrState::Unaudited => {
                return TccGateDecision::Paused {
                    folder,
                    reason: TccGateBlockReason::DrUnaudited,
                };
            }
            TccDrState::Unstable => {
                return TccGateDecision::Paused {
                    folder,
                    reason: TccGateBlockReason::DrUnstable,
                };
            }
            TccDrState::Stable => {}
        }
        let entry = self.scopes.get(&folder).copied().unwrap_or_default();
        if entry.eperm_latched {
            return TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::EpermLatched,
            };
        }
        match entry.permission {
            TccScopePermission::Granted => TccGateDecision::Allowed,
            TccScopePermission::Denied => TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::PermissionDenied,
            },
            TccScopePermission::NotDetermined => TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::PermissionNotDetermined,
            },
            TccScopePermission::Restricted => TccGateDecision::Paused {
                folder,
                reason: TccGateBlockReason::PermissionRestricted,
            },
            TccScopePermission::Unknown => {
                if entry.user_unlocked {
                    TccGateDecision::Allowed
                } else {
                    TccGateDecision::Paused {
                        folder,
                        reason: TccGateBlockReason::PermissionUnapproved,
                    }
                }
            }
        }
    }

    /// Pure check returning whether background access to `path` is currently permitted (zero FS I/O).
    #[must_use]
    pub fn check_path(&self, path: &Path) -> TccGateDecision {
        self.check_folder(self.classify_path(path))
    }

    /// Checks `path` and records any paused folder scope so UI/state surfaces can present a single
    /// one-click Unlock prompt for that exact folder.
    pub fn gate_path(&mut self, path: &Path) -> TccGateDecision {
        let decision = self.check_path(path);
        if let TccGateDecision::Paused { folder, .. } = decision {
            self.paused_observed.insert(folder);
        }
        decision
    }

    /// Latches `folder` closed after observing `EPERM` / `ErrorKind::PermissionDenied`.
    pub fn latch_eperm(&mut self, folder: TccProtectedFolder) {
        if !folder.is_protected() {
            return;
        }
        let entry = self.scopes.entry(folder).or_default();
        entry.eperm_latched = true;
        entry.user_unlocked = false;
        self.paused_observed.insert(folder);
    }

    /// Inspects an `io::Error` from accessing `path`; if it represents `EPERM` / `PermissionDenied`
    /// on a protected folder, latches that folder closed and returns `Some(folder)`.
    pub fn observe_io_error(
        &mut self,
        path: &Path,
        err: &std::io::Error,
    ) -> Option<TccProtectedFolder> {
        if !is_permission_denied_io_error(err) {
            return None;
        }
        let folder = self.classify_path(path);
        if folder.is_protected() {
            self.latch_eperm(folder);
            Some(folder)
        } else {
            None
        }
    }

    /// Inspects a helper/subprocess error message for `EPERM` / `Permission denied` on `path`;
    /// latches that protected folder closed and returns `Some(folder)`.
    pub fn observe_error_message(&mut self, path: &Path, msg: &str) -> Option<TccProtectedFolder> {
        if !is_permission_denied_message(msg) {
            return None;
        }
        let folder = self.classify_path(path);
        if folder.is_protected() {
            self.latch_eperm(folder);
            Some(folder)
        } else {
            None
        }
    }

    /// Records a successful read against `path` (promoting an unlocked scope when DR is healthy
    /// and no `EPERM` latch is active).
    pub fn observe_success(&mut self, path: &Path) {
        let folder = self.classify_path(path);
        if !folder.is_protected() || !self.dr_stable() {
            return;
        }
        let entry = self.scopes.entry(folder).or_default();
        if !entry.eperm_latched
            && (entry.user_unlocked || entry.permission == TccScopePermission::Granted)
        {
            entry.permission = TccScopePermission::Granted;
            self.paused_observed.remove(&folder);
        }
    }

    /// Explicitly resets/unlocks `folder` on a user-triggered unlock action.
    ///
    /// Fails closed (returns `false`) when `dr_state != TccDrState::Stable` (`Unaudited` or
    /// `Unstable`) or `folder == None` so an unaudited or unstable binary can never bypass the gate.
    pub fn unlock_scope(&mut self, folder: TccProtectedFolder) -> bool {
        if !folder.is_protected() || !self.dr_stable() {
            return false;
        }
        let entry = self.scopes.entry(folder).or_default();
        entry.eperm_latched = false;
        entry.user_unlocked = true;
        if matches!(
            entry.permission,
            TccScopePermission::Denied
                | TccScopePermission::NotDetermined
                | TccScopePermission::Restricted
        ) {
            entry.permission = TccScopePermission::Unknown;
        }
        self.paused_observed.remove(&folder);
        true
    }

    /// Returns all protected folder scopes that have been latched or observed paused and remain
    /// blocked right now.
    #[must_use]
    pub fn paused_scopes(&self) -> Vec<(TccProtectedFolder, TccGateBlockReason)> {
        let mut candidates: BTreeSet<TccProtectedFolder> = self.paused_observed.clone();
        for (&folder, entry) in &self.scopes {
            if entry.eperm_latched {
                candidates.insert(folder);
            }
        }
        candidates
            .into_iter()
            .filter_map(|folder| self.check_folder(folder).paused_info())
            .collect()
    }

    /// Returns canonical permission slugs (`documents_folder`, `downloads_folder`, `desktop_folder`,
    /// ...) for all currently paused/latched scopes.
    #[must_use]
    pub fn latched_folder_slugs(&self) -> Vec<&'static str> {
        self.paused_scopes()
            .into_iter()
            .filter_map(|(folder, _)| folder.permission_slug())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn fake_home() -> PathBuf {
        Path::new("/").join("home").join("alice")
    }

    #[test]
    fn pure_path_classifier_maps_home_folders_and_volumes_with_zero_io() {
        let home = fake_home();

        assert_eq!(
            TccProtectedFolder::classify_with_home(&home.join("Documents"), Some(&home)),
            TccProtectedFolder::Documents
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &home.join("Documents").join("workspace").join("owo-core"),
                Some(&home)
            ),
            TccProtectedFolder::Documents
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &home.join("documents").join("repo"),
                Some(&home)
            ),
            TccProtectedFolder::Documents
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &Path::new("/").join("Home").join("Alice").join("DOWNLOADS").join("archive"),
                Some(&home)
            ),
            TccProtectedFolder::Downloads
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &home.join("Desktop").join("notes"),
                Some(&home)
            ),
            TccProtectedFolder::Desktop
        );

        let escaped_into_desktop = home
            .join("Documents")
            .join("..")
            .join("Desktop")
            .join(".")
            .join("proj");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&escaped_into_desktop, Some(&home)),
            TccProtectedFolder::Desktop
        );
        let escaped_out_of_docs = home.join("Documents").join("..").join("code").join("repo");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&escaped_out_of_docs, Some(&home)),
            TccProtectedFolder::None
        );

        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &home.join("DocumentsExtra").join("repo"),
                Some(&home)
            ),
            TccProtectedFolder::None
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(&home.join(".owo").join("artifacts"), Some(&home)),
            TccProtectedFolder::None
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(Path::new("/tmp/workspace"), Some(&home)),
            TccProtectedFolder::None
        );

        let data_vol_docs = Path::new("/")
            .join("System")
            .join("Volumes")
            .join("Data")
            .join("home")
            .join("alice")
            .join("Documents")
            .join("repo");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&data_vol_docs, Some(&home)),
            TccProtectedFolder::Documents
        );
        let data_vol_unprotected = Path::new("/")
            .join("System")
            .join("Volumes")
            .join("Data")
            .join("home")
            .join("alice")
            .join("code");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&data_vol_unprotected, Some(&home)),
            TccProtectedFolder::None
        );
        let private_docs = Path::new("/")
            .join("private")
            .join("home")
            .join("alice")
            .join("Documents")
            .join("repo");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&private_docs, Some(&home)),
            TccProtectedFolder::Documents
        );
        let private_home = Path::new("/").join("private").join("home").join("alice");
        assert_eq!(
            TccProtectedFolder::classify_with_home(
                &home.join("Documents").join("repo"),
                Some(&private_home)
            ),
            TccProtectedFolder::Documents
        );

        let removable = Path::new("/").join("Volumes").join("ExternalSSD").join("repo");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&removable, Some(&home)),
            TccProtectedFolder::RemovableVolumes
        );
        let data_removable = Path::new("/")
            .join("System")
            .join("Volumes")
            .join("Data")
            .join("Volumes")
            .join("ExternalSSD");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&data_removable, None),
            TccProtectedFolder::RemovableVolumes
        );
        let volumes_root_only = Path::new("/").join("Volumes");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&volumes_root_only, Some(&home)),
            TccProtectedFolder::None
        );
        let network_share = Path::new("/").join("Network").join("nas").join("share");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&network_share, None),
            TccProtectedFolder::NetworkVolumes
        );
        let private_net = Path::new("/").join("private").join("net").join("fileserver");
        assert_eq!(
            TccProtectedFolder::classify_with_home(&private_net, None),
            TccProtectedFolder::NetworkVolumes
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(&Path::new("/").join("net"), None),
            TccProtectedFolder::None
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(&home.join("Documents"), None),
            TccProtectedFolder::None
        );
        assert_eq!(
            TccProtectedFolder::classify_with_home(Path::new("Documents/repo"), Some(&home)),
            TccProtectedFolder::None
        );
        assert_eq!(
            normalize_lexical_path(&home.join("Documents").join("..").join(".").join("code")),
            home.join("code")
        );
    }

    #[test]
    fn scope_gate_fails_closed_preserves_eperm_and_requires_explicit_unlock() {
        let home = fake_home();
        let docs_repo = home.join("Documents").join("workspace").join("repo");
        let downloads_repo = home.join("Downloads").join("pkg");
        let tmp_repo = PathBuf::from("/tmp/unprotected-repo");

        let mut gate = TccScopeGate::with_home(Some(home));
        assert_eq!(gate.dr_state(), TccDrState::Unaudited);
        assert!(!gate.dr_stable());
        assert_eq!(gate.check_path(&tmp_repo), TccGateDecision::Allowed);

        assert_eq!(
            gate.gate_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnaudited,
            }
        );
        assert!(!gate.unlock_scope(TccProtectedFolder::Documents));
        assert_eq!(gate.latched_folder_slugs(), vec!["documents_folder"]);

        gate.set_dr_state(TccDrState::Unstable);
        assert!(!gate.dr_stable());
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnstable,
            }
        );
        assert!(!gate.unlock_scope(TccProtectedFolder::Documents));

        gate.set_dr_stable(true);
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::PermissionUnapproved,
            }
        );
        gate.set_scope_permission(
            TccProtectedFolder::Documents,
            TccScopePermission::NotDetermined,
        );
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::PermissionNotDetermined,
            }
        );
        gate.set_scope_permission(
            TccProtectedFolder::Documents,
            TccScopePermission::Restricted,
        );
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::PermissionRestricted,
            }
        );
        gate.set_scope_permission(TccProtectedFolder::Documents, TccScopePermission::Denied);
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::PermissionDenied,
            }
        );

        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        assert_eq!(gate.check_path(&docs_repo), TccGateDecision::Allowed);
        assert_eq!(
            gate.check_path(&downloads_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Downloads,
                reason: TccGateBlockReason::PermissionUnapproved,
            }
        );

        // Stale periodic permission snapshot must not clobber active explicit unlock.
        let mut stale_snap = BTreeMap::new();
        stale_snap.insert(
            TccProtectedFolder::Documents,
            (TccScopePermission::NotDetermined, true),
        );
        gate.apply_permission_snapshot(true, &stale_snap);
        assert_eq!(gate.check_path(&docs_repo), TccGateDecision::Allowed);

        // Live EPERM immediately latches closed; stale Granted or observe_success cannot clear it.
        let eperm = io::Error::from_raw_os_error(libc::EPERM);
        assert_eq!(
            gate.observe_io_error(&docs_repo, &eperm),
            Some(TccProtectedFolder::Documents)
        );
        gate.set_scope_permission(TccProtectedFolder::Documents, TccScopePermission::Granted);
        gate.observe_success(&docs_repo);
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::EpermLatched,
            }
        );
        assert_eq!(gate.latched_folder_slugs(), vec!["documents_folder"]);

        assert!(gate.unlock_scope(TccProtectedFolder::Documents));
        assert_eq!(gate.check_path(&docs_repo), TccGateDecision::Allowed);
        gate.observe_success(&docs_repo);
        assert!(gate.paused_scopes().is_empty());

        gate.set_dr_stable(false);
        assert_eq!(
            gate.check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnstable,
            }
        );
    }

    #[test]
    fn fail_closed_aggregation_and_slug_roundtrips() {
        for (folder, slug) in [
            (TccProtectedFolder::Documents, "documents_folder"),
            (TccProtectedFolder::Downloads, "downloads_folder"),
            (TccProtectedFolder::Desktop, "desktop_folder"),
            (TccProtectedFolder::RemovableVolumes, "removable_volumes"),
            (TccProtectedFolder::NetworkVolumes, "network_volumes"),
        ] {
            assert_eq!(folder.permission_slug(), Some(slug));
            assert_eq!(TccProtectedFolder::from_permission_slug(slug), Some(folder));
        }
        assert_eq!(
            TccGateBlockReason::parse(Some("dr_unaudited")),
            TccGateBlockReason::DrUnaudited
        );
        assert_eq!(TccGateBlockReason::DrUnaudited.as_str(), "dr_unaudited");
        assert_eq!(
            TccGateBlockReason::parse(Some("dr_unstable")),
            TccGateBlockReason::DrUnstable
        );
        assert_eq!(
            TccGateBlockReason::parse(Some("eperm_latched")),
            TccGateBlockReason::EpermLatched
        );
        assert_eq!(
            TccScopePermission::parse_status("restricted"),
            TccScopePermission::Restricted
        );
        assert!(is_permission_denied_message("git: Operation not permitted"));
        assert!(is_permission_denied_message("Permission denied (os error 1)"));
        assert!(!is_permission_denied_message("not a git repository"));

        // Order-independent fail-closed aggregation: Denied/Latched beats Granted in either order.
        let a = aggregate_scope_permission(
            Some((TccScopePermission::Denied, false)),
            TccScopePermission::Granted,
            false,
        );
        let b = aggregate_scope_permission(
            Some((TccScopePermission::Granted, false)),
            TccScopePermission::Denied,
            false,
        );
        assert_eq!(a, (TccScopePermission::Denied, false));
        assert_eq!(b, (TccScopePermission::Denied, false));
        let c = aggregate_scope_permission(
            Some((TccScopePermission::Unknown, true)),
            TccScopePermission::Granted,
            false,
        );
        assert_eq!(c, (TccScopePermission::Unknown, true));
    }
}
