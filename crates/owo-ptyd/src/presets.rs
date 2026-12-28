//! The PTY owner is the sole writer of the editable session catalog.
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::agent_registry::AgentRegistry;
use owo_ctl::session_presets::{
    CustomSessionPreset, SessionPresetError, SessionWorkspaceMode, build_launch_program_and_args,
    expand_tilde_path, sanitize_folder_prefix, validate_agent_kind, validate_folder_prefix,
    validate_preset_list,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::service::{CreateSessionParams, PtydError};

const MAX_BYTES: usize = owo_ctl::MAX_FRAME_BYTES - 4096;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List,
    Get { id: String },
    Upsert { preset: Box<CustomSessionPreset> },
    Remove { id: String },
}

fn invalid(err: impl std::fmt::Display) -> PtydError {
    PtydError::InvalidParams(format!("session preset: {err}"))
}

fn storage(source: io::Error) -> PtydError {
    PtydError::Io {
        context: "session-presets.json".into(),
        source,
    }
}

pub(super) struct Catalog(PathBuf);

impl Catalog {
    pub(super) fn beside(db: &Path) -> Self {
        Self(db.with_file_name("session-presets.json"))
    }

    pub(super) fn missing(&self) -> Result<bool, PtydError> {
        Ok(!self.0.try_exists().map_err(storage)?)
    }

