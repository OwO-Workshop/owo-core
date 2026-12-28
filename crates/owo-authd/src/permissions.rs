//! Unified macOS TCC Permissions Registry, offline `Security.framework` Designated
//! Requirement (DR) Auditor, and display-blind System Settings deep-link guide for `owo-authd`.
//!
//! Strictly Zone B1 zero-network: all `Security.framework` calls pass `kSecCSNoNetworkAccess`
//! and zero HTTP crates or network sockets exist anywhere in this module.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use owo_ctl::{bytes_to_lower_hex, sha256_hex};
use serde::{Deserialize, Serialize};

use crate::error::AuthError;
use crate::secret_guard::reject_raw_credentials;

/// Reserved permission slug populated by `auth.perm_audit` representing bundle DR stability.
/// Rejected by `auth.perm_report` so callers cannot spoof DR audit results.
pub const CODE_SIGNING_PERMISSION_ID: &str = "code_signing";

/// Retained `StateTable` key published by `owo-authd` under `service_id = "auth"`.
pub const STATE_KEY_PERMISSIONS_LOCAL: &str = "permissions.local";

/// Canonical `permissions.local` / `auth.perm_list` schema version.
pub(crate) const PERMISSIONS_REGISTRY_SCHEMA_VERSION: u32 = 1;

/// Environment variable overriding `/Applications` + `~/Applications` bundle discovery.
/// An explicitly empty value (`OWO_APP_BUNDLE_DIRS=""`) disables host scanning for hermetic CI.
const OWO_APP_BUNDLE_DIRS_ENV: &str = "OWO_APP_BUNDLE_DIRS";

/// Optional environment variable overriding `$OWO_HOME/global/releases/current` daemon discovery.
/// An explicitly empty value disables release-daemon scanning.
const OWO_RELEASE_CURRENT_DIR_ENV: &str = "OWO_RELEASE_CURRENT_DIR";

/// Maximum entries accepted in a single `auth.perm_report` batch.
const MAX_PERM_REPORT_BATCH: usize = 32;

/// Maximum bundle/daemon paths accepted in a single `auth.perm_audit` call.
pub(crate) const MAX_PERM_AUDIT_BUNDLES: usize = 64;

/// Normalized macOS TCC / code-signing status stored in `host_permissions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccStatus {
    Granted,
    Denied,
    NotDetermined,
    Restricted,
    Unknown,
}

impl TccStatus {
    /// Canonical lowercase wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::NotDetermined => "not_determined",
            Self::Restricted => "restricted",
            Self::Unknown => "unknown",
        }
    }
}

impl FromStr for TccStatus {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "granted" => Ok(Self::Granted),
            "denied" => Ok(Self::Denied),
            "not_determined" => Ok(Self::NotDetermined),
            "restricted" => Ok(Self::Restricted),
            "unknown" => Ok(Self::Unknown),
            other => Err(AuthError::InvalidParams(format!(
                "invalid permission status '{other}'; expected one of: granted, denied, not_determined, restricted, unknown"
            ))),
        }
    }
}

/// Persisted `host_permissions` row in `authd.db` v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPermissionRecord {
    pub host_id: String,
    pub bundle_id: String,
    pub permission: String,
    pub status: TccStatus,
    pub dr_stable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dr_fingerprint: Option<String>,
    pub updated_at_unix_ms: u64,
}

/// Static catalog entry describing a canonical macOS permission and its System Settings deep link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PermissionGuideMeta {
    pub id: &'static str,
    pub label: &'static str,
    pub settings_url: &'static str,
    pub settings_pane: &'static str,
    pub requires_app_restart: bool,
}

/// Canonical macOS permissions catalog supported by `owo-authd`.
const PERMISSION_CATALOG: &[PermissionGuideMeta] = &[
    PermissionGuideMeta {
        id: "accessibility",
        label: "Accessibility",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        settings_pane: "Privacy & Security -> Accessibility",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "input_monitoring",
        label: "Input Monitoring",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
        settings_pane: "Privacy & Security -> Input Monitoring",
        requires_app_restart: true,
    },
    PermissionGuideMeta {
        id: "microphone",
        label: "Microphone",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        settings_pane: "Privacy & Security -> Microphone",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "speech_recognition",
        label: "Speech Recognition",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition",
        settings_pane: "Privacy & Security -> Speech Recognition",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "screen_recording",
        label: "Screen & System Audio Recording",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        settings_pane: "Privacy & Security -> Screen & System Audio Recording",
        requires_app_restart: true,
    },
    PermissionGuideMeta {
        id: "camera",
        label: "Camera",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
        settings_pane: "Privacy & Security -> Camera",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "automation",
        label: "Automation",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation",
        settings_pane: "Privacy & Security -> Automation",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "full_disk_access",
        label: "Full Disk Access",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles",
        settings_pane: "Privacy & Security -> Full Disk Access",
        requires_app_restart: true,
    },
    PermissionGuideMeta {
        id: "local_network",
        label: "Local Network",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork",
        settings_pane: "Privacy & Security -> Local Network",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "bluetooth",
        label: "Bluetooth",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_Bluetooth",
        settings_pane: "Privacy & Security -> Bluetooth",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "notifications",
        label: "Notifications",
        settings_url: "x-apple.systempreferences:com.apple.Notifications-Settings.extension",
        settings_pane: "Notifications",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "documents_folder",
        label: "Documents Folder",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        settings_pane: "Privacy & Security -> Files & Folders",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "downloads_folder",
        label: "Downloads Folder",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        settings_pane: "Privacy & Security -> Files & Folders",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "desktop_folder",
        label: "Desktop Folder",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        settings_pane: "Privacy & Security -> Files & Folders",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "removable_volumes",
        label: "Removable Volumes",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        settings_pane: "Privacy & Security -> Files & Folders",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "network_volumes",
        label: "Network Volumes",
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        settings_pane: "Privacy & Security -> Files & Folders",
        requires_app_restart: false,
    },
    PermissionGuideMeta {
        id: "developer_tools",
        label: "Developer Tools",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy_DevTools",
        settings_pane: "Privacy & Security -> Developer Tools",
        requires_app_restart: true,
    },
    PermissionGuideMeta {
        id: CODE_SIGNING_PERMISSION_ID,
        label: "Code Signing (Designated Requirement)",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy",
        settings_pane: "Privacy & Security",
        requires_app_restart: false,
    },
];

fn lookup_permission_meta(permission: &str) -> Option<&'static PermissionGuideMeta> {
    PERMISSION_CATALOG.iter().find(|meta| meta.id == permission)
}

fn app_display_name(bundle_id: &str) -> String {
    match bundle_id {
        "dev.owo.mux" => "OwO Mux".to_owned(),
        "dev.owo.speak" | "dev.owo-workshop.owo-speak" => "OwO Speak".to_owned(),
        "dev.owo.macros" | "dev.owo.macrosd" => "OwO Macros".to_owned(),
        "dev.owo.hardware" | "dev.owo.hw-broker" => "OwO Hardware".to_owned(),
        "dev.owo.print" | "dev.owo.printd" => "OwO Print".to_owned(),
        "dev.owo.frame" => "OwO Frame".to_owned(),
        "dev.owo.buddy" => "OwO Buddy".to_owned(),
        "dev.owo.ptyd" => "OwO Pty".to_owned(),
        "dev.owo.authd" => "owo-authd".to_owned(),
        "dev.owo.auth-probe" => "owo-auth-probe".to_owned(),
        "dev.owo.owod" => "owod".to_owned(),
        "dev.owo.buddyd" => "owo-buddyd".to_owned(),
        "dev.owo.stats" => "owo-stats".to_owned(),
        "dev.owo.ssh-bridge" => "owo-ssh-bridge".to_owned(),
        "dev.owo.updater" => "owo-updater".to_owned(),
        other => other.to_owned(),
    }
}

