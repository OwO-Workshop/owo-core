//! Shared permission wire helpers, canonical bundle aliases, user-facing copy, and Fleet Health
//! aggregation for OwO daemons. Pure (zero I/O) so `owo-authd`, `owo-mux`, and `owo-buddyd` share
//! one rule without sibling crate imports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical `auth:fleet.health` `StateTable` key published by `owo-authd`.
pub const STATE_KEY_FLEET_HEALTH: &str = "fleet.health";

/// Canonical Print bundle used in `auth.perm_report`. Packaging may still ship `dev.owo.printd`.
pub const CANONICAL_PRINT_BUNDLE_ID: &str = "dev.owo.print";

/// Legacy Print bundle accepted as an alias during packaging cutover.
pub const LEGACY_PRINT_BUNDLE_ID: &str = "dev.owo.printd";

/// Compact Fleet Health counts shared by Buddy, Mux, CLI, and MCP readers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetHealthSummary {
    /// `true` when `owod` answered `service.health`.
    pub owod_ok: bool,
    /// Count of online daemons including `owod`.
    pub online_daemons: usize,
    /// Count of known daemons including `owod`.
    pub total_daemons: usize,
    /// Daemons whose running commit disagrees with `updater:status`.
    pub version_mismatch_count: usize,
    /// Deduplicated permissions that still need user action.
    pub permissions_needing_action: usize,
}

/// Maps a service id to the canonical reverse-DNS bundle identifier.
#[must_use]
pub fn canonical_bundle_id_for_service(service_id: &str) -> String {
    match service_id {
        "mux" => "dev.owo.mux".to_owned(),
        "speak" => "dev.owo.speak".to_owned(),
        "macros" => "dev.owo.macros".to_owned(),
        "hw" | "hardware" => "dev.owo.hw-broker".to_owned(),
        "print" | "printd" => CANONICAL_PRINT_BUNDLE_ID.to_owned(),
        "frame" => "dev.owo.frame".to_owned(),
        "buddy" => "dev.owo.buddy".to_owned(),
        "ptyd" => "dev.owo.ptyd".to_owned(),
        "auth" => "dev.owo.authd".to_owned(),
        "owod" => "dev.owo.owod".to_owned(),
        other if other.contains('.') => canonical_bundle_id(other),
        other => format!("dev.owo.{other}"),
    }
}

/// Canonicalizes known bundle aliases (`dev.owo.printd` → `dev.owo.print`).
#[must_use]
pub fn canonical_bundle_id(bundle_id: &str) -> String {
    match bundle_id.trim() {
        "dev.owo-workshop.owo-speak" => "dev.owo.speak".to_owned(),
        "dev.owo.macrosd" => "dev.owo.macros".to_owned(),
        "dev.owo.hardware" => "dev.owo.hw-broker".to_owned(),
        "dev.owo.buddyd" => "dev.owo.buddy".to_owned(),
        LEGACY_PRINT_BUNDLE_ID => CANONICAL_PRINT_BUNDLE_ID.to_owned(),
        other => other.to_owned(),
    }
}

/// Maps a reverse-DNS bundle identifier to its OwO service ID.
#[must_use]
pub fn service_id_for_bundle(bundle_id: &str) -> String {
    match canonical_bundle_id(bundle_id).as_str() {
        "dev.owo.mux" => "mux".to_owned(),
        "dev.owo.speak" => "speak".to_owned(),
        "dev.owo.macros" => "macros".to_owned(),
        "dev.owo.hw-broker" => "hw".to_owned(),
        CANONICAL_PRINT_BUNDLE_ID => "print".to_owned(),
        "dev.owo.frame" => "frame".to_owned(),
        "dev.owo.buddy" => "buddy".to_owned(),
        "dev.owo.ptyd" => "ptyd".to_owned(),
        "dev.owo.authd" => "auth".to_owned(),
        other => other.to_owned(),
    }
}

/// User-facing product name for a canonical bundle identifier.
#[must_use]
pub fn app_display_name_for_bundle(bundle_id: &str) -> String {
    match canonical_bundle_id(bundle_id).as_str() {
        "dev.owo.mux" => "OwO Mux".to_owned(),
        "dev.owo.speak" => "OwO Speak".to_owned(),
        "dev.owo.macros" => "OwO Macros".to_owned(),
        "dev.owo.hw-broker" => "OwO Hardware".to_owned(),
        CANONICAL_PRINT_BUNDLE_ID => "OwO Print".to_owned(),
        "dev.owo.frame" => "OwO Frame".to_owned(),
        "dev.owo.buddy" => "OwO Buddy".to_owned(),
        other => other.to_owned(),
    }
}