    pub(super) fn import_legacy(&self, value: &Value) -> Result<(), PtydError> {
        if self.missing()? {
            let presets = owo_ctl::session_presets::parse_presets_json(value);
            if !presets.is_empty() {
                self.write(&presets)?;
            }
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<CustomSessionPreset>, PtydError> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.0)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(storage(err)),
        };
        if !file.metadata().map_err(storage)?.is_file() {
            return Err(invalid("expected a regular file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(storage)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("catalog exceeds frame budget"));
        }
        let entries: Vec<CustomSessionPreset> = serde_json::from_slice(&bytes).map_err(invalid)?;
        validate_preset_list(&entries).map_err(invalid)?;
        Ok(entries)
    }

    fn write(&self, entries: &[CustomSessionPreset]) -> Result<(), PtydError> {
        validate_preset_list(entries).map_err(invalid)?;
        let data = serde_json::to_vec_pretty(entries).map_err(invalid)?;
        if data.len() > MAX_BYTES {
            return Err(invalid("catalog exceeds frame budget"));
        }
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .0
            .with_extension(format!("{}.{seq}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)
            .map_err(storage)?;
        if let Err(err) = file
            .write_all(&data)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, &self.0))
        {
            if let Err(cleanup) = fs::remove_file(&temp) {
                eprintln!("ptyd: preset temp cleanup: {cleanup}");
            }
            return Err(storage(err));
        }
        Ok(())
    }

    pub(super) fn dispatch(&self, args: Value) -> Result<Map<String, Value>, PtydError> {
        let op = serde_json::from_value(args).map_err(invalid)?;
        let mut entries = self.read()?;
        let mut out = Map::new();
        match op {
            Operation::List => (),
            Operation::Get { id } => {
                out.insert("preset".into(), json!(lookup(&entries, &id)?));
                return Ok(out);
            }
            Operation::Upsert { preset } => {
                let preset = *preset;
                if let Some(entry) = entries.iter_mut().find(|p| p.id == preset.id) {
                    *entry = preset;
                } else {
                    entries.push(preset);
                }
                self.write(&entries)?;
            }
            Operation::Remove { id } => {
                lookup(&entries, &id)?;
                entries.retain(|p| p.id != id);
                self.write(&entries)?;
            }
        }
        out.insert("presets".into(), json!(entries));
        Ok(out)
    }

    pub(super) fn prepare(
        &self,
        id: &str,
        agents: &AgentRegistry,
        params: &mut CreateSessionParams,
    ) -> Result<Option<PathBuf>, PtydError> {
        if params
            .host_id
            .as_deref()
            .is_some_and(|h| h != owo_ctl::RESERVED_HOST_LOCAL)
            || params
                .transport
                .is_some_and(|t| t != crate::multibox::TransportKind::Local)
        {
            return Err(invalid("session presets require a local PTY"));
        }
        let entries = self.read()?;
        if let Some(preset) = entries.iter().find(|p| p.id == id) {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let mut created = None;
            match &preset.workspace_mode {
                SessionWorkspaceMode::Current => (),
                SessionWorkspaceMode::FixedPath(raw) => {
                    let dir = expand_tilde_path(raw, home.as_deref()).map_err(invalid)?;
                    if !dir.is_dir() {
                        return Err(invalid("workspace is not a directory"));
                    }
                    params.cwd = Some(dir.to_string_lossy().into_owned());
                }
                SessionWorkspaceMode::NewFolder { parent_dir, prefix } => {
                    let parent = expand_tilde_path(parent_dir, home.as_deref()).map_err(invalid)?;
                    let effective = if params.title == preset.name {
                        prefix.clone()
                    } else {
                        sanitize_folder_prefix(&params.title, prefix)
                    };
                    let dir = create_unique_workspace_dir(&parent, &effective, 0).map_err(invalid)?;
                    params.cwd = Some(dir.to_string_lossy().into_owned());
                    created = Some(dir);
                }
            }
            (params.program, params.args) = build_launch_program_and_args(
                &preset.command,
                &preset.args,
                &preset.setup_commands,
            );
            let normalized_kind = validate_agent_kind(&preset.agent_kind).map_err(invalid)?;
            params.agent_kind = (normalized_kind != "shell").then_some(normalized_kind.clone());
            if !preset.auth_providers.is_empty() && params.auth_bindings.is_empty() {
                params.auth_bindings = preset
                    .auth_providers
                    .iter()
                    .map(|p| crate::db::AuthBinding {
                        provider: p.clone(),
                        profile: None,
                    })
                    .collect();
            }
            // Only populate legacy `provider` when no decoupled `auth_bindings` are active so
            // legacy `auth_handoff` on `agent_kind` never falsely restarts decoupled sessions.
            params.provider = if params.auth_bindings.is_empty() && normalized_kind != "shell" {
                Some(normalized_kind)
            } else {
                None
            };
            return Ok(created);
        }

        if let Some(manifest) = agents.list().iter().find(|m| m.id == id) {
            if manifest.id == "shell" {
                params.agent_kind = None;
                params.provider = None;
            } else {
                let cmd = manifest.command.as_deref().ok_or_else(|| {
                    invalid(format!("agent '{}' has no launch command", manifest.id))
                })?;
                (params.program, params.args) =
                    build_launch_program_and_args(cmd, &manifest.args, &[]);
                params.agent_kind = Some(manifest.id.clone());
                params.provider = params
                    .auth_bindings
                    .is_empty()
                    .then(|| manifest.id.clone());
            }
            return Ok(None);
        }

        Err(PtydError::NotFound(format!("session preset or agent {id}")))
    }
}

fn lookup<'a>(
    entries: &'a [CustomSessionPreset],
    id: &str,
) -> Result<&'a CustomSessionPreset, PtydError> {
    entries
        .iter()
        .find(|p| p.id == id)
        .ok_or_else(|| PtydError::NotFound(format!("session preset {id}")))
}