/// Returns `true` when `bundle_id` identifies an OwO bare daemon binary.
#[must_use]
pub(crate) fn is_bare_daemon_bundle_id(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "dev.owo.ptyd"
            | "dev.owo.authd"
            | "dev.owo.auth-probe"
            | "dev.owo.owod"
            | "dev.owo.buddyd"
            | "dev.owo.hw-broker"
            | "dev.owo.stats"
            | "dev.owo.ssh-bridge"
            | "dev.owo.updater"
    )
}

/// Returns `true` when `path` targets a bare executable rather than a `.app` bundle.
#[must_use]
pub(crate) fn is_bare_daemon_path(path: &Path) -> bool {
    !path
        .components()
        .any(|c| c.as_os_str().to_string_lossy().ends_with(".app"))
}

/// Maps known bare OwO daemon executable names to canonical reverse-DNS bundle identifiers.
#[must_use]
fn canonical_daemon_bundle_id_for_stem(stem: &str) -> Option<&'static str> {
    match stem {
        "owod" => Some("dev.owo.owod"),
        "owo-ptyd" => Some("dev.owo.ptyd"),
        "owo-authd" => Some("dev.owo.authd"),
        "owo-auth-probe" => Some("dev.owo.auth-probe"),
        "owo-buddyd" => Some("dev.owo.buddyd"),
        "owo-hw-broker" => Some("dev.owo.hw-broker"),
        "owo-stats" => Some("dev.owo.stats"),
        "owo-ssh-bridge" => Some("dev.owo.ssh-bridge"),
        "owo-updater" => Some("dev.owo.updater"),
        "owo-mux" => Some("dev.owo.mux"),
        "owo-speak" => Some("dev.owo.speak"),
        "owo-macros" | "owo-macrosd" => Some("dev.owo.macros"),
        "owo-print" => Some("dev.owo.print"),
        "owo-frame" => Some("dev.owo.frame"),
        "owo-buddy" => Some("dev.owo.buddy"),
        "owo" => Some("dev.owo.cli"),
        _ => None,
    }
}

/// Validates a reverse-DNS bundle identifier (e.g. `dev.owo.mux`).
pub(crate) fn validate_bundle_id(bundle_id: &str) -> Result<(), AuthError> {
    let bytes = bundle_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(AuthError::InvalidParams(
            "bundle_id length must be 1..=128 bytes".to_owned(),
        ));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(AuthError::InvalidParams(format!(
            "bundle_id '{bundle_id}' must start with an ASCII letter or digit"
        )));
    }
    if !bundle_id.contains('.')
        || bundle_id.ends_with('.')
        || bundle_id.contains("..")
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(AuthError::InvalidParams(format!(
            "bundle_id '{bundle_id}' must be a valid reverse-DNS bundle identifier"
        )));
    }
    reject_raw_credentials("bundle_id", bundle_id)?;
    Ok(())
}

/// Validates a canonical permission identifier. When `allow_code_signing` is `false`
/// (e.g. `auth.perm_report`), rejects `code_signing` so callers cannot spoof audit results.
pub(crate) fn validate_permission_id(
    permission: &str,
    allow_code_signing: bool,
) -> Result<&'static PermissionGuideMeta, AuthError> {
    if !allow_code_signing && permission == CODE_SIGNING_PERMISSION_ID {
        return Err(AuthError::InvalidParams(
            "permission 'code_signing' is owned by auth.perm_audit and cannot be reported via auth.perm_report"
                .to_owned(),
        ));
    }
    lookup_permission_meta(permission).ok_or_else(|| {
        let allowed: Vec<&str> = PERMISSION_CATALOG
            .iter()
            .filter(|m| allow_code_signing || m.id != CODE_SIGNING_PERMISSION_ID)
            .map(|m| m.id)
            .collect();
        AuthError::InvalidParams(format!(
            "unknown permission '{permission}'; expected one of: {}",
            allowed.join(", ")
        ))
    })
}

/// Validates a persisted DR fingerprint string.
pub(crate) fn validate_dr_fingerprint(fingerprint: &str) -> Result<(), AuthError> {
    if fingerprint.is_empty() || fingerprint.len() > 128 {
        return Err(AuthError::InvalidParams(
            "dr_fingerprint length must be 1..=128 bytes".to_owned(),
        ));
    }
    if !fingerprint
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_'))
    {
        return Err(AuthError::InvalidParams(
            "dr_fingerprint contains forbidden characters".to_owned(),
        ));
    }
    reject_raw_credentials("dr_fingerprint", fingerprint)?;
    Ok(())
}

/// Validates an optional Apple Team ID (`subject.OU`) filter.
pub(crate) fn validate_team_id(team_id: &str) -> Result<(), AuthError> {
    if team_id.is_empty()
        || team_id.len() > 32
        || !team_id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(AuthError::InvalidParams(format!(
            "expected_team_id '{team_id}' must be 1..=32 ASCII alphanumeric characters"
        )));
    }
    Ok(())
}

/// Validates an explicit `.app` bundle path passed to `auth.perm_audit`.
/// Rejects trailing slashes so POSIX `lstat` cannot silently dereference a symlinked bundle.
pub(crate) fn validate_bundle_path(raw: &str) -> Result<PathBuf, AuthError> {
    if raw.is_empty() || raw.len() > 1024 {
        return Err(AuthError::InvalidParams(
            "bundle path length must be 1..=1024 bytes".to_owned(),
        ));
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AuthError::InvalidParams(
            "bundle path must not contain control characters".to_owned(),
        ));
    }
    if raw.len() > 1 && raw.ends_with('/') {
        return Err(AuthError::InvalidParams(format!(
            "bundle path '{raw}' must not end with a trailing '/'"
        )));
    }
    reject_raw_credentials("bundle_path", raw)?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(AuthError::InvalidParams(format!(
            "bundle path '{raw}' must be an absolute path"
        )));
    }
    if raw.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(AuthError::InvalidParams(format!(
            "bundle path '{raw}' must not contain '.' or '..' segments"
        )));
    }
    Ok(path)
}

/// Canonical `items[]` entry returned by `auth.perm_list`, `auth.perm_report`, and `auth.perm_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPermissionItem {
    pub host_id: String,
    pub bundle_id: String,
    pub app_name: String,
    pub id: String,
    pub permission: String,
    pub label: String,
    pub status: TccStatus,
    pub dr_stable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dr_fingerprint: Option<String>,
    pub settings_url: String,
    pub updated_at_unix_ms: u64,
}

impl HostPermissionItem {
    /// Builds a canonical API item from a persisted [`HostPermissionRecord`].
    #[must_use]
    pub fn from_record(rec: HostPermissionRecord) -> Self {
        let meta = lookup_permission_meta(&rec.permission);
        let label = meta.map_or_else(|| rec.permission.clone(), |m| m.label.to_owned());
        let settings_url = meta
            .map_or(
                "x-apple.systempreferences:com.apple.preference.security?Privacy",
                |m| m.settings_url,
            )
            .to_owned();
        let app_name = app_display_name(&rec.bundle_id);
        Self {
            host_id: rec.host_id,
            bundle_id: rec.bundle_id,
            app_name,
            id: rec.permission.clone(),
            permission: rec.permission,
            label,
            status: rec.status,
            dr_stable: rec.dr_stable,
            dr_fingerprint: rec.dr_fingerprint,
            settings_url,
            updated_at_unix_ms: rec.updated_at_unix_ms,
        }
    }
}

/// Returns `true` when a persisted row indicates a broken or unstable Designated Requirement.
#[must_use]
pub(crate) fn record_has_unstable_dr(rec: &HostPermissionRecord) -> bool {
    !rec.dr_stable
        && (rec.dr_fingerprint.is_some() || rec.permission == CODE_SIGNING_PERMISSION_ID)
}

/// Request arguments for `auth.perm_list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermListRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
}