/// Authoritative "why we need this" copy keyed by permission, with product-accurate camera text.
#[must_use]
pub fn permission_why_copy(permission_id: &str) -> &'static str {
    permission_why_copy_for_bundle(permission_id, None)
}

/// Product-accurate why-copy. Camera always attributes capture to OwO Speak.
#[must_use]
pub fn permission_why_copy_for_bundle(permission_id: &str, bundle_id: Option<&str>) -> &'static str {
    let _ = bundle_id;
    match permission_id {
        "accessibility" => {
            "Lets OwO Speak paste dictated text and OwO Macros trigger global shortcuts."
        }
        "input_monitoring" => {
            "Lets OwO Macros and OwO Hardware read global hotkeys and OwO Pad keys."
        }
        "microphone" => "Lets OwO Speak capture voice dictation locally on Apple Silicon.",
        "speech_recognition" => {
            "Lets OwO Speak transcribe dictation on-device with zero cloud uploads."
        }
        "screen_recording" => {
            "Lets OwO capture window context only when explicitly requested by a tool."
        }
        "camera" => "Lets OwO Speak capture local camera overlay feeds when you enable it.",
        "automation" => "Lets OwO coordinate macOS app actions you explicitly trigger.",
        "full_disk_access" => {
            "Optional broad disk access for backups and protected system folders."
        }
        "local_network" => "Lets OwO Print discover local printers and LAN devices.",
        "bluetooth" => "Lets OwO connect to nearby Bluetooth peripherals when enabled.",
        "notifications" => "Shows completion alerts for builds, updates, and long agent runs.",
        "documents_folder" | "documents" => {
            "Lets OwO read workspace git repos, artifacts, and dragged files in Documents."
        }
        "downloads_folder" | "downloads" => {
            "Lets OwO read dragged files and workspace items inside Downloads."
        }
        "desktop_folder" | "desktop" => {
            "Lets OwO read dragged files and workspace items on your Desktop."
        }
        "developer_tools" => {
            "Lets OwO run local developer tooling without repeated Gatekeeper checks."
        }
        "code_signing" => {
            "Stable Apple Team-ID signing keeps macOS privacy grants across updates."
        }
        _ => "Required by this OwO app to perform macOS system actions on your behalf.",
    }
}

/// Builds an `auth.perm_report` argument object for one permission.
#[must_use]
pub fn auth_perm_report_args(bundle_id: &str, permission: &str, status: &str) -> Value {
    serde_json::json!({
        "host_id": "local",
        "bundle_id": canonical_bundle_id(bundle_id),
        "permission": permission,
        "status": status,
    })
}

/// Reads a previously published `auth:fleet.health` projection when present.
#[must_use]
pub fn fleet_health_from_state_entries(state_entries: &[Value]) -> Option<FleetHealthSummary> {
    for entry in state_entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("service_id").and_then(Value::as_str) != Some("auth") {
            continue;
        }
        if obj.get("key").and_then(Value::as_str) != Some(STATE_KEY_FLEET_HEALTH) {
            continue;
        }
        let Some(payload) = obj.get("payload") else {
            continue;
        };
        return serde_json::from_value(payload.clone()).ok();
    }
    None
}