fn utc_stamp_from_ms(now_ms: u64) -> String {
    let secs = if now_ms >= 946_684_800_000 {
        now_ms / 1000
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(now_ms / 1000)
    };
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC, zero external chrono dep).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Atomically creates a unique non-symlink workspace directory under `parent_dir`.
///
/// - Creates `parent_dir` if absent, then canonicalizes it (allowing symlinked parent roots
///   such as macOS `/tmp` -> `/private/tmp` while rejecting dangling symlinks and non-directories).
/// - Uses atomic `fs::create_dir` (`mkdir(2)`) so existing directories or symlink traps at the
///   candidate leaf are never clobbered, appending `-2`, `-3`, ... on collision.
pub fn create_unique_workspace_dir(
    parent_dir: &Path,
    prefix: &str,
    now_ms: u64,
) -> Result<PathBuf, SessionPresetError> {
    let clean_prefix = validate_folder_prefix(prefix)?;
    match fs::metadata(parent_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(SessionPresetError::PathRejected(
                    "parent workspace path exists and is not a directory".into(),
                ));
            }
        }
        Err(_) => {
            if let Ok(sym_meta) = fs::symlink_metadata(parent_dir) {
                if sym_meta.file_type().is_symlink() {
                    return Err(SessionPresetError::PathRejected(
                        "parent workspace directory is a dangling symlink".into(),
                    ));
                }
            }
            fs::create_dir_all(parent_dir)
                .map_err(|err| SessionPresetError::IoFailed(format!("create parent dir: {err}")))?;
        }
    }

    let canon_parent = fs::canonicalize(parent_dir)
        .map_err(|err| SessionPresetError::IoFailed(format!("canonicalize parent dir: {err}")))?;
    let canon_meta = fs::symlink_metadata(&canon_parent)
        .map_err(|err| SessionPresetError::IoFailed(format!("stat parent dir: {err}")))?;
    if canon_meta.file_type().is_symlink() || !canon_meta.is_dir() {
        return Err(SessionPresetError::PathRejected(
            "canonical parent path is not a real directory".into(),
        ));
    }

    let stamp = utc_stamp_from_ms(now_ms);
    for attempt in 0u32..1000 {
        let leaf = if attempt == 0 {
            format!("{clean_prefix}-{stamp}")
        } else {
            format!("{clean_prefix}-{stamp}-{}", attempt + 1)
        };
        let candidate = canon_parent.join(leaf);
        match fs::create_dir(&candidate) {
            Ok(()) => {
                let created_meta = fs::symlink_metadata(&candidate).map_err(|err| {
                    SessionPresetError::IoFailed(format!("stat created workspace dir: {err}"))
                })?;
                if created_meta.file_type().is_symlink() || !created_meta.is_dir() {
                    return Err(SessionPresetError::PathRejected(
                        "created workspace target is not a real directory".into(),
                    ));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SessionPresetError::IoFailed(format!(
                    "create workspace dir: {err}"
                )));
            }
        }
    }
    Err(SessionPresetError::IoFailed(
        "exhausted unique workspace folder attempts".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;
    #[test]
    fn import_once_preserves_deletions_and_rejects_invalid_disk_edits() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "owo-presets-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&root)?;
        let catalog = Catalog::beside(&root.join("ptyd.db"));
        let legacy = json!([{"id":"check","name":"Check","command":"pwd"}]);
        catalog.import_legacy(&legacy)?;
        assert_eq!(
            fs::metadata(&catalog.0)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(catalog.read()?[0].name, "Check");
        catalog.dispatch(json!({"op":"remove","id":"check"}))?;
        catalog.import_legacy(&legacy)?;
        assert!(catalog.read()?.is_empty());
        fs::write(&catalog.0, b"broken")?;
        assert!(
            catalog
                .dispatch(json!({"op":"upsert","preset":legacy[0]}))
                .is_err()
        );
        assert_eq!(fs::read(&catalog.0)?, b"broken");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn create_unique_workspace_dir_never_clobbers_and_refuses_symlinks() -> TestResult {
        let root = std::env::temp_dir().join(format!(
            "owo-preset-ws-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&root)?;

        // Same timestamp creates two distinct directories without clobbering.
        let ts_ms = 1_770_000_000_000_u64;
        let d1 = create_unique_workspace_dir(&root, "agy-ws", ts_ms)?;
        let d2 = create_unique_workspace_dir(&root, "agy-ws", ts_ms)?;
        assert!(d1.is_dir());
        assert!(d2.is_dir());
        assert_ne!(d1, d2);

        // Symlinked parent directory (e.g. macOS `/tmp` -> `/private/tmp`) canonicalizes cleanly.
        let link_parent = root.join("symlink-parent");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&d1, &link_parent)?;
            let d_via_link = create_unique_workspace_dir(&link_parent, "agy-ws", ts_ms)?;
            assert!(d_via_link.is_dir());
            assert!(d_via_link.starts_with(fs::canonicalize(&d1)?));

            // Dangling symlink as parent_dir is rejected fail-closed.
            let dangling = root.join("dangling-parent");
            std::os::unix::fs::symlink(root.join("does-not-exist"), &dangling)?;
            assert!(create_unique_workspace_dir(&dangling, "agy-ws", ts_ms).is_err());

            // Pre-existing symlink at the next candidate leaf is never followed/clobbered.
            let next_stamp = utc_stamp_from_ms(ts_ms + 5_000);
            let trap_leaf = fs::canonicalize(&root)?.join(format!("trap-{next_stamp}"));
            std::os::unix::fs::symlink(&d1, &trap_leaf)?;
            let d3 = create_unique_workspace_dir(&root, "trap", ts_ms + 5_000)?;
            assert_ne!(d3, trap_leaf);
            assert!(d3.is_dir());
            assert!(!fs::symlink_metadata(&d3)?.file_type().is_symlink());
        }

        // `setup_commands` join with `&&` so failing setup aborts before `exec`.
        let (prog, args) = build_launch_program_and_args(
            "claude",
            &["--model".into(), "sonnet".into()],
            &["mkdir -p .work".into(), "cd .work".into()],
        );
        assert_eq!(prog, "/bin/zsh");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-ilc");
        assert_eq!(
            args[1],
            "mkdir -p .work && cd .work && exec 'claude' '--model' 'sonnet'"
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn preset_icon_persists_roundtrips_and_rejects_unknown_slug() -> TestResult {
        let root = std::env::temp_dir().join(format!(
            "owo-preset-icon-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&root)?;
        let catalog = Catalog::beside(&root.join("ptyd.db"));

        // Valid allowlisted icon persists to session-presets.json and round-trips via list/get.
        let saved = catalog.dispatch(json!({
            "op": "upsert",
            "preset": {
                "id": "bot-dev",
                "name": "Bot Dev",
                "agent_kind": "shell",
                "icon": "helper",
                "command": "zsh"
            }
        }))?;
        assert_eq!(saved["presets"][0]["icon"], "helper");
        let got = catalog.dispatch(json!({"op": "get", "id": "bot-dev"}))?;
        assert_eq!(got["preset"]["icon"], "helper");
        let raw_disk = fs::read_to_string(&catalog.0)?;
        assert!(raw_disk.contains("\"icon\": \"helper\""), "{raw_disk}");

        // Legacy session-presets.json without `icon` loads cleanly via list/get with icon omitted.
        let legacy_dir = root.join("legacy");
        fs::create_dir_all(&legacy_dir)?;
        let legacy_catalog = Catalog::beside(&legacy_dir.join("ptyd.db"));
        fs::write(
            &legacy_catalog.0,
            r#"[{"id":"legacy-sh","name":"Legacy Shell","agent_kind":"shell","workspace_mode":"current","command":"zsh"}]"#,
        )?;
        let legacy_list = legacy_catalog.dispatch(json!({"op": "list"}))?;
        assert_eq!(legacy_list["presets"][0]["id"], "legacy-sh");
        assert!(legacy_list["presets"][0].get("icon").is_none());
        let legacy_get = legacy_catalog.dispatch(json!({"op": "get", "id": "legacy-sh"}))?;
        assert!(legacy_get["preset"].get("icon").is_none());

        // Unknown icon slug fails closed without mutating session-presets.json.
        let Err(err) = catalog.dispatch(json!({
            "op": "upsert",
            "preset": {
                "id": "bot-dev",
                "name": "Bot Dev",
                "agent_kind": "shell",
                "icon": "not-allowlisted",
                "command": "zsh"
            }
        })) else {
            return Err("invalid icon must fail closed".into());
        };
        assert!(
            matches!(err, PtydError::InvalidParams(ref msg) if msg.contains("unsupported preset icon")),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&catalog.0)?, raw_disk);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn prepare_falls_back_to_agent_manifest_and_prefers_custom_preset() -> TestResult {
        use owo_ctl::agent_registry::AgentManifest;

        let root = std::env::temp_dir().join(format!(
            "owo-preset-manifest-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&root)?;
        let catalog = Catalog::beside(&root.join("ptyd.db"));

        let pi_manifest = AgentManifest {
            schema_version: 1,
            id: "pi".into(),
            name: "Pi Coding Agent".into(),
            short_label: Some("Pi".into()),
            monogram: Some("PI".into()),
            command: Some("pi".into()),
            args: vec!["--flag".into()],
            process_aliases: vec!["pi".into()],
            icon: Some("helper".into()),
            auth_provider: None,
            show_in_picker: true,
            effort_args: Default::default(),
            initial_prompt_mode: None,
        };
        let no_cmd_manifest = AgentManifest {
            schema_version: 1,
            id: "detect-only".into(),
            name: "Detect Only".into(),
            short_label: None,
            monogram: None,
            command: None,
            args: Vec::new(),
            process_aliases: vec!["detect-only".into()],
            icon: None,
            auth_provider: None,
            show_in_picker: false,
            effort_args: Default::default(),
            initial_prompt_mode: None,
        };
        let registry = AgentRegistry::from_manifests([pi_manifest, no_cmd_manifest]);

        let blank_params = || -> Result<CreateSessionParams, serde_json::Error> {
            serde_json::from_value(json!({"title": "Pi", "spawn_pty": false}))
        };

        // 1. Falls back to AgentManifest when no custom preset with id "pi" exists.
        let mut p1 = blank_params()?;
        assert!(catalog.prepare("pi", &registry, &mut p1)?.is_none());
        assert_eq!(p1.program, "pi");
        assert_eq!(p1.args, vec!["--flag"]);
        assert_eq!(p1.provider.as_deref(), Some("pi"));

        // 2. Manifest without `command` fails closed instead of guessing binary.
        let mut p_no_cmd = blank_params()?;
        assert!(catalog.prepare("detect-only", &registry, &mut p_no_cmd).is_err());

        // 3. Built-in `shell` manifest resolves cleanly with provider = None.
        let mut p_shell = blank_params()?;
        assert!(catalog.prepare("shell", &registry, &mut p_shell)?.is_none());
        assert_eq!(p_shell.program, "/bin/sh");
        assert_eq!(p_shell.provider, None);

        // 4. Custom preset with same id "pi" overrides AgentManifest.
        catalog.dispatch(json!({
            "op": "upsert",
            "preset": {
                "id": "pi",
                "name": "Custom Pi",
                "agent_kind": "pi",
                "command": "/bin/sh",
                "args": ["-c", "exec /bin/cat"]
            }
        }))?;
        let mut p2 = blank_params()?;
        assert!(catalog.prepare("pi", &registry, &mut p2)?.is_none());
        assert_eq!(p2.program, "/bin/sh");
        assert_eq!(p2.args, vec!["-c", "exec /bin/cat"]);
        assert_eq!(p2.provider.as_deref(), Some("pi"));

        // 5. Corrupt session-presets.json fails closed instead of silently falling back.
        fs::write(&catalog.0, b"{corrupt")?;
        let mut p3 = blank_params()?;
        assert!(catalog.prepare("pi", &registry, &mut p3).is_err());

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