/// Structured output returned by `auth.perm_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermListResult {
    pub schema_version: u32,
    pub host_id: String,
    pub items: Vec<HostPermissionItem>,
    pub missing_count: usize,
    pub unstable_dr_count: usize,
}

/// Single TCC probe entry inside a batch `auth.perm_report` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermReportEntry {
    pub permission: String,
    pub status: TccStatus,
}

/// Request arguments for `auth.perm_report`.
///
/// Accepts either a single `(permission, status)` pair or a `permissions: [...]` batch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermReportRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub bundle_id: String,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub status: Option<TccStatus>,
    #[serde(default)]
    pub permissions: Option<Vec<PermReportEntry>>,
}

impl PermReportRequest {
    /// Normalizes single or batch request forms into a validated non-empty entry list.
    pub(crate) fn into_entries(
        self,
    ) -> Result<(Option<String>, String, Vec<PermReportEntry>), AuthError> {
        validate_bundle_id(&self.bundle_id)?;
        let canonical_bundle = owo_ctl::tcc_gate::permissions::canonical_bundle_id(&self.bundle_id);
        let entries = match (self.permission, self.status, self.permissions) {
            (Some(permission), Some(status), None) => vec![PermReportEntry { permission, status }],
            (None, None, Some(batch)) => {
                if batch.is_empty() || batch.len() > MAX_PERM_REPORT_BATCH {
                    return Err(AuthError::InvalidParams(format!(
                        "permissions batch must contain 1..={MAX_PERM_REPORT_BATCH} entries"
                    )));
                }
                batch
            }
            (Some(_), None, None) | (None, Some(_), None) => {
                return Err(AuthError::InvalidParams(
                    "both 'permission' and 'status' are required for single-permission report"
                        .to_owned(),
                ));
            }
            (None, None, None) => {
                return Err(AuthError::InvalidParams(
                    "provide either ('permission' + 'status') or 'permissions' array".to_owned(),
                ));
            }
            _ => {
                return Err(AuthError::InvalidParams(
                    "cannot specify both single ('permission'/'status') and 'permissions' array"
                        .to_owned(),
                ));
            }
        };

        let mut seen = BTreeSet::new();
        for entry in &entries {
            let _ = validate_permission_id(&entry.permission, false)?;
            if !seen.insert(entry.permission.as_str()) {
                return Err(AuthError::InvalidParams(format!(
                    "duplicate permission '{}' in auth.perm_report batch",
                    entry.permission
                )));
            }
        }
        Ok((self.host_id, canonical_bundle, entries))
    }
}

/// Structured output returned by `auth.perm_report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermReportResult {
    pub host_id: String,
    pub bundle_id: String,
    pub reported_count: usize,
    pub items: Vec<HostPermissionItem>,
}

/// Request arguments for `auth.perm_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermAuditRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub bundle_paths: Option<Vec<String>>,
    #[serde(default)]
    pub expected_team_id: Option<String>,
}

/// Raw code-signing metadata extracted from an `.app` bundle via `Security.framework`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleSigningInspection {
    pub bundle_id: String,
    pub signature_valid: bool,
    pub validity_status: i32,
    pub is_adhoc: bool,
    pub signing_identifier: Option<String>,
    pub team_identifier: Option<String>,
    pub cdhash_bytes: Option<Vec<u8>>,
    pub designated_requirement: Option<String>,
}

/// Structured per-bundle verdict returned by `auth.perm_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleAuditEntry {
    pub bundle_id: String,
    pub bundle_path: String,
    pub signature_valid: bool,
    pub is_adhoc: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdhash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub designated_requirement: Option<String>,
    pub dr_stable: bool,
    pub dr_fingerprint: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_bare_daemon: bool,
    pub issues: Vec<String>,
}

/// Structured output returned by `auth.perm_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermAuditResult {
    pub host_id: String,
    pub audited_count: usize,
    pub stable_count: usize,
    pub unstable_count: usize,
    pub bundles: Vec<BundleAuditEntry>,
    pub items: Vec<HostPermissionItem>,
}

/// Request arguments for `auth.perm_guide`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermGuideRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub bundle_id: String,
    pub permission: String,
}

/// Display-blind guided approval walkthrough returned by `auth.perm_guide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermGuideResult {
    pub bundle_id: String,
    pub app_name: String,
    pub permission: String,
    pub label: String,
    pub settings_url: String,
    pub settings_pane: String,
    pub current_status: TccStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dr_stable: Option<bool>,
    pub requires_app_restart: bool,
    pub steps: Vec<String>,
    /// Authoritative user-facing reason this permission is requested.
    #[serde(default)]
    pub why_copy: String,
}

/// Pure function evaluating macOS Designated Requirement (DR) stability from extracted
/// `Security.framework` inspection data.
///
/// A bundle's DR is stable across app updates if and only if:
/// 1. Static signature validity succeeded (`SecStaticCodeCheckValidity` == 0)
/// 2. Signature is NOT ad-hoc (`kSecCodeSignatureAdhoc` unset)
/// 3. Signing identifier is present and matches `bundle_id`
/// 4. Apple Team ID (`subject.OU`) is present and matches `expected_team_id` (when provided)
/// 5. Designated Requirement is present, does NOT pin `cdhash`, anchors to `anchor apple generic`,
///    binds `subject.OU` to `team_identifier`, and binds `identifier` to `bundle_id`.
#[must_use]
pub fn evaluate_dr_stability(
    bundle_path: &Path,
    inspection: &BundleSigningInspection,
    expected_team_id: Option<&str>,
) -> BundleAuditEntry {
    let mut issues = Vec::new();
    let bundle_id = inspection.bundle_id.clone();

    if !inspection.signature_valid {
        issues.push(format!(
            "code signature invalid (OSStatus {})",
            inspection.validity_status
        ));
    }
    if inspection.is_adhoc {
        issues.push(
            "ad-hoc signature pins CDHash and wipes macOS TCC grants on update".to_owned(),
        );
    }

    match inspection.signing_identifier.as_deref() {
        Some(sig_id) if sig_id == bundle_id => {}
        Some(sig_id) => issues.push(format!(
            "signing identifier '{sig_id}' does not match bundle_id '{bundle_id}'"
        )),
        None => issues.push("missing signing identifier in CodeDirectory".to_owned()),
    }

    let team_ok = match inspection.team_identifier.as_deref().filter(|s| !s.is_empty()) {
        Some(team) => {
            if let Some(expected) = expected_team_id {
                if team != expected {
                    issues.push(format!(
                        "Team ID '{team}' does not match expected Team ID '{expected}'"
                    ));
                    false
                } else {
                    true
                }
            } else {
                true
            }
        }
        None => {
            issues.push(
                "missing Apple Team ID (subject.OU); unsigned or ad-hoc build cannot retain TCC grants across updates"
                    .to_owned(),
            );
            false
        }
    };

    match inspection.designated_requirement.as_deref() {
        Some(dr) if !dr.trim().is_empty() => {
            let lower = dr.to_ascii_lowercase();
            if lower.contains("cdhash") {
                issues.push(
                    "Designated Requirement pins cdhash and will wipe macOS TCC grants on every rebuild"
                        .to_owned(),
                );
            }
            if !dr_mentions_identifier(dr, &bundle_id) {
                issues.push(format!(
                    "Designated Requirement does not bind identifier '{bundle_id}'"
                ));
            }
            if !lower.contains("anchor apple generic") {
                issues.push(
                    "Designated Requirement missing 'anchor apple generic' certificate trust anchor"
                        .to_owned(),
                );
            }
            if team_ok {
                if let Some(team) = inspection.team_identifier.as_deref() {
                    if !dr_mentions_team_ou(dr, team) {
                        issues.push(format!(
                            "Designated Requirement does not pin certificate leaf[subject.OU] = \"{team}\""
                        ));
                    }
                }
            }
        }
        _ => {
            issues.push("missing Designated Requirement on bundle".to_owned());
        }
    }

    let cdhash = inspection.cdhash_bytes.as_deref().map(bytes_to_lower_hex);
    let dr_fingerprint = if let Some(ref dr_text) = inspection.designated_requirement {
        let digest = sha256_hex(dr_text.as_bytes());
        format!("sha256:{}", digest.get(..32).unwrap_or(&digest))
    } else if let Some(ref hash_hex) = cdhash {
        format!("cdhash:{}", hash_hex.get(..32).unwrap_or(hash_hex))
    } else {
        "unsigned".to_owned()
    };

    let dr_stable = issues.is_empty();
    let is_bare_daemon = is_bare_daemon_path(bundle_path);
    BundleAuditEntry {
        bundle_id,
        bundle_path: bundle_path.to_string_lossy().into_owned(),
        signature_valid: inspection.signature_valid,
        is_adhoc: inspection.is_adhoc,
        signing_identifier: inspection.signing_identifier.clone(),
        team_identifier: inspection.team_identifier.clone(),
        cdhash,
        designated_requirement: inspection.designated_requirement.clone(),
        dr_stable,
        dr_fingerprint,
        is_bare_daemon,
        issues,
    }
}

