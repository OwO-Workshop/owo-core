//! Unified macOS TCC Permissions Registry, offline `Security.framework` Designated
//! Requirement (DR) Auditor, and display-blind System Settings deep-link guide for `owo-authd`.
//!
//! Strictly Zone B1 zero-network: all `Security.framework` calls pass `kSecCSNoNetworkAccess`
//! and zero network crates or `std::net::` calls exist anywhere in this module.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::AuthError;
use crate::secret_guard::reject_raw_credentials;

/// Reserved permission slug populated by `auth.perm_audit` representing bundle DR stability.
/// Rejected by `auth.perm_report` so callers cannot spoof DR audit results.
pub const CODE_SIGNING_PERMISSION_ID: &str = "code_signing";

/// Retained `StateTable` key published by `owo-authd` under `service_id = "auth"`.
pub const STATE_KEY_PERMISSIONS_LOCAL: &str = "permissions.local";

/// Canonical `permissions.local` / `auth.perm_list` schema version.
pub const PERMISSIONS_REGISTRY_SCHEMA_VERSION: u32 = 1;

/// Environment variable overriding `/Applications` + `~/Applications` bundle discovery.
/// An explicitly empty value (`OWO_APP_BUNDLE_DIRS=""`) disables host scanning for hermetic CI.
pub const OWO_APP_BUNDLE_DIRS_ENV: &str = "OWO_APP_BUNDLE_DIRS";

/// Maximum entries accepted in a single `auth.perm_report` batch.
pub const MAX_PERM_REPORT_BATCH: usize = 32;

/// Maximum bundle paths accepted in a single `auth.perm_audit` call.
pub const MAX_PERM_AUDIT_BUNDLES: usize = 32;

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

impl fmt::Display for TccStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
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
pub struct PermissionGuideMeta {
    pub id: &'static str,
    pub label: &'static str,
    pub settings_url: &'static str,
    pub settings_pane: &'static str,
    pub requires_app_restart: bool,
}

/// Canonical macOS permissions catalog supported by `owo-authd`.
pub const PERMISSION_CATALOG: &[PermissionGuideMeta] = &[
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
        id: CODE_SIGNING_PERMISSION_ID,
        label: "Code Signing (Designated Requirement)",
        settings_url: "x-apple.systempreferences:com.apple.preference.security?Privacy",
        settings_pane: "Privacy & Security",
        requires_app_restart: false,
    },
];

/// Looks up static metadata for a canonical permission ID.
#[must_use]
pub fn lookup_permission_meta(permission: &str) -> Option<&'static PermissionGuideMeta> {
    PERMISSION_CATALOG.iter().find(|meta| meta.id == permission)
}

/// Maps a known OwO bundle identifier to its friendly display name.
#[must_use]
pub fn app_display_name(bundle_id: &str) -> String {
    match bundle_id {
        "dev.owo.mux" => "OwO Mux".to_owned(),
        "dev.owo.speak" => "OwO Speak".to_owned(),
        "dev.owo.macros" | "dev.owo.macrosd" => "OwO Macros".to_owned(),
        "dev.owo.hardware" | "dev.owo.hw-broker" => "OwO Hardware".to_owned(),
        "dev.owo.print" => "OwO Print".to_owned(),
        "dev.owo.buddy" => "OwO Buddy".to_owned(),
        other => other.to_owned(),
    }
}

