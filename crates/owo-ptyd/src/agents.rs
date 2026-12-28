//! Hardened `$OWO_HOME/agents/<id>.json` CRUD owned by `owo-ptyd` (`ptyd.agent`).

use std::ffi::{CStr, CString, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::MAX_FRAME_BYTES;
use owo_ctl::agent_registry::{
    AgentManifest, AgentRegistry, MAX_AGENT_MANIFESTS, MAX_AGENT_MANIFEST_BYTES,
    is_reserved_non_overridable_id,
};
use owo_ctl::session_presets::is_valid_agent_kind;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::db::ensure_hardened_dir;
use crate::service::PtydError;

const MAX_CATALOG_AGGREGATE_BYTES: usize = MAX_FRAME_BYTES - 8_192;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    List,
    Get {
        id: String,
    },
    Upsert {
        #[serde(alias = "manifest")]
        agent: Box<AgentManifest>,
    },
    Remove {
        id: String,
    },
}

fn invalid(err: impl std::fmt::Display) -> PtydError {
    PtydError::InvalidParams(format!("agent manifest: {err}"))
}

fn storage(source: io::Error) -> PtydError {
    PtydError::Io {
        context: "agents".into(),
        source,
    }
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `libc::fdopendir` and is exclusively owned here.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__error()` returns a valid thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = val;
    }
}

#[cfg(not(target_os = "macos"))]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__errno_location()` returns a valid thread-local errno pointer on Linux/glibc.
    unsafe {
        *libc::__errno_location() = val;
    }
}

/// Opens `dir` pinned by FD (`O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`) and verifies
/// regular-directory type, owner UID match, and private `0700` permissions.
fn open_hardened_dir_fd(dir: &Path) -> Result<Option<File>, PtydError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(match err.raw_os_error() {
                Some(libc::ELOOP) => invalid("agents directory must not be a symlink"),
                Some(libc::ENOTDIR) => invalid("agents path is not a directory"),
                _ => storage(err),
            });
        }
    };
    let meta = file.metadata().map_err(storage)?;
    if !meta.is_dir() {
        return Err(invalid("agents path is not a directory"));
    }
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let expected_uid = unsafe { libc::geteuid() };
    if meta.uid() != expected_uid {
        return Err(invalid("agents directory is not owned by current user"));
    }
    if (meta.mode() & 0o077) != 0 {
        return Err(invalid("agents directory must not be group/world accessible"));
    }
    Ok(Some(file))
}

/// `fstatat(dir_fd, name, AT_SYMLINK_NOFOLLOW)` returning `Ok(None)` on `ENOENT`.
fn lstat_at(dir_fd: RawFd, name: &CStr) -> Result<Option<libc::stat>, PtydError> {
    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstatat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is a pinned directory FD, `name` is NUL-terminated, and `st` is valid.
    let rc = unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        return Ok(Some(st));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(storage(err))
    }
}

fn is_regular_file_mode(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFREG
}

