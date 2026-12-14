//! The PTY owner is the sole writer of the editable session catalog.
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::session_presets::{
    CustomSessionPreset, SessionPresetError, SessionWorkspaceMode, build_launch_program_and_args,
    expand_tilde_path, sanitize_folder_prefix, validate_folder_prefix, validate_preset_list,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::service::{CreateSessionParams, PtydError};

const MAX_BYTES: usize = owo_ctl::MAX_FRAME_BYTES - 4096;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List,
    Get { id: String },
    Upsert { preset: CustomSessionPreset },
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
        let temp = self.0.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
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
        let preset = lookup(&entries, id)?;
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
        (params.program, params.args) =
            build_launch_program_and_args(&preset.command, &preset.args, &preset.setup_commands);
        params.provider = (preset.agent_kind != "shell").then(|| preset.agent_kind.clone());
        Ok(created)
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
/// - Creates `parent_dir` if absent, then canonicalizes it and verifies it is a directory.
/// - Refuses symlinks at the final parent leaf (`symlink_metadata` check when `parent_dir`
///   already existed as a symlink).
/// - Uses atomic `fs::create_dir` (`mkdir(2)`) so existing directories or symlinks are never
///   clobbered, appending `-2`, `-3`, ... on collision.
pub fn create_unique_workspace_dir(
    parent_dir: &Path,
    prefix: &str,
    now_ms: u64,
) -> Result<PathBuf, SessionPresetError> {
    let clean_prefix = validate_folder_prefix(prefix)?;
    if let Ok(meta) = fs::symlink_metadata(parent_dir) {
        if meta.file_type().is_symlink() {
            return Err(SessionPresetError::PathRejected(
                "parent workspace directory cannot be a symlink".into(),
            ));
        }
        if !meta.is_dir() {
            return Err(SessionPresetError::PathRejected(
                "parent workspace path exists and is not a directory".into(),
            ));
        }
    } else {
        fs::create_dir_all(parent_dir)
            .map_err(|err| SessionPresetError::IoFailed(format!("create parent dir: {err}")))?;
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

        // Pre-existing symlink as parent_dir is rejected.
        let link_parent = root.join("symlink-parent");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&d1, &link_parent)?;
            assert!(create_unique_workspace_dir(&link_parent, "agy-ws", ts_ms).is_err());

            // Pre-existing symlink at the next candidate leaf is never followed/clobbered.
            let next_stamp = utc_stamp_from_ms(ts_ms + 5_000);
            let trap_leaf = fs::canonicalize(&root)?.join(format!("trap-{next_stamp}"));
            std::os::unix::fs::symlink(&d1, &trap_leaf)?;
            let d3 = create_unique_workspace_dir(&root, "trap", ts_ms + 5_000)?;
            assert_ne!(d3, trap_leaf);
            assert!(d3.is_dir());
            assert!(!fs::symlink_metadata(&d3)?.file_type().is_symlink());
        }

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