/// Validates a reverse-DNS bundle identifier (e.g. `dev.owo.mux`).
pub fn validate_bundle_id(bundle_id: &str) -> Result<(), AuthError> {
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
pub fn validate_permission_id(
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
pub fn validate_dr_fingerprint(fingerprint: &str) -> Result<(), AuthError> {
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
pub fn validate_team_id(team_id: &str) -> Result<(), AuthError> {
    if team_id.is_empty() || team_id.len() > 32 || !team_id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(AuthError::InvalidParams(format!(
            "expected_team_id '{team_id}' must be 1..=32 ASCII alphanumeric characters"
        )));
    }
    Ok(())
}

/// Validates an explicit `.app` bundle path passed to `auth.perm_audit`.
pub fn validate_bundle_path(raw: &str) -> Result<PathBuf, AuthError> {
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
    reject_raw_credentials("bundle_path", raw)?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(AuthError::InvalidParams(format!(
            "bundle path '{raw}' must be an absolute path"
        )));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(AuthError::InvalidParams(format!(
            "bundle path '{raw}' must not contain '..' traversal segments"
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
pub fn record_has_unstable_dr(rec: &HostPermissionRecord) -> bool {
    !rec.dr_stable && (rec.dr_fingerprint.is_some() || rec.permission == CODE_SIGNING_PERMISSION_ID)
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
    pub fn into_entries(self) -> Result<(Option<String>, String, Vec<PermReportEntry>), AuthError> {
        validate_bundle_id(&self.bundle_id)?;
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
        Ok((self.host_id, self.bundle_id, entries))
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
    pub designated_requirement_bytes: Option<Vec<u8>>,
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
                    let has_ou = dr.contains("subject.OU") && dr.contains(team);
                    if !has_ou {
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

    let cdhash = inspection.cdhash_bytes.as_deref().map(hex_encode_lower);
    let dr_fingerprint = if let Some(ref dr_bytes) = inspection.designated_requirement_bytes {
        format!("sha256:{}", &sha256_hex(dr_bytes)[..32])
    } else if let Some(ref dr_text) = inspection.designated_requirement {
        format!("sha256:{}", &sha256_hex(dr_text.as_bytes())[..32])
    } else if let Some(ref hash_hex) = cdhash {
        let end = hash_hex.len().min(32);
        format!("cdhash:{}", &hash_hex[..end])
    } else {
        "unsigned".to_owned()
    };

    let dr_stable = issues.is_empty();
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

/// Builds a display-blind plain-English approval walkthrough + verified System Settings URL.
pub fn build_permission_guide(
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
    })
}

/// Discovers installed `OwO *.app` bundles from `OWO_APP_BUNDLE_DIRS` (if set) or
/// `/Applications` and `$HOME/Applications`. Rejects symlinks and `..` traversal.
pub fn discover_owo_app_bundles() -> Result<Vec<PathBuf>, AuthError> {
    let dirs = resolve_app_bundle_dirs(
        std::env::var_os(OWO_APP_BUNDLE_DIRS_ENV).as_deref(),
        std::env::var_os("HOME").as_deref(),
    )?;
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut dir_apps = Vec::new();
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
                    dir_apps.push(path);
                }
            }
        }
        dir_apps.sort();
        for app in dir_apps {
            if seen.insert(app.clone()) {
                found.push(app);
            }
        }
    }
    Ok(found)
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
            if !dir.is_absolute() || dir.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(AuthError::InvalidParams(format!(
                    "{OWO_APP_BUNDLE_DIRS_ENV} entry '{}' must be an absolute path without '..'",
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
                .components()
                .any(|c| matches!(c, Component::ParentDir))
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

/// Extracts `CFBundleIdentifier` from `<bundle>/Contents/Info.plist` when present in XML plist form.
fn read_info_plist_bundle_id(bundle_path: &Path) -> Option<String> {
    let plist_path = bundle_path.join("Contents").join("Info.plist");
    let meta = fs::symlink_metadata(&plist_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let content = fs::read_to_string(&plist_path).ok()?;
    let key_tag = "<key>CFBundleIdentifier</key>";
    let after_key = content.split_once(key_tag)?.1;
    let after_str_open = after_key.split_once("<string>")?.1;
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
    let plist_bundle_id = read_info_plist_bundle_id(bundle_path);
    let inspection = macos_security::inspect_static_code(
        bundle_path,
        meta.is_dir(),
        plist_bundle_id.as_deref(),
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
    use std::ffi::{c_char, c_void, CStr};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use crate::error::AuthError;
    use crate::permissions::{validate_bundle_id, BundleSigningInspection};

    const ERR_SEC_SUCCESS: i32 = 0;
    const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
    const K_SEC_CS_CHECK_ALL_ARCHITECTURES: u32 = 1 << 0;
    const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
    const K_SEC_CS_REQUIREMENT_INFORMATION: u32 = 1 << 2;
    const K_SEC_CS_NO_NETWORK_ACCESS: u32 = 1 << 29;
    const K_SEC_CODE_SIGNATURE_ADHOC: u32 = 0x0002;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const MAX_CF_STRING_BYTES: usize = 8_192;
    const MAX_CF_DATA_BYTES: usize = 65_536;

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
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringGetTypeID() -> usize;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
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
        fn SecRequirementCopyData(
            requirement: *const c_void,
            flags: u32,
            data: *mut *const c_void,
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
        let mut buf = vec![0u8; MAX_CF_STRING_BYTES];
        // SAFETY: `buf` is writable for `MAX_CF_STRING_BYTES` bytes.
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr().cast::<c_char>(),
                MAX_CF_STRING_BYTES as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
        Some(cstr.to_string_lossy().into_owned())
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
        if len_usize > MAX_CF_DATA_BYTES {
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
        // SAFETY: `dict` is a valid CFDictionaryRef and `key` is a static CFStringRef.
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

    pub(super) fn inspect_static_code(
        bundle_path: &Path,
        is_dir: bool,
        plist_bundle_id: Option<&str>,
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
            let fallback_id = resolve_bundle_id(plist_bundle_id, None, bundle_path)?;
            return Ok(BundleSigningInspection {
                bundle_id: fallback_id,
                signature_valid: false,
                validity_status: create_status,
                is_adhoc: false,
                signing_identifier: None,
                team_identifier: None,
                cdhash_bytes: None,
                designated_requirement: None,
                designated_requirement_bytes: None,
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
                K_SEC_CS_SIGNING_INFORMATION | K_SEC_CS_REQUIREMENT_INFORMATION,
                &mut info_raw,
            )
        };
        let (signing_identifier, team_identifier, is_adhoc, cdhash_bytes) =
            if info_status == ERR_SEC_SUCCESS {
                if let Some(info) = OwnedCfRef::new(info_raw) {
                    // SAFETY: `kSecCodeInfo*` are valid static CFStringRef symbols from Security.framework.
                    let sig_id = unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoIdentifier) };
                    let team_id =
                        unsafe { cf_dict_string(info.as_ptr(), kSecCodeInfoTeamIdentifier) };
                    let flags = unsafe { cf_dict_u32(info.as_ptr(), kSecCodeInfoFlags) }.unwrap_or(0);
                    let cdhash = unsafe { cf_dict_data(info.as_ptr(), kSecCodeInfoUnique) };
                    (
                        sig_id,
                        team_id,
                        (flags & K_SEC_CODE_SIGNATURE_ADHOC) != 0,
                        cdhash,
                    )
                } else {
                    (None, None, false, None)
                }
            } else {
                (None, None, false, None)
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
        let (designated_requirement, designated_requirement_bytes) =
            if req_status == ERR_SEC_SUCCESS {
                if let Some(req) = OwnedCfRef::new(req_raw) {
                    let mut text_raw: *const c_void = ptr::null();
                    // SAFETY: `req` is a valid SecRequirementRef.
                    let text_ok = unsafe {
                        SecRequirementCopyString(
                            req.as_ptr(),
                            K_SEC_CS_DEFAULT_FLAGS,
                            &mut text_raw,
                        )
                    };
                    let dr_text = if text_ok == ERR_SEC_SUCCESS {
                        OwnedCfRef::new(text_raw).and_then(|s| cf_string_to_rust(s.as_ptr()))
                    } else {
                        None
                    };

                    let mut data_raw: *const c_void = ptr::null();
                    // SAFETY: `req` is a valid SecRequirementRef.
                    let data_ok = unsafe {
                        SecRequirementCopyData(req.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut data_raw)
                    };
                    let dr_bytes = if data_ok == ERR_SEC_SUCCESS {
                        OwnedCfRef::new(data_raw).and_then(|d| cf_data_to_vec(d.as_ptr()))
                    } else {
                        None
                    };
                    (dr_text, dr_bytes)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };

        let bundle_id =
            resolve_bundle_id(plist_bundle_id, signing_identifier.as_deref(), bundle_path)?;

        Ok(BundleSigningInspection {
            bundle_id,
            signature_valid,
            validity_status,
            is_adhoc,
            signing_identifier,
            team_identifier,
            cdhash_bytes,
            designated_requirement,
            designated_requirement_bytes,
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
        let sanitized: String = stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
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

fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 returning 64 lowercase hex characters (zero external crates).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len().saturating_add(72));
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    hex_encode_lower(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_test_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn evaluate_dr_stability_accepts_unified_team_id_dr_and_rejects_adhoc() {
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
            designated_requirement_bytes: Some(b"dr-bytes-team".to_vec()),
        };
        let stable_verdict =
            evaluate_dr_stability(Path::new("/Applications/OwO Mux.app"), &stable, Some("AB12CD34EF"));
        assert!(stable_verdict.dr_stable);
        assert!(stable_verdict.issues.is_empty());
        assert!(stable_verdict.dr_fingerprint.starts_with("sha256:"));

        let mismatch_team =
            evaluate_dr_stability(Path::new("/Applications/OwO Mux.app"), &stable, Some("ZZZZZZZZZZ"));
        assert!(!mismatch_team.dr_stable);
        assert!(mismatch_team.issues.iter().any(|i| i.contains("Team ID")));

        let adhoc = BundleSigningInspection {
            bundle_id: "dev.owo.mux".to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: true,
            signing_identifier: Some("dev.owo.mux".to_owned()),
            team_identifier: None,
            cdhash_bytes: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            designated_requirement: Some("cdhash H\"deadbeef\"".to_owned()),
            designated_requirement_bytes: Some(b"dr-bytes-adhoc".to_vec()),
        };
        let adhoc_verdict =
            evaluate_dr_stability(Path::new("/Applications/OwO Mux.app"), &adhoc, None);
        assert!(!adhoc_verdict.dr_stable);
        assert!(adhoc_verdict.is_adhoc);
        assert!(adhoc_verdict.issues.iter().any(|i| i.contains("ad-hoc")));
        assert!(adhoc_verdict.issues.iter().any(|i| i.contains("cdhash")));
    }

    #[test]
    fn perm_report_rejects_code_signing_spoofing_and_duplicates() {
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
    }
}