fn dr_mentions_identifier(dr: &str, bundle_id: &str) -> bool {
    let quoted = format!("identifier \"{bundle_id}\"");
    if dr.contains(&quoted) {
        return true;
    }
    let unquoted = format!("identifier {bundle_id}");
    dr.match_indices(&unquoted).any(|(idx, _)| {
        let after = idx + unquoted.len();
        dr.as_bytes()
            .get(after)
            .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b')' | b';'))
    })
}

fn dr_mentions_team_ou(dr: &str, team: &str) -> bool {
    let quoted_val = format!("\"{team}\"");
    for (idx, _) in dr.match_indices("subject.OU]") {
        let rest = dr[idx + "subject.OU]".len()..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        let rhs = after_eq.trim_start();
        if rhs.starts_with(&quoted_val) {
            return true;
        }
        if let Some(tail) = rhs.strip_prefix(team) {
            if tail
                .as_bytes()
                .first()
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b')' | b';'))
            {
                return true;
            }
        }
    }
    false
}

/// Builds a display-blind plain-English approval walkthrough + verified System Settings URL.
pub(crate) fn build_permission_guide(
    bundle_id: &str,
    permission: &str,
    current_status: TccStatus,
    dr_stable: Option<bool>,
) -> Result<PermGuideResult, AuthError> {
    validate_bundle_id(bundle_id)?;
    let meta = validate_permission_id(permission, true)?;
    let app_name = app_display_name(bundle_id);

    let mut steps = Vec::new();
    if meta.id == CODE_SIGNING_PERMISSION_ID {
        steps.push(format!(
            "Run `owo auth perm_audit` to inspect the code signature and Designated Requirement of {app_name} ({bundle_id})."
        ));
        steps.push(
            "Re-sign the bundle with a valid Apple Development or Developer ID Application certificate (`scripts/codesign-owo.sh`) so its Designated Requirement pins your Team ID instead of a per-build CDHash."
                .to_owned(),
        );
        steps.push(
            "Re-run `owo auth perm_audit` and confirm `dr_stable: true` before granting macOS Privacy permissions."
                .to_owned(),
        );
    } else {
        if dr_stable == Some(false) {
            steps.push(format!(
                "Warning: {app_name} ({bundle_id}) has an unstable or ad-hoc Designated Requirement; re-sign with your Apple Team ID before granting so updates do not wipe this permission."
            ));
        }
        steps.push(format!(
            "Open macOS System Settings -> {} using the returned `settings_url`.",
            meta.settings_pane
        ));
        steps.push(format!(
            "Find {app_name} ({bundle_id}) in the list (or click '+' to add it from /Applications) and toggle {} ON.",
            meta.label
        ));
        if meta.requires_app_restart {
            steps.push(format!(
                "Quit and reopen {app_name} so macOS applies the new {} grant.",
                meta.label
            ));
        }
        steps.push("Confirm status updates to `granted` via `owo auth perm_list`.".to_owned());
    }

    Ok(PermGuideResult {
        bundle_id: bundle_id.to_owned(),
        app_name,
        permission: meta.id.to_owned(),
        label: meta.label.to_owned(),
        settings_url: meta.settings_url.to_owned(),
        settings_pane: meta.settings_pane.to_owned(),
        current_status,
        dr_stable,
        requires_app_restart: meta.requires_app_restart,
        steps,
        why_copy: owo_ctl::tcc_gate::permissions::permission_why_copy_for_bundle(
            meta.id,
            Some(bundle_id),
        )
        .to_owned(),
    })
}

/// Discovers installed `OwO *.app` bundles (including nested `Contents/Helpers/OwO *.app`
/// helpers such as `OwO Mux.app/Contents/Helpers/OwO Pty.app`) and installed bare daemon binaries
/// under `$OWO_HOME/global/releases/current/{bin,libexec}/{owod,owo-*}`.
///
/// Respects `OWO_APP_BUNDLE_DIRS` (`""` disables host scanning for hermetic CI) and optional
/// `OWO_RELEASE_CURRENT_DIR`. Rejects symlinks and `..` traversal.
pub(crate) fn discover_owo_app_bundles() -> Result<Vec<PathBuf>, AuthError> {
    discover_owo_audit_targets_with(
        std::env::var_os(OWO_APP_BUNDLE_DIRS_ENV).as_deref(),
        std::env::var_os(OWO_RELEASE_CURRENT_DIR_ENV).as_deref(),
        std::env::var_os("OWO_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub(crate) fn discover_owo_audit_targets_with(
    app_dirs_override: Option<&std::ffi::OsStr>,
    release_current_override: Option<&std::ffi::OsStr>,
    owo_home_env: Option<&std::ffi::OsStr>,
    home_env: Option<&std::ffi::OsStr>,
) -> Result<Vec<PathBuf>, AuthError> {
    let dirs = resolve_app_bundle_dirs(app_dirs_override, home_env)?;
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in dirs {
        for app in scan_owo_app_bundles_in_dir(&dir) {
            let nested_helpers = discover_nested_helper_bundles(&app);
            if seen.insert(app.clone()) {
                found.push(app);
            }
            for helper in nested_helpers {
                if seen.insert(helper.clone()) {
                    found.push(helper);
                }
            }
        }
    }

    // Discover installed bare daemon binaries under `releases/current/{bin,libexec}` unless
    // hermetic CI explicitly set `OWO_APP_BUNDLE_DIRS` without setting `OWO_RELEASE_CURRENT_DIR`.
    let scan_release_daemons = release_current_override.is_some() || app_dirs_override.is_none();
    if scan_release_daemons {
        let daemons = discover_release_daemon_binaries(
            release_current_override,
            owo_home_env,
            home_env,
        )?;
        for bin in daemons {
            if seen.insert(bin.clone()) {
                found.push(bin);
            }
        }
    }

    Ok(found)
}

fn scan_owo_app_bundles_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut apps = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with("OwO ") && name_str.ends_with(".app")) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                apps.push(path);
            }
        }
    }
    apps.sort();
    apps
}

/// Scans `<app>/Contents/Helpers/` for nested `OwO *.app` helper bundles (e.g. `OwO Pty.app`),
/// refusing symlinked `Contents`, `Helpers`, or helper bundle directories.
fn discover_nested_helper_bundles(app_bundle: &Path) -> Vec<PathBuf> {
    let contents_dir = app_bundle.join("Contents");
    let Ok(contents_meta) = fs::symlink_metadata(&contents_dir) else {
        return Vec::new();
    };
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return Vec::new();
    }
    let helpers_dir = contents_dir.join("Helpers");
    let Ok(helpers_meta) = fs::symlink_metadata(&helpers_dir) else {
        return Vec::new();
    };
    if helpers_meta.file_type().is_symlink() || !helpers_meta.is_dir() {
        return Vec::new();
    }
    scan_owo_app_bundles_in_dir(&helpers_dir)
}

