//! Hardened `$OWO_HOME/agents/<id>.json` CRUD owned by `owo-ptyd` (`ptyd.agent`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::agent_registry::{
    AgentManifest, AgentRegistry, MAX_AGENT_MANIFESTS, MAX_AGENT_MANIFEST_BYTES,
    is_reserved_non_overridable_id,
};
use owo_ctl::session_presets::is_valid_agent_kind;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::db::ensure_hardened_dir;
use crate::service::PtydError;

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
        agent: AgentManifest,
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

pub(super) struct AgentCatalog(PathBuf);

impl AgentCatalog {
    pub(super) fn in_home(owo_home: &Path) -> Self {
        Self(owo_home.join("agents"))
    }

    pub(super) fn load_registry(&self) -> AgentRegistry {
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
                out.insert("agent".into(), json!(agent));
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

        let target = self.0.join(format!("{}.json", manifest.id));
        let target_exists = match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(invalid("target manifest path is not a regular file"));
                }
                true
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(storage(err)),
        };

        if !target_exists {
            let existing_count = count_json_manifests(&self.0)?;
            if existing_count >= MAX_AGENT_MANIFESTS {
                return Err(invalid(format!(
                    "cannot store more than {MAX_AGENT_MANIFESTS} custom agent manifests"
                )));
            }
        }

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .0
            .join(format!(".{}.{}.{seq}.tmp", manifest.id, std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temp)
            .map_err(storage)?;

        if let Err(err) = file
            .write_all(&data)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, &target))
        {
            if let Err(cleanup) = fs::remove_file(&temp) {
                eprintln!("ptyd: agent manifest temp cleanup: {cleanup}");
            }
            return Err(storage(err));
        }
        Ok(())
    }

    fn remove_manifest(&self, id: &str) -> Result<(), PtydError> {
        if !is_valid_agent_kind(id) || is_reserved_non_overridable_id(id) {
            return Err(invalid(format!("invalid or reserved agent id '{id}'")));
        }
        match fs::symlink_metadata(&self.0) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
                return Err(invalid("agents directory is not a regular directory"));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(PtydError::NotFound(format!("custom agent manifest '{id}'")));
            }
            Err(err) => return Err(storage(err)),
        }

        let target = self.0.join(format!("{id}.json"));
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                Err(invalid("target manifest path is not a regular file"))
            }
            Ok(_) => fs::remove_file(&target).map_err(storage),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Err(PtydError::NotFound(format!("custom agent manifest '{id}'")))
            }
            Err(err) => Err(storage(err)),
        }
    }
}

fn count_json_manifests(dir: &Path) -> Result<usize, PtydError> {
    let mut count = 0usize;
    for entry in fs::read_dir(dir).map_err(storage)? {
        let entry = entry.map_err(storage)?;
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if !s.starts_with('.') && s.ends_with(".json") {
                count += 1;
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn agent_catalog_rejects_reserved_symlinks_and_cap_fail_closed() -> TestResult {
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

        // Cap enforcement at MAX_AGENT_MANIFESTS allows updating existing, rejects 65th.
        let cap_home = scratch_home("cap")?;
        let cap_catalog = AgentCatalog::in_home(&cap_home);
        for i in 0..MAX_AGENT_MANIFESTS {
            let m = json!({
                "schema_version": 1,
                "id": format!("agent-{i:02}"),
                "name": format!("Agent {i}")
            });
            cap_catalog.dispatch(json!({"op": "upsert", "agent": m}))?;
        }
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