/// Scans `dir_fd` for `*.json` entries using the exact byte-suffix predicate of `AgentRegistry`,
/// returning `(json_count, aggregate_bytes_excluding_target)`.
fn scan_json_manifests_at(
    dir_fd: RawFd,
    exclude_name: &[u8],
) -> Result<(usize, usize), PtydError> {
    // SAFETY: `dup` on a valid directory FD returns a new FD or -1 on error.
    let dup_fd = unsafe { libc::dup(dir_fd) };
    if dup_fd < 0 {
        return Err(storage(io::Error::last_os_error()));
    }
    // SAFETY: `fdopendir` takes ownership of `dup_fd` on success; close `dup_fd` on error.
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` must be closed here.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(storage(err));
    }
    let _guard = DirGuard(dir_ptr);

    let mut count = 0usize;
    let mut other_bytes = 0usize;
    loop {
        set_errno(0);
        // SAFETY: `dir_ptr` is a valid non-null `DIR*` owned by `_guard`.
        let entry = unsafe { libc::readdir(dir_ptr) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(storage(err));
            }
            break;
        }
        // SAFETY: `d_name` is NUL-terminated inside the valid `dirent`.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." || !bytes.ends_with(b".json") {
            continue;
        }
        count += 1;
        if bytes != exclude_name {
            if let Ok(c_name) = CString::new(OsString::from_vec(bytes.to_vec()).into_vec()) {
                if let Ok(Some(st)) = lstat_at(dir_fd, &c_name) {
                    if is_regular_file_mode(st.st_mode) && st.st_size > 0 {
                        let len = usize::try_from(st.st_size).unwrap_or(MAX_AGENT_MANIFEST_BYTES);
                        other_bytes = other_bytes.saturating_add(len.min(MAX_AGENT_MANIFEST_BYTES));
                    }
                }
            }
        }
    }
    Ok((count, other_bytes))
}

fn c_filename(name: &str) -> Result<CString, PtydError> {
    CString::new(name).map_err(|_| invalid("manifest filename contains NUL"))
}

pub(super) struct AgentCatalog(PathBuf);

impl AgentCatalog {
    pub(super) fn in_home(owo_home: &Path) -> Self {
        Self(owo_home.join("agents"))
    }

    fn load_registry(&self) -> AgentRegistry {
        AgentRegistry::load_from_dir(&self.0)
    }

    pub(super) fn dispatch(&self, args: Value) -> Result<Map<String, Value>, PtydError> {
        let op: Operation = serde_json::from_value(args).map_err(invalid)?;
        let mut out = Map::new();
        match op {
            Operation::List => {
                let registry = self.load_registry();
                out.insert("agents".into(), json!(registry.list()));
                out.insert("notices".into(), json!(registry.notices()));
            }
            Operation::Get { id } => {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    return Err(invalid("id must be non-empty"));
                }
                let registry = self.load_registry();
                let manifest = registry
                    .get(trimmed)
                    .ok_or_else(|| PtydError::NotFound(format!("agent '{trimmed}'")))?;
                out.insert("agent".into(), json!(manifest));
            }
            Operation::Upsert { agent } => {
                self.write_manifest(&agent)?;
                let registry = self.load_registry();
                let active = registry.get(&agent.id).unwrap_or(agent.as_ref());
                out.insert("agent".into(), json!(active));
                out.insert("agents".into(), json!(registry.list()));
                out.insert("notices".into(), json!(registry.notices()));
            }
            Operation::Remove { id } => {
                self.remove_manifest(&id)?;
                let registry = self.load_registry();
                out.insert("removed".into(), json!(id));
                out.insert("agents".into(), json!(registry.list()));
                out.insert("notices".into(), json!(registry.notices()));
            }
        }
        Ok(out)
    }

    fn write_manifest(&self, manifest: &AgentManifest) -> Result<(), PtydError> {
        manifest.validate_custom().map_err(invalid)?;
        let data = serde_json::to_vec_pretty(manifest).map_err(invalid)?;
        if data.len() > MAX_AGENT_MANIFEST_BYTES {
            return Err(invalid(format!(
                "manifest exceeds maximum size of {MAX_AGENT_MANIFEST_BYTES} bytes"
            )));
        }

        ensure_hardened_dir(&self.0)?;
        let dir_file = open_hardened_dir_fd(&self.0)?
            .ok_or_else(|| invalid("agents directory missing after creation"))?;
        let dir_fd = dir_file.as_raw_fd();

        let target_name = format!("{}.json", manifest.id);
        let c_target = c_filename(&target_name)?;
        let target_exists = match lstat_at(dir_fd, &c_target)? {
            Some(st) => {
                if !is_regular_file_mode(st.st_mode) {
                    return Err(invalid("target manifest path is not a regular file"));
                }
                true
            }
            None => false,
        };

        let (existing_count, other_bytes) = scan_json_manifests_at(dir_fd, target_name.as_bytes())?;
        if !target_exists && existing_count >= MAX_AGENT_MANIFESTS {
            return Err(invalid(format!(
                "cannot store more than {MAX_AGENT_MANIFESTS} custom agent manifests"
            )));
        }
        if other_bytes.saturating_add(data.len()) > MAX_CATALOG_AGGREGATE_BYTES {
            return Err(invalid("agent catalog exceeds control frame budget"));
        }

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".{}.{}.{seq}.tmp", manifest.id, std::process::id());
        let c_temp = c_filename(&temp_name)?;

        // SAFETY: `dir_fd` is a pinned hardened directory FD and `c_temp` is NUL-terminated.
        let raw_fd = unsafe {
            libc::openat(
                dir_fd,
                c_temp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            return Err(storage(io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd` is a freshly opened owned file descriptor from `openat`.
        let mut file = unsafe { File::from_raw_fd(raw_fd) };

        let commit_res = file
            .write_all(&data)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                // SAFETY: both `c_temp` and `c_target` are NUL-terminated filenames inside pinned `dir_fd`.
                let rc = unsafe { libc::renameat(dir_fd, c_temp.as_ptr(), dir_fd, c_target.as_ptr()) };
                if rc == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });

        if let Err(err) = commit_res {
            // SAFETY: best-effort cleanup of the temp file we just created in `dir_fd`.
            unsafe {
                let _ = libc::unlinkat(dir_fd, c_temp.as_ptr(), 0);
            }
            return Err(storage(err));
        }
        // SAFETY: best-effort directory fsync for crash durability after atomic rename.
        unsafe {
            let _ = libc::fsync(dir_fd);
        }
        Ok(())
    }

    fn remove_manifest(&self, id: &str) -> Result<(), PtydError> {
        if !is_valid_agent_kind(id) || is_reserved_non_overridable_id(id) {
            return Err(invalid(format!("invalid or reserved agent id '{id}'")));
        }
        let Some(dir_file) = open_hardened_dir_fd(&self.0)? else {
            return Err(PtydError::NotFound(format!("custom agent manifest '{id}'")));
        };
        let dir_fd = dir_file.as_raw_fd();
        let target_name = format!("{id}.json");
        let c_target = c_filename(&target_name)?;

        match lstat_at(dir_fd, &c_target)? {
            Some(st) if !is_regular_file_mode(st.st_mode) => {
                return Err(invalid("target manifest path is not a regular file"));
            }
            None => {
                return Err(PtydError::NotFound(format!("custom agent manifest '{id}'")));
            }
            Some(_) => {}
        }

        // SAFETY: `c_target` is a validated `<id>.json` regular file inside pinned `dir_fd`.
        let rc = unsafe { libc::unlinkat(dir_fd, c_target.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(if err.kind() == io::ErrorKind::NotFound {
                PtydError::NotFound(format!("custom agent manifest '{id}'"))
            } else {
                storage(err)
            });
        }
        // SAFETY: best-effort directory fsync after unlink.
        unsafe {
            let _ = libc::fsync(dir_fd);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn scratch_home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "owo-ptyd-agents-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn pi_manifest_json() -> Value {
        json!({
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "pi",
            "args": ["--mode", "tui"],
            "process_aliases": ["pi", "pi-coding-agent", "@mariozechner/pi-coding-agent"],
            "icon": "helper",
            "show_in_picker": true
        })
    }

    #[test]
    fn agent_catalog_crud_writes_0600_and_roundtrips() -> TestResult {
        let home = scratch_home("crud")?;
        let catalog = AgentCatalog::in_home(&home);

        // Read on absent agents dir returns 9 built-ins without creating directory.
        let initial = catalog.dispatch(json!({"op": "list"}))?;
        assert_eq!(initial["agents"].as_array().map(Vec::len), Some(9));
        assert!(!home.join("agents").exists());

        // Upsert creates 0700 agents dir and 0600 pi.json.
        let upserted = catalog.dispatch(json!({"op": "upsert", "agent": pi_manifest_json()}))?;
        assert_eq!(upserted["agent"]["id"], "pi");
        assert_eq!(upserted["agents"].as_array().map(Vec::len), Some(10));
        assert_eq!(
            fs::metadata(home.join("agents"))?.permissions().mode() & 0o777,
            0o700
        );
        let pi_path = home.join("agents/pi.json");
        assert_eq!(fs::metadata(&pi_path)?.permissions().mode() & 0o777, 0o600);

        // `manifest` alias is also accepted on upsert.
        let mut updated_pi = pi_manifest_json();
        updated_pi["name"] = json!("Pi Agent v2");
        let upserted2 = catalog.dispatch(json!({"op": "upsert", "manifest": updated_pi}))?;
        assert_eq!(upserted2["agent"]["name"], "Pi Agent v2");

        // Get retrieves updated custom agent and built-in agents.
        let got_pi = catalog.dispatch(json!({"op": "get", "id": "pi"}))?;
        assert_eq!(got_pi["agent"]["name"], "Pi Agent v2");
        let got_claude = catalog.dispatch(json!({"op": "get", "id": "claude"}))?;
        assert_eq!(got_claude["agent"]["id"], "claude");

        // Upserting a built-in override and then removing it restores the built-in entry.
        let claude_override = json!({
            "schema_version": 1,
            "id": "claude",
            "name": "Claude Custom",
            "command": "claude"
        });
        catalog.dispatch(json!({"op": "upsert", "agent": claude_override}))?;
        assert_eq!(
            catalog.dispatch(json!({"op": "get", "id": "claude"}))?["agent"]["name"],
            "Claude Custom"
        );
        catalog.dispatch(json!({"op": "remove", "id": "claude"}))?;
        assert!(!home.join("agents/claude.json").exists());
        assert_eq!(
            catalog.dispatch(json!({"op": "get", "id": "claude"}))?["agent"]["name"],
            "Claude Code"
        );

        // Remove deletes pi.json and restores 9 built-ins.
        let removed = catalog.dispatch(json!({"op": "remove", "id": "pi"}))?;
        assert_eq!(removed["removed"], "pi");
        assert!(!pi_path.exists());
        assert_eq!(removed["agents"].as_array().map(Vec::len), Some(9));
        assert!(catalog.dispatch(json!({"op": "get", "id": "pi"})).is_err());

        // Removing a built-in without a custom override returns NotFound.
        assert!(matches!(
            catalog.dispatch(json!({"op": "remove", "id": "claude"})),
            Err(PtydError::NotFound(_))
        ));

        let _ = fs::remove_dir_all(&home);
        Ok(())
    }

    #[test]
    fn agent_catalog_rejects_reserved_symlinks_oversize_and_cap_fail_closed() -> TestResult {
        let home = scratch_home("hardening")?;
        let catalog = AgentCatalog::in_home(&home);

        // Reserved IDs fail closed on upsert and remove.
        for reserved in ["shell", "print", "generic_shell"] {
            let bad = json!({
                "schema_version": 1,
                "id": reserved,
                "name": "Bad Override"
            });
            assert!(catalog.dispatch(json!({"op": "upsert", "agent": bad})).is_err());
            assert!(catalog.dispatch(json!({"op": "remove", "id": reserved})).is_err());
        }

        // Valid manifest whose serialized JSON exceeds 16 KiB fails closed without writing disk.
        let wide_arg = "é".repeat(256); // 512 UTF-8 bytes per arg; 32 args > 16 KiB serialized.
        let oversize_args: Vec<String> = (0..32).map(|_| wide_arg.clone()).collect();
        let oversize = json!({
            "schema_version": 1,
            "id": "oversize",
            "name": "Oversize Agent",
            "command": "oversize",
            "args": oversize_args
        });
        assert!(
            catalog
                .dispatch(json!({"op": "upsert", "agent": oversize}))
                .is_err()
        );
        assert!(!home.join("agents/oversize.json").exists());

        // Traversal/invalid IDs fail closed.
        assert!(catalog.dispatch(json!({"op": "remove", "id": "../evil"})).is_err());
        assert!(catalog.dispatch(json!({"op": "get", "id": "   "})).is_err());

        // Symlinked target file is refused on upsert and remove without clobbering target.
        let agents_dir = home.join("agents");
        fs::create_dir_all(&agents_dir)?;
        fs::set_permissions(&agents_dir, fs::Permissions::from_mode(0o700))?;
        let outside = home.join("outside.txt");
        fs::write(&outside, "untouched")?;
        symlink(&outside, agents_dir.join("pi.json"))?;

        assert!(
            catalog
                .dispatch(json!({"op": "upsert", "agent": pi_manifest_json()}))
                .is_err()
        );
        assert!(catalog.dispatch(json!({"op": "remove", "id": "pi"})).is_err());
        assert_eq!(fs::read_to_string(&outside)?, "untouched");
        fs::remove_file(agents_dir.join("pi.json"))?;

        // Symlinked agents directory is refused fail-closed.
        let sym_home = scratch_home("symdir")?;
        let real_dir = sym_home.join("real-agents");
        fs::create_dir_all(&real_dir)?;
        symlink(&real_dir, sym_home.join("agents"))?;
        let sym_catalog = AgentCatalog::in_home(&sym_home);
        assert!(
            sym_catalog
                .dispatch(json!({"op": "upsert", "agent": pi_manifest_json()}))
                .is_err()
        );
        assert!(sym_catalog.dispatch(json!({"op": "remove", "id": "pi"})).is_err());

        // Cap enforcement at MAX_AGENT_MANIFESTS matches AgentRegistry's `*.json` scan
        // (including dotfiles ending in `.json`), allows updating existing, rejects 65th.
        let cap_home = scratch_home("cap")?;
        let cap_catalog = AgentCatalog::in_home(&cap_home);
        for i in 0..(MAX_AGENT_MANIFESTS - 1) {
            let m = json!({
                "schema_version": 1,
                "id": format!("agent-{i:02}"),
                "name": format!("Agent {i}")
            });
            cap_catalog.dispatch(json!({"op": "upsert", "agent": m}))?;
        }
        // Add one dotfile `.hidden.json` so total `*.json` count reaches MAX_AGENT_MANIFESTS.
        fs::write(
            cap_home.join("agents/.hidden.json"),
            r#"{"schema_version":1,"id":"hidden","name":"Hidden"}"#,
        )?;
        // Updating an existing manifest at the cap succeeds.
        let upd = json!({
            "schema_version": 1,
            "id": "agent-00",
            "name": "Agent 0 Updated"
        });
        cap_catalog.dispatch(json!({"op": "upsert", "agent": upd}))?;
        // Adding a 65th manifest fails closed.
        let extra = json!({
            "schema_version": 1,
            "id": "agent-overflow",
            "name": "Overflow"
        });
        assert!(cap_catalog.dispatch(json!({"op": "upsert", "agent": extra})).is_err());

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&sym_home);
        let _ = fs::remove_dir_all(&cap_home);
        Ok(())
    }
}