/// Discovers installed executable `owod` / `owo-*` binaries under
/// `$OWO_HOME/global/releases/current/{bin,libexec}` (or `OWO_RELEASE_CURRENT_DIR`).
fn discover_release_daemon_binaries(
    release_current_override: Option<&std::ffi::OsStr>,
    owo_home_env: Option<&std::ffi::OsStr>,
    home_env: Option<&std::ffi::OsStr>,
) -> Result<Vec<PathBuf>, AuthError> {
    let resolved_current = if let Some(raw) = release_current_override {
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let raw_lossy = raw.to_string_lossy();
        if raw_lossy.len() > 1024 || raw_lossy.bytes().any(|b| b < 0x20 || b == 0x7F) {
            return Err(AuthError::InvalidParams(format!(
                "{OWO_RELEASE_CURRENT_DIR_ENV} length or characters are invalid"
            )));
        }
        let p = PathBuf::from(raw);
        if !p.is_absolute()
            || raw_lossy
                .split('/')
                .any(|seg| seg == "." || seg == "..")
        {
            return Err(AuthError::InvalidParams(format!(
                "{OWO_RELEASE_CURRENT_DIR_ENV} '{}' must be an absolute path without '.' or '..'",
                p.display()
            )));
        }
        match fs::canonicalize(&p) {
            Ok(canon) if canon.is_dir() => canon,
            _ => return Ok(Vec::new()),
        }
    } else {
        let owo_home = owo_home_env
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                home_env
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".owo"))
            });
        let Some(base) = owo_home else {
            return Ok(Vec::new());
        };
        if !base.is_absolute() {
            return Ok(Vec::new());
        }
        let releases_dir = base.join("global").join("releases");
        let current_link = releases_dir.join("current");
        let (Ok(canon_releases), Ok(canon_current)) =
            (fs::canonicalize(&releases_dir), fs::canonicalize(&current_link))
        else {
            return Ok(Vec::new());
        };
        // Symlink confinement: `releases/current` must target a strict child under `releases/`.
        if !canon_current.is_dir()
            || canon_current == canon_releases
            || !canon_current.starts_with(&canon_releases)
        {
            return Ok(Vec::new());
        }
        canon_current
    };

    use std::os::unix::fs::PermissionsExt;
    let mut found = Vec::new();
    for subdir_name in ["bin", "libexec"] {
        let subdir = resolved_current.join(subdir_name);
        let Ok(sub_meta) = fs::symlink_metadata(&subdir) else {
            continue;
        };
        if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&subdir) else {
            continue;
        };
        let mut sub_bins = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !is_auditable_daemon_binary_name(name_str) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_file()
                && !meta.file_type().is_symlink()
                && (meta.permissions().mode() & 0o111) != 0
            {
                sub_bins.push(path);
            }
        }
        sub_bins.sort();
        found.extend(sub_bins);
    }
    Ok(found)
}

fn is_auditable_daemon_binary_name(name: &str) -> bool {
    if name == "owod" {
        return true;
    }
    if !name.starts_with("owo-") {
        return false;
    }
    !name.contains('.')
}

fn resolve_app_bundle_dirs(
    override_env: Option<&std::ffi::OsStr>,
    home_env: Option<&std::ffi::OsStr>,
) -> Result<Vec<PathBuf>, AuthError> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    if let Some(raw) = override_env {
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        for dir in std::env::split_paths(raw) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if !dir.is_absolute()
                || dir
                    .to_string_lossy()
                    .split('/')
                    .any(|seg| seg == "." || seg == "..")
            {
                return Err(AuthError::InvalidParams(format!(
                    "{OWO_APP_BUNDLE_DIRS_ENV} entry '{}' must be an absolute path without '.' or '..'",
                    dir.display()
                )));
            }
            if seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        }
        return Ok(dirs);
    }

    let sys_apps = PathBuf::from("/Applications");
    seen.insert(sys_apps.clone());
    dirs.push(sys_apps);
    if let Some(home) = home_env.filter(|h| !h.is_empty()) {
        let home_path = PathBuf::from(home);
        if home_path.is_absolute()
            && !home_path
                .to_string_lossy()
                .split('/')
                .any(|seg| seg == "." || seg == "..")
        {
            let user_apps = home_path.join("Applications");
            if seen.insert(user_apps.clone()) {
                dirs.push(user_apps);
            }
        }
    }
    Ok(dirs)
}

/// Injectable local bundle signing/DR auditor seam (production uses [`MacOsSecurityAuditor`]).
pub trait BundleAuditor: Send + Sync {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError>;
}

/// Production local in-process `Security.framework` FFI DR auditor (zero network access).
#[derive(Debug, Default, Clone, Copy)]
pub struct MacOsSecurityAuditor;

impl BundleAuditor for MacOsSecurityAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError> {
        inspect_bundle_with_security_framework(bundle_path, expected_team_id)
    }
}