/// Computes Fleet Health from raw `service.health` and `state.get` payloads.
#[must_use]
pub fn summarize_fleet_health(
    health: Option<&Map<String, Value>>,
    state_entries: &[Value],
) -> FleetHealthSummary {
    if let Some(projected) = fleet_health_from_state_entries(state_entries) {
        return projected;
    }
    let owod_ok = health.is_some();
    let mut online_daemons = usize::from(owod_ok);
    let mut total_daemons = usize::from(owod_ok);
    let mut installed_commits: BTreeMap<String, String> = BTreeMap::new();
    struct PermActionAgg {
        required_override: Option<bool>,
        non_granted: bool,
        requires_restart_granted: bool,
        dr_unstable: bool,
        latched: bool,
    }
    let mut perm_aggs: BTreeMap<(String, String), PermActionAgg> = BTreeMap::new();

    for entry in state_entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let svc = obj.get("service_id").and_then(Value::as_str).unwrap_or("");
        let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if svc == "updater" && key == "status"
            && let Some(commits) = payload.get("installed_commits").and_then(Value::as_object)
        {
            for (prod, sha) in commits {
                if let Some(s) = sha.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                    installed_commits
                        .insert(prod.trim().to_ascii_lowercase(), s.to_ascii_lowercase());
                }
            }
        }
        let is_auth_perms = svc == "auth" && key == "permissions.local";
        if is_auth_perms || key == "permissions" || key.ends_with(":permissions") {
            let perms = payload
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| payload.get("permissions").and_then(Value::as_array));
            if let Some(perms) = perms {
                for perm in perms {
                    let Some(pobj) = perm.as_object() else {
                        continue;
                    };
                    let perm_id = pobj
                        .get("id")
                        .or_else(|| pobj.get("permission"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    let owner_key = pobj
                        .get("bundle_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map_or_else(
                            || canonical_bundle_id_for_service(svc),
                            canonical_bundle_id,
                        );
                    let required_explicit = pobj.get("required").and_then(Value::as_bool);
                    let status = pobj
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown")
                        .to_ascii_lowercase();
                    let requires_restart = pobj
                        .get("requires_restart")
                        .or_else(|| pobj.get("requires_app_restart"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dr_unstable = pobj.get("dr_stable").and_then(Value::as_bool) == Some(false)
                        && (pobj
                            .get("dr_fingerprint")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                            || perm_id == "code_signing");
                    let latched = status != "granted"
                        && (pobj
                            .get("latched")
                            .or_else(|| pobj.get("paused"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || matches!(status.as_str(), "latched" | "paused"));
                    let agg = perm_aggs.entry((owner_key, perm_id.to_owned())).or_insert(
                        PermActionAgg {
                            required_override: None,
                            non_granted: false,
                            requires_restart_granted: false,
                            dr_unstable: false,
                            latched: false,
                        },
                    );
                    if let Some(req) = required_explicit {
                        agg.required_override = Some(req);
                    }
                    if !is_auth_perms {
                        agg.non_granted = status != "granted";
                        agg.requires_restart_granted = status == "granted" && requires_restart;
                        agg.latched = status != "granted" && (agg.latched || latched);
                    } else {
                        agg.non_granted = agg.non_granted || status != "granted";
                        agg.requires_restart_granted = agg.requires_restart_granted
                            || (status == "granted" && requires_restart);
                        agg.latched = agg.latched || latched;
                    }
                    agg.dr_unstable = agg.dr_unstable || dr_unstable;
                }
            }
            if is_auth_perms {
                for arr_key in ["latched_folders", "paused_scopes"] {
                    if let Some(entries) = payload.get(arr_key).and_then(Value::as_array) {
                        for item in entries {
                            let (owner_key, perm_id) = match item {
                                Value::String(s) => {
                                    ("dev.owo.mux".to_owned(), normalize_folder_slug(s))
                                }
                                Value::Object(m) => {
                                    let bid = m
                                        .get("bundle_id")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map_or_else(
                                            || "dev.owo.mux".to_owned(),
                                            canonical_bundle_id,
                                        );
                                    let raw = m
                                        .get("permission")
                                        .or_else(|| m.get("id"))
                                        .or_else(|| m.get("scope"))
                                        .or_else(|| m.get("folder"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    (bid, normalize_folder_slug(raw))
                                }
                                _ => continue,
                            };
                            if perm_id.is_empty() {
                                continue;
                            }
                            let agg = perm_aggs.entry((owner_key, perm_id)).or_insert(PermActionAgg {
                                required_override: Some(true),
                                non_granted: true,
                                requires_restart_granted: false,
                                dr_unstable: false,
                                latched: true,
                            });
                            agg.latched = true;
                            agg.non_granted = true;
                        }
                    }
                }
            }
        }
    }

    let permissions_needing_action = perm_aggs
        .values()
        .filter(|agg| {
            let required = agg.required_override.unwrap_or(true);
            (required && agg.non_granted)
                || agg.requires_restart_granted
                || agg.dr_unstable
                || agg.latched
        })
        .count();

    let mut version_mismatch_count = 0usize;
    if let Some(health_map) = health {
        let hub_commit = health_map
            .get("build_commit")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        if let (Some(running), Some(expected)) = (hub_commit.as_deref(), installed_commits.get("core"))
            && !commits_match(running, expected)
        {
            version_mismatch_count = version_mismatch_count.saturating_add(1);
        }

        if let Some(services) = health_map.get("services").and_then(Value::as_array) {
            for svc in services {
                let Some(obj) = svc.as_object() else {
                    continue;
                };
                let sid = obj.get("service_id").and_then(Value::as_str).unwrap_or("");
                if sid.is_empty() || sid == "owod" || sid == "mux" {
                    continue;
                }
                total_daemons = total_daemons.saturating_add(1);
                let online = obj.get("online").and_then(Value::as_bool).unwrap_or(false);
                if online {
                    online_daemons = online_daemons.saturating_add(1);
                    let commit = obj
                        .get("build_commit")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase());
                    let product = match sid {
                        "speak" => "speak",
                        "macros" => "macros",
                        "harness" => "harness",
                        "frame" => "frame",
                        _ => "core",
                    };
                    if let (Some(running), Some(expected)) =
                        (commit.as_deref(), installed_commits.get(product))
                        && !commits_match(running, expected)
                    {
                        version_mismatch_count = version_mismatch_count.saturating_add(1);
                    }
                }
            }
        }
    }

    FleetHealthSummary {
        owod_ok,
        online_daemons,
        total_daemons,
        version_mismatch_count,
        permissions_needing_action,
    }
}

fn normalize_folder_slug(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "documents" | "documents_folder" => "documents_folder".to_owned(),
        "downloads" | "downloads_folder" => "downloads_folder".to_owned(),
        "desktop" | "desktop_folder" => "desktop_folder".to_owned(),
        other => other.to_owned(),
    }
}

fn commits_match(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn print_alias_canonicalizes_to_dev_owo_print() {
        assert_eq!(canonical_bundle_id("dev.owo.printd"), "dev.owo.print");
        assert_eq!(canonical_bundle_id_for_service("print"), "dev.owo.print");
        assert_eq!(service_id_for_bundle("dev.owo.printd"), "print");
    }

    #[test]
    fn camera_why_copy_attributes_speak_never_frame() {
        let copy = permission_why_copy("camera");
        assert!(copy.contains("OwO Speak"), "{copy}");
        assert!(!copy.contains("OwO Frame"), "{copy}");
    }

    #[test]
    fn fleet_health_prefers_authd_projection() {
        let entries = vec![json!({
            "service_id": "auth",
            "key": "fleet.health",
            "payload": {
                "owod_ok": true,
                "online_daemons": 4,
                "total_daemons": 5,
                "version_mismatch_count": 1,
                "permissions_needing_action": 2
            }
        })];
        let summary = summarize_fleet_health(None, &entries);
        assert_eq!(summary.online_daemons, 4);
        assert_eq!(summary.permissions_needing_action, 2);
        assert_eq!(summary.version_mismatch_count, 1);
    }

    #[test]
    fn perm_report_args_canonicalize_print_bundle() {
        let args = auth_perm_report_args("dev.owo.printd", "local_network", "denied");
        assert_eq!(args["bundle_id"], json!("dev.owo.print"));
    }

    #[test]
    fn fleet_health_counts_latched_folders() {
        let health = json!({"services": []});
        let entries = vec![json!({
            "service_id": "auth",
            "key": "permissions.local",
            "payload": {
                "items": [],
                "latched_folders": ["documents_folder"]
            }
        })];
        let summary = summarize_fleet_health(health.as_object(), &entries);
        assert_eq!(summary.permissions_needing_action, 1);
        assert!(summary.owod_ok);
    }

    #[test]
    fn fleet_health_without_hub_health_is_not_ok() {
        let entries = vec![json!({
            "service_id": "auth",
            "key": "permissions.local",
            "payload": {
                "items": [
                    {
                        "bundle_id": "dev.owo.print",
                        "permission": "local_network",
                        "status": "denied",
                        "required": true
                    },
                    {
                        "bundle_id": "dev.owo.speak",
                        "permission": "camera",
                        "status": "denied",
                        "required": true
                    }
                ]
            }
        })];
        let summary = summarize_fleet_health(None, &entries);
        assert!(!summary.owod_ok);
        assert_eq!(summary.permissions_needing_action, 2);
    }
}