/// Fallback XML `Info.plist` reader for unsigned bundles where `kSecCodeInfoPList` is absent.
/// Verifies neither `Contents` nor `Info.plist` is a symlink and requires `<string>` immediately
/// following `<key>CFBundleIdentifier</key>`.
fn read_xml_info_plist_bundle_id(bundle_path: &Path) -> Option<String> {
    let contents_dir = bundle_path.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents_dir).ok()?;
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return None;
    }
    let plist_path = contents_dir.join("Info.plist");
    let meta = fs::symlink_metadata(&plist_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let content = fs::read_to_string(&plist_path).ok()?;
    let key_tag = "<key>CFBundleIdentifier</key>";
    let after_key = content.split_once(key_tag)?.1.trim_start();
    let after_str_open = after_key.strip_prefix("<string>")?;
    let raw_id = after_str_open.split_once("</string>")?.0.trim();
    if validate_bundle_id(raw_id).is_ok() {
        Some(raw_id.to_owned())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn inspect_bundle_with_security_framework(
    bundle_path: &Path,
    expected_team_id: Option<&str>,
) -> Result<BundleAuditEntry, AuthError> {
    let meta = fs::symlink_metadata(bundle_path).map_err(|err| {
        AuthError::NotFound(format!(
            "bundle path '{}' is not accessible: {err}",
            bundle_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(AuthError::SymlinkRefused(bundle_path.to_path_buf()));
    }
    let xml_plist_bundle_id = read_xml_info_plist_bundle_id(bundle_path);
    let inspection = macos_security::inspect_static_code(
        bundle_path,
        meta.is_dir(),
        xml_plist_bundle_id.as_deref(),
    )?;
    Ok(evaluate_dr_stability(
        bundle_path,
        &inspection,
        expected_team_id,
    ))
}

#[cfg(not(target_os = "macos"))]
fn inspect_bundle_with_security_framework(
    _bundle_path: &Path,
    _expected_team_id: Option<&str>,
) -> Result<BundleAuditEntry, AuthError> {
    Err(AuthError::InvalidParams(
        "Security.framework DR audit is only supported on macOS".to_owned(),
    ))
}

#[cfg(target_os = "macos")]
mod macos_security {
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use crate::error::AuthError;
    use crate::permissions::{
        canonical_daemon_bundle_id_for_stem, validate_bundle_id, BundleSigningInspection,
    };

    const ERR_SEC_SUCCESS: i32 = 0;
    const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
    const K_SEC_CS_CHECK_ALL_ARCHITECTURES: u32 = 1 << 0;
    const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
    const K_SEC_CS_NO_NETWORK_ACCESS: u32 = 1 << 29;
    const K_SEC_CODE_SIGNATURE_ADHOC: u32 = 0x0002;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const MAX_CF_BYTES: usize = 65_536;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: *const c_void,
            buffer: *const u8,
            buf_len: isize,
            is_directory: u8,
        ) -> *const c_void;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringGetTypeID() -> usize;
        fn CFStringGetLength(the_string: *const c_void) -> isize;
        fn CFStringGetBytes(
            the_string: *const c_void,
            range: CFRange,
            encoding: u32,
            loss_byte: u8,
            is_external_representation: u8,
            buffer: *mut u8,
            max_buf_len: isize,
            used_buf_len: *mut isize,
        ) -> isize;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(the_data: *const c_void) -> isize;
        fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecCodeInfoIdentifier: *const c_void;
        static kSecCodeInfoTeamIdentifier: *const c_void;
        static kSecCodeInfoFlags: *const c_void;
        static kSecCodeInfoUnique: *const c_void;
        static kSecCodeInfoPList: *const c_void;

        fn SecStaticCodeCreateWithPath(
            path: *const c_void,
            flags: u32,
            static_code: *mut *const c_void,
        ) -> i32;
        fn SecStaticCodeCheckValidity(
            static_code: *const c_void,
            flags: u32,
            requirement: *const c_void,
        ) -> i32;
        fn SecCodeCopySigningInformation(
            code: *const c_void,
            flags: u32,
            information: *mut *const c_void,
        ) -> i32;
        fn SecCodeCopyDesignatedRequirement(
            code: *const c_void,
            flags: u32,
            requirement: *mut *const c_void,
        ) -> i32;
        fn SecRequirementCopyString(
            requirement: *const c_void,
            flags: u32,
            text: *mut *const c_void,
        ) -> i32;
    }

    struct OwnedCfRef(*const c_void);

    impl OwnedCfRef {
        fn new(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for OwnedCfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a retained non-null CoreFoundation/Security reference.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string_to_rust(cf_str: *const c_void) -> Option<String> {
        if cf_str.is_null() {
            return None;
        }
        // SAFETY: `cf_str` is a valid non-null CFTypeRef.
        if unsafe { CFGetTypeID(cf_str) != CFStringGetTypeID() } {
            return None;
        }
        // SAFETY: verified CFStringRef above.
        let char_len = unsafe { CFStringGetLength(cf_str) };
        if char_len < 0 {
            return None;
        }
        let range = CFRange {
            location: 0,
            length: char_len,
        };
        let mut needed: isize = 0;
        // SAFETY: passing null buffer queries exact UTF-8 byte length without writing.
        let converted = unsafe {
            CFStringGetBytes(
                cf_str,
                range,
                K_CF_STRING_ENCODING_UTF8,
                0,
                0,
                ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if converted != char_len || needed < 0 {
            return None;
        }
        let len_usize = usize::try_from(needed).ok()?;
        if len_usize > MAX_CF_BYTES {
            return None;
        }
        let mut buf = vec![0u8; len_usize];
        let mut written: isize = 0;
        // SAFETY: `buf` is writable for `needed` bytes.
        let copied = unsafe {
            CFStringGetBytes(
                cf_str,
                range,
                K_CF_STRING_ENCODING_UTF8,
                0,
                0,
                buf.as_mut_ptr(),
                needed,
                &mut written,
            )
        };
        if copied != char_len || written != needed || buf.contains(&0) {
            return None;
        }
        String::from_utf8(buf).ok()
    }

    fn cf_data_to_vec(cf_data: *const c_void) -> Option<Vec<u8>> {
        if cf_data.is_null() {
            return None;
        }
        // SAFETY: `cf_data` is a valid non-null CFTypeRef.
        if unsafe { CFGetTypeID(cf_data) != CFDataGetTypeID() } {
            return None;
        }
        // SAFETY: verified CFDataRef above.
        let len = unsafe { CFDataGetLength(cf_data) };
        if len <= 0 {
            return None;
        }
        let len_usize = usize::try_from(len).ok()?;
        if len_usize > MAX_CF_BYTES {
            return None;
        }
        // SAFETY: verified non-empty CFDataRef above; pointer is valid for `len_usize` bytes.
        let ptr = unsafe { CFDataGetBytePtr(cf_data) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to `len_usize` immutable bytes owned by `cf_data`.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len_usize) };
        Some(slice.to_vec())
    }

    fn cf_dict_string(dict: *const c_void, key: *const c_void) -> Option<String> {
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a valid CFStringRef.
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        cf_string_to_rust(val)
    }

    fn cf_dict_data(dict: *const c_void, key: *const c_void) -> Option<Vec<u8>> {
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a static CFStringRef.
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        cf_data_to_vec(val)
    }

    fn cf_dict_u32(dict: *const c_void, key: *const c_void) -> Option<u32> {
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a static CFStringRef.
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        if val.is_null() {
            return None;
        }
        // SAFETY: `val` is a valid CFTypeRef.
        if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut num: i64 = 0;
        // SAFETY: `num` is writable for `K_CF_NUMBER_SINT64_TYPE`.
        let ok = unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT64_TYPE,
                (&mut num as *mut i64).cast::<c_void>(),
            )
        };
        if ok == 0 {
            return None;
        }
        u32::try_from(num).ok()
    }

    /// Reads `CFBundleIdentifier` from `kSecCodeInfoPList` (supports both XML and binary `bplist00`).
    fn cf_info_plist_bundle_id(info_dict: *const c_void) -> Option<String> {
        // SAFETY: `info_dict` is a valid CFDictionaryRef and `kSecCodeInfoPList` is static.
        let plist_val = unsafe { CFDictionaryGetValue(info_dict, kSecCodeInfoPList) };
        if plist_val.is_null() {
            return None;
        }
        // SAFETY: `plist_val` is a valid CFTypeRef.
        if unsafe { CFGetTypeID(plist_val) != CFDictionaryGetTypeID() } {
            return None;
        }
        let key_bytes = b"CFBundleIdentifier";
        // SAFETY: `key_bytes` is valid UTF-8 with length `key_bytes.len()`.
        let cf_key = OwnedCfRef::new(unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                key_bytes.as_ptr(),
                key_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        })?;
        let candidate = cf_dict_string(plist_val, cf_key.as_ptr())?;
        if validate_bundle_id(&candidate).is_ok() {
            Some(candidate)
        } else {
            None
        }
    }

    pub(super) fn inspect_static_code(
        bundle_path: &Path,
        is_dir: bool,
        xml_plist_bundle_id: Option<&str>,
    ) -> Result<BundleSigningInspection, AuthError> {
        let raw_bytes = bundle_path.as_os_str().as_bytes();
        let buf_len = isize::try_from(raw_bytes.len()).map_err(|_| {
            AuthError::InvalidParams("bundle path length exceeds platform limit".to_owned())
        })?;
        // SAFETY: `raw_bytes` is a valid slice of length `buf_len`.
        let url = OwnedCfRef::new(unsafe {
            CFURLCreateFromFileSystemRepresentation(
                ptr::null(),
                raw_bytes.as_ptr(),
                buf_len,
                u8::from(is_dir),
            )
        })
        .ok_or_else(|| {
            AuthError::InvalidParams(format!(
                "CFURLCreateFromFileSystemRepresentation failed for '{}'",
                bundle_path.display()
            ))
        })?;

        let mut static_raw: *const c_void = ptr::null();
        // SAFETY: `url` is a valid CFURLRef; `static_raw` receives a retained SecStaticCodeRef.
        let create_status = unsafe {
            SecStaticCodeCreateWithPath(url.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut static_raw)
        };
        if create_status != ERR_SEC_SUCCESS {
            let fallback_id = resolve_bundle_id(xml_plist_bundle_id, None, bundle_path)?;
            return Ok(BundleSigningInspection {
                bundle_id: fallback_id,
                signature_valid: false,
                validity_status: create_status,
                is_adhoc: false,
                signing_identifier: None,
                team_identifier: None,
                cdhash_bytes: None,
                designated_requirement: None,
            });
        }
        let static_code = OwnedCfRef::new(static_raw).ok_or_else(|| {
            AuthError::InvalidParams("SecStaticCodeCreateWithPath returned null".to_owned())
        })?;

        // Offline-only static validation: kSecCSNoNetworkAccess strictly forbids OCSP/CRL fetches.
        // SAFETY: `static_code` is a valid SecStaticCodeRef.
        let validity_status = unsafe {
            SecStaticCodeCheckValidity(
                static_code.as_ptr(),
                K_SEC_CS_NO_NETWORK_ACCESS | K_SEC_CS_CHECK_ALL_ARCHITECTURES,
                ptr::null(),
            )
        };
        let signature_valid = validity_status == ERR_SEC_SUCCESS;

        let mut info_raw: *const c_void = ptr::null();
        // SAFETY: `static_code` is a valid SecStaticCodeRef; `info_raw` receives a retained CFDictionaryRef.
        let info_status = unsafe {
            SecCodeCopySigningInformation(
                static_code.as_ptr(),
                K_SEC_CS_SIGNING_INFORMATION,
                &mut info_raw,
            )
        };
        let (signing_identifier, team_identifier, is_adhoc, cdhash_bytes, sec_plist_bundle_id) =
            if info_status == ERR_SEC_SUCCESS {
                if let Some(info) = OwnedCfRef::new(info_raw) {
                    // SAFETY: `kSecCodeInfo*` are valid static CFStringRef symbols from Security.framework.
                    let sig_id = unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoIdentifier) };
                    let team_id =
                        unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoTeamIdentifier) };
                    let flags =
                        unsafe { cf_dict_u32(info.as_ptr(), kSecCodeInfoFlags) }.unwrap_or(0);
                    let cdhash = unsafe { cf_dict_data(info.as_ptr(), kSecCodeInfoUnique) };
                    let plist_id = cf_info_plist_bundle_id(info.as_ptr());
                    (
                        sig_id,
                        team_id,
                        (flags & K_SEC_CODE_SIGNATURE_ADHOC) != 0,
                        cdhash,
                        plist_id,
                    )
                } else {
                    (None, None, false, None, None)
                }
            } else {
                (None, None, false, None, None)
            };

        let mut req_raw: *const c_void = ptr::null();
        // SAFETY: `static_code` is a valid SecStaticCodeRef; `req_raw` receives a retained SecRequirementRef.
        let req_status = unsafe {
            SecCodeCopyDesignatedRequirement(
                static_code.as_ptr(),
                K_SEC_CS_DEFAULT_FLAGS,
                &mut req_raw,
            )
        };
        let designated_requirement = if req_status == ERR_SEC_SUCCESS {
            OwnedCfRef::new(req_raw).and_then(|req| {
                let mut text_raw: *const c_void = ptr::null();
                // SAFETY: `req` is a valid SecRequirementRef.
                let text_ok = unsafe {
                    SecRequirementCopyString(req.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut text_raw)
                };
                if text_ok == ERR_SEC_SUCCESS {
                    OwnedCfRef::new(text_raw).and_then(|s| cf_string_to_rust(s.as_ptr()))
                } else {
                    None
                }
            })
        } else {
            None
        };

        let effective_plist_id = sec_plist_bundle_id.as_deref().or(xml_plist_bundle_id);
        let bundle_id =
            resolve_bundle_id(effective_plist_id, signing_identifier.as_deref(), bundle_path)?;

        Ok(BundleSigningInspection {
            bundle_id,
            signature_valid,
            validity_status,
            is_adhoc,
            signing_identifier,
            team_identifier,
            cdhash_bytes,
            designated_requirement,
        })
    }

    fn resolve_bundle_id(
        plist_bundle_id: Option<&str>,
        signing_identifier: Option<&str>,
        bundle_path: &Path,
    ) -> Result<String, AuthError> {
        if let Some(id) = plist_bundle_id {
            if validate_bundle_id(id).is_ok() {
                return Ok(id.to_owned());
            }
        }
        if let Some(id) = signing_identifier {
            if validate_bundle_id(id).is_ok() {
                return Ok(id.to_owned());
            }
        }
        let stem = bundle_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        if let Some(known) = canonical_daemon_bundle_id_for_stem(stem) {
            return Ok(known.to_owned());
        }
        let sanitized: String = stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .take(120)
            .collect();
        let trimmed = sanitized.trim_matches('-');
        let fallback = if trimmed.is_empty() {
            "unknown.bundle".to_owned()
        } else {
            format!("unknown.{trimmed}")
        };
        validate_bundle_id(&fallback)?;
        Ok(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_dr_stability_accepts_unified_team_id_dr_and_rejects_adhoc_and_spoofed_ou() {
        let stable = BundleSigningInspection {
            bundle_id: "dev.owo.mux".to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: false,
            signing_identifier: Some("dev.owo.mux".to_owned()),
            team_identifier: Some("AB12CD34EF".to_owned()),
            cdhash_bytes: Some(vec![0xaa, 0xbb, 0xcc]),
            designated_requirement: Some(
                "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"AB12CD34EF\""
                    .to_owned(),
            ),
        };
        let stable_verdict = evaluate_dr_stability(
            Path::new("/Applications/OwO Mux.app"),
            &stable,
            Some("AB12CD34EF"),
        );
        assert!(stable_verdict.dr_stable);
        assert!(stable_verdict.issues.is_empty());
        assert!(stable_verdict.dr_fingerprint.starts_with("sha256:"));

        let mismatch_team = evaluate_dr_stability(
            Path::new("/Applications/OwO Mux.app"),
            &stable,
            Some("ZZZZZZZZZZ"),
        );
        assert!(!mismatch_team.dr_stable);
        assert!(mismatch_team.issues.iter().any(|i| i.contains("Team ID")));

        // Loose substring collision must be rejected: wrong OU with team appearing in identifier.
        let spoofed_ou = BundleSigningInspection {
            bundle_id: "dev.owo.AB12CD34EF".to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: false,
            signing_identifier: Some("dev.owo.AB12CD34EF".to_owned()),
            team_identifier: Some("AB12CD34EF".to_owned()),
            cdhash_bytes: Some(vec![0xaa, 0xbb]),
            designated_requirement: Some(
                "identifier \"dev.owo.AB12CD34EF\" and anchor apple generic and certificate leaf[subject.OU] = \"OTHER99999\""
                    .to_owned(),
            ),
        };
        let spoofed_verdict =
            evaluate_dr_stability(Path::new("/Applications/OwO Mux.app"), &spoofed_ou, None);
        assert!(!spoofed_verdict.dr_stable);
        assert!(spoofed_verdict
            .issues
            .iter()
            .any(|i| i.contains("subject.OU")));

        let adhoc = BundleSigningInspection {
            bundle_id: "dev.owo.mux".to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: true,
            signing_identifier: Some("dev.owo.mux".to_owned()),
            team_identifier: None,
            cdhash_bytes: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            designated_requirement: Some("cdhash H\"deadbeef\"".to_owned()),
        };
        let adhoc_verdict =
            evaluate_dr_stability(Path::new("/Applications/OwO Mux.app"), &adhoc, None);
        assert!(!adhoc_verdict.dr_stable);
        assert!(adhoc_verdict.is_adhoc);
        assert!(adhoc_verdict.issues.iter().any(|i| i.contains("ad-hoc")));
        assert!(adhoc_verdict.issues.iter().any(|i| i.contains("cdhash")));
    }

    #[test]
    fn perm_report_and_bundle_path_reject_spoofing_duplicates_and_trailing_slash() {
        let spoof = PermReportRequest {
            host_id: None,
            bundle_id: "dev.owo.mux".to_owned(),
            permission: Some(CODE_SIGNING_PERMISSION_ID.to_owned()),
            status: Some(TccStatus::Granted),
            permissions: None,
        };
        assert!(spoof.into_entries().is_err());

        let dup = PermReportRequest {
            host_id: None,
            bundle_id: "dev.owo.speak".to_owned(),
            permission: None,
            status: None,
            permissions: Some(vec![
                PermReportEntry {
                    permission: "microphone".to_owned(),
                    status: TccStatus::Granted,
                },
                PermReportEntry {
                    permission: "microphone".to_owned(),
                    status: TccStatus::Denied,
                },
            ]),
        };
        assert!(dup.into_entries().is_err());

        assert!(validate_bundle_path("/Applications/OwO Mux.app/").is_err());
        assert!(validate_bundle_path("/Applications/./OwO Mux.app").is_err());
        assert!(validate_bundle_path("/Applications/../OwO Mux.app").is_err());
        assert_eq!(app_display_name("dev.owo-workshop.owo-speak"), "OwO Speak");
        assert_eq!(app_display_name("dev.owo.frame"), "OwO Frame");
        assert_eq!(app_display_name("dev.owo.ptyd"), "OwO Pty");
        assert_eq!(app_display_name("dev.owo.authd"), "owo-authd");
    }

    #[test]
    fn catalog_includes_files_and_folders_and_developer_tools() -> Result<(), AuthError> {
        for (perm, expected_suffix, expected_restart) in [
            ("documents_folder", "Privacy_FilesAndFolders", false),
            ("downloads_folder", "Privacy_FilesAndFolders", false),
            ("desktop_folder", "Privacy_FilesAndFolders", false),
            ("removable_volumes", "Privacy_FilesAndFolders", false),
            ("network_volumes", "Privacy_FilesAndFolders", false),
            ("developer_tools", "Privacy_DevTools", true),
        ] {
            let meta = validate_permission_id(perm, false)?;
            assert!(meta.settings_url.ends_with(expected_suffix));
            assert_eq!(meta.requires_app_restart, expected_restart);
            let guide = build_permission_guide("dev.owo.mux", perm, TccStatus::NotDetermined, Some(true))?;
            assert_eq!(guide.permission, perm);
            assert!(guide.settings_url.ends_with(expected_suffix));
            assert_eq!(guide.requires_app_restart, expected_restart);
        }
        assert_eq!(canonical_daemon_bundle_id_for_stem("owo-authd"), Some("dev.owo.authd"));
        assert_eq!(canonical_daemon_bundle_id_for_stem("owod"), Some("dev.owo.owod"));
        assert_eq!(canonical_daemon_bundle_id_for_stem("unknown-bin"), None);
        Ok(())
    }

    #[test]
    fn discover_audit_targets_includes_nested_helpers_and_release_daemons_and_refuses_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "owo-authd-discover-470-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let _guard = TempDirGuard(root.clone());
        let apps = root.join("Apps");
        let mux_app = apps.join("OwO Mux.app");
        let pty_helper = mux_app.join("Contents/Helpers/OwO Pty.app");
        fs::create_dir_all(&pty_helper)?;

        let decoy_app = root.join("Decoy.app");
        fs::create_dir_all(&decoy_app)?;
        symlink(&decoy_app, mux_app.join("Contents/Helpers/OwO Evil.app"))?;

        let owo_home = root.join("owo-home");
        let rev_dir = owo_home.join("global/releases/20261224T000000Z-0001");
        let bin_dir = rev_dir.join("bin");
        let libexec_dir = rev_dir.join("libexec");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(&libexec_dir)?;
        let cli_bin = bin_dir.join("owo-stats");
        let authd_bin = libexec_dir.join("owo-authd");
        let owod_bin = libexec_dir.join("owod");
        let non_exec = libexec_dir.join("owo-readme");
        let json_file = libexec_dir.join("owo-meta.json");
        for p in [&cli_bin, &authd_bin, &owod_bin] {
            fs::write(p, b"#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
        }
        fs::write(&non_exec, b"not executable")?;
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600))?;
        fs::write(&json_file, b"{}")?;
        fs::set_permissions(&json_file, fs::Permissions::from_mode(0o700))?;
        symlink(&authd_bin, libexec_dir.join("owo-symlink"))?;
        symlink(
            "20261224T000000Z-0001",
            owo_home.join("global/releases/current"),
        )?;

        let current_link = owo_home.join("global/releases/current");
        let found = discover_owo_audit_targets_with(
            Some(apps.as_os_str()),
            Some(current_link.as_os_str()),
            Some(owo_home.as_os_str()),
            None,
        )?;
        assert!(found.contains(&mux_app));
        assert!(found.contains(&pty_helper));
        assert!(!found.iter().any(|p| p.ends_with("OwO Evil.app")));
        let canon_authd = fs::canonicalize(&authd_bin)?;
        let canon_owod = fs::canonicalize(&owod_bin)?;
        let canon_stats = fs::canonicalize(&cli_bin)?;
        assert!(found.contains(&canon_authd));
        assert!(found.contains(&canon_owod));
        assert!(found.contains(&canon_stats));
        assert!(!found.iter().any(|p| p.ends_with("owo-readme")));
        assert!(!found.iter().any(|p| p.ends_with("owo-meta.json")));
        assert!(!found.iter().any(|p| p.ends_with("owo-symlink")));

        // Default `$OWO_HOME/global/releases/current` confinement happy path (no override).
        let default_daemons =
            discover_release_daemon_binaries(None, Some(owo_home.as_os_str()), None)?;
        assert_eq!(default_daemons, vec![canon_stats, canon_authd.clone(), canon_owod]);

        // Empty override disables scanning; relative, `..`, and control-char overrides reject.
        assert!(
            discover_release_daemon_binaries(Some(std::ffi::OsStr::new("")), None, None)?
                .is_empty()
        );
        assert!(
            discover_release_daemon_binaries(Some(std::ffi::OsStr::new("relative/dir")), None, None)
                .is_err()
        );
        assert!(
            discover_release_daemon_binaries(Some(std::ffi::OsStr::new("/tmp/../etc")), None, None)
                .is_err()
        );
        assert!(
            discover_release_daemon_binaries(Some(std::ffi::OsStr::new("/tmp/bad\npath")), None, None)
                .is_err()
        );

        let hermetic = discover_owo_audit_targets_with(
            Some(std::ffi::OsStr::new("")),
            None,
            Some(owo_home.as_os_str()),
            None,
        )?;
        assert!(hermetic.is_empty());

        // Self-symlink `releases/current -> .` and escaped symlink outside `releases/` are refused.
        let self_home = root.join("self-home");
        fs::create_dir_all(self_home.join("global/releases/bin"))?;
        let self_bin = self_home.join("global/releases/bin/owod");
        fs::write(&self_bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&self_bin, fs::Permissions::from_mode(0o700))?;
        symlink(".", self_home.join("global/releases/current"))?;
        assert!(discover_release_daemon_binaries(None, Some(self_home.as_os_str()), None)?.is_empty());

        let escape_home = root.join("escape-home");
        fs::create_dir_all(escape_home.join("global/releases"))?;
        symlink(&rev_dir, escape_home.join("global/releases/current"))?;
        assert!(discover_release_daemon_binaries(None, Some(escape_home.as_os_str()), None)?.is_empty());

        let bare_insp = BundleSigningInspection {
            bundle_id: "dev.owo.authd".to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: true,
            signing_identifier: Some("dev.owo.authd".to_owned()),
            team_identifier: None,
            cdhash_bytes: Some(vec![0xaa, 0xbb]),
            designated_requirement: Some("cdhash H\"aabb\"".to_owned()),
        };
        let bare_entry = evaluate_dr_stability(&canon_authd, &bare_insp, None);
        assert!(bare_entry.is_bare_daemon);
        assert!(!bare_entry.dr_stable);
        let app_entry = evaluate_dr_stability(&pty_helper, &bare_insp, None);
        assert!(!app_entry.is_bare_daemon);

        Ok(())
    }
}
