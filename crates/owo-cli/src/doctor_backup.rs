//! Self-healing `owo doctor [--fix]` and manifest-driven `owo backup` / `owo restore`
//! (`CHARTER.md` §§4, 7, 10.1).
//!
//! Discovers component SQLite databases dynamically from `owo-component.json` manifests'
//! `storage.sqlite_dbs[]` list (zero hardcoded DB list, zero `rusqlite` dependency).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::{
    is_valid_service_id, parse_legacy_owo_toml, resolve_socket_path, validate_socket_path,
    LEGACY_TOML_IMPORT_TAG,
};
use serde_json::{json, Map, Value};

use crate::lifecycle::{
    atomic_restore_db_from_snapshot, read_db_versions_file, read_sqlite_header_user_version,
    write_db_versions_file, DbVersionRecord, DB_VERSIONS_FILENAME,
};
use crate::rpc_client::{RpcClient, RpcError};
use crate::{
    append_suffix, check_no_symlink_components_under, check_not_symlink, copy_atomic_0600,
    ensure_dir_0700, ensure_external_dir, harden_regular_file_0600, io_err,
    is_socket_actively_listening, now_unix_ms, open_regular_nofollow, read_json_object_bounded,
    reject_traversal, resolve_owo_home, validate_safe_filename, validate_safe_rel_path,
    validate_safe_rel_path_max, write_atomic_0600_external, write_pretty_json,
};

/// Maximum component or backup manifest size accepted (`64 KiB`).
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Maximum legacy v1 `~/.config/owo/owo.toml` size accepted for migration (`256 KiB`).
const MAX_LEGACY_TOML_BYTES: u64 = 256 * 1024;

/// RPC timeout for `config.import_batch` during `owo doctor --fix` legacy `owo.toml` migration.
const LEGACY_MIGRATION_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum `archive_rel_path` length (`"dbs/"` + `service_id` (<=32) + `"/"` + `rel_path` (<=256)).
const MAX_ARCHIVE_REL_PATH_BYTES: usize = 320;

/// Filename for backup archive metadata written inside each backup directory.
pub const BACKUP_MANIFEST_FILENAME: &str = "backup-manifest.json";

/// Required canonical subdirectories under `$OWO_HOME` (`CHARTER.md` §4).
const REQUIRED_LAYOUT_DIRS: &[&str] = &[
    "global",
    "global/db",
    "global/components",
    "global/captures",
    "global/run",
    "global/releases",
    "products",
];

/// Parsed `storage.sqlite_dbs[]` entry from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSqliteDbSpec {
    pub name: String,
    pub rel_path: String,
    pub schema_version: u32,
    pub backup: bool,
    pub rollback: bool,
}

/// Parsed declarative `doctor.checks[]` probe from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentDoctorCheckSpec {
    pub id: String,
    pub kind: String,
    pub target_rel: Option<String>,
    pub fix_hint: Option<String>,
}

/// Validated `owo-component.json` v2 manifest subset needed for doctor, rollback, backup,
/// and declarative LaunchAgent bootstrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentManifest {
    pub service_id: String,
    pub version: String,
    pub manifest_path: PathBuf,
    pub owning_root: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
    pub executable_rel: Option<String>,
    pub launch_label: Option<String>,
    pub launch_bin_rel: Option<String>,
    pub launch_executable_rel: Option<String>,
    pub launch_args: Vec<String>,
    pub launch_env: BTreeMap<String, String>,
    pub launch_keep_alive: bool,
    pub launch_run_at_load: bool,
    pub launch_on_demand: bool,
    pub bundle_name: Option<String>,
    pub sqlite_dbs: Vec<ComponentSqliteDbSpec>,
    pub doctor_bin_rel: Option<String>,
    pub doctor_checks: Vec<ComponentDoctorCheckSpec>,
}

impl ComponentManifest {
    /// Resolves the prefix-relative daemon binary path (`launch.bin_rel`, `launch.executable_rel`,
    /// or top-level `executable_rel`) against `owning_root`.
    #[must_use]
    pub fn resolved_daemon_bin(&self) -> Option<PathBuf> {
        let rel = self
            .launch_bin_rel
            .as_deref()
            .or(self.launch_executable_rel.as_deref())
            .or(self.executable_rel.as_deref())?;
        Some(self.owning_root.join(rel))
    }

    /// Returns `true` when this manifest declares a background daemon LaunchAgent (`launch.label`
    /// plus a prefix-relative binary) rather than an interactive `.app` bundle.
    #[must_use]
    pub fn is_daemon_launch_agent(&self) -> bool {
        self.launch_label.is_some()
            && self.resolved_daemon_bin().is_some()
            && self.bundle_name.is_none()
            && self.app_bundle_path.is_none()
    }
}

/// Priority-ordered roots scanned during multi-root `owo-component.json` discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestDiscoveryRoots {
    pub install_prefix: Option<PathBuf>,
    pub owo_home: PathBuf,
    pub app_bundle_dirs: Vec<PathBuf>,
}

/// Builds the canonical priority-ordered multi-root discovery configuration:
/// 1. `<install_prefix>/share/owo/components/`
/// 2. `$OWO_HOME/global/components/`
/// 3. `/Applications/OwO *.app/Contents/Resources/owo-component.json`
/// 4. `~/Applications/OwO *.app/Contents/Resources/owo-component.json`
pub fn default_manifest_discovery_roots(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<ManifestDiscoveryRoots, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let install_prefix = resolve_install_prefix_opt(owo_home, explicit_prefix)?;
    let mut app_bundle_dirs = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let home_path = PathBuf::from(home);
        if reject_traversal(&home_path, "HOME").is_ok() {
            app_bundle_dirs.push(home_path.join("Applications"));
        }
    }
    Ok(ManifestDiscoveryRoots {
        install_prefix,
        owo_home: owo_home.to_path_buf(),
        app_bundle_dirs,
    })
}

/// Options controlling [`run_doctor_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorOptions {
    pub fix: bool,
    pub strict: bool,
    pub prefix: Option<PathBuf>,
}

/// Resolved component SQLite database discovered dynamically from `storage.sqlite_dbs[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredComponentDb {
    pub service_id: String,
    pub name: String,
    pub rel_path: String,
    pub full_path: PathBuf,
    pub schema_version: u32,
    pub backup: bool,
    pub rollback: bool,
}

/// Outcome of one `owo doctor` diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheckResult {
    pub id: String,
    pub status: String,
    pub target: Option<String>,
    pub message: String,
    pub fix_hint: Option<String>,
}

/// Structured report returned by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub fix_mode: bool,
    pub strict_mode: bool,
    pub components_scanned: usize,
    pub fixed_count: usize,
    pub warn_count: usize,
    pub failed_count: usize,
    pub checks: Vec<DoctorCheckResult>,
}

impl DoctorReport {
    /// Serializes this doctor report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "status": c.status,
                    "target": c.target,
                    "message": c.message,
                    "fix_hint": c.fix_hint,
                })
            })
            .collect();
        json!({
            "ok": self.ok,
            "fix_mode": self.fix_mode,
            "strict_mode": self.strict_mode,
            "components_scanned": self.components_scanned,
            "fixed_count": self.fixed_count,
            "warn_count": self.warn_count,
            "failed_count": self.failed_count,
            "checks": checks,
        })
    }
}

/// Metadata recorded for one database inside `backup-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDbRecord {
    pub service_id: String,
    pub name: String,
    pub rel_path: String,
    pub archive_rel_path: String,
    pub user_version: u32,
    pub size_bytes: u64,
}

/// Structured report returned by [`execute_backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub backup_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub databases: Vec<BackupDbRecord>,
}

impl BackupReport {
    /// Serializes this backup report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "backup_dir": self.backup_dir.display().to_string(),
            "manifest_path": self.manifest_path.display().to_string(),
            "databases": backup_records_to_json(&self.databases),
        })
    }
}

/// Structured report returned by [`execute_restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub backup_dir: PathBuf,
    pub restored: Vec<BackupDbRecord>,
}

impl RestoreReport {
    /// Serializes this restore report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "backup_dir": self.backup_dir.display().to_string(),
            "restored": backup_records_to_json(&self.restored),
        })
    }
}

/// Resolves the private data directory for `service_id` strictly under `owo_home` (`CHARTER.md` §4).
pub fn resolve_component_data_dir(owo_home: &Path, service_id: &str) -> Result<PathBuf, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    if !is_valid_service_id(service_id) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid component service_id '{service_id}'"
        )));
    }
    let dir = match service_id {
        "buddy" => {
            let canonical = owo_home.join("buddy");
            let alt = owo_home.join("products").join("buddy");
            if check_not_symlink(&canonical)?.is_none() && check_not_symlink(&alt)?.is_some() {
                alt
            } else {
                canonical
            }
        }
        "auth" => {
            let canonical = owo_home.join("products").join("authd");
            let alt = owo_home.join("products").join("auth");
            if check_not_symlink(&canonical)?.is_none() && check_not_symlink(&alt)?.is_some() {
                alt
            } else {
                canonical
            }
        }
        "owod" | "global" => owo_home.join("global").join("db"),
        other => {
            let products = owo_home.join("products").join(other);
            let services = owo_home.join("services").join(other);
            if check_not_symlink(&products)?.is_none() && check_not_symlink(&services)?.is_some() {
                services
            } else {
                products
            }
        }
    };
    check_no_symlink_components_under(owo_home, &dir)?;
    Ok(dir)
}

/// Scans all canonical priority-ordered component roots (`<prefix>/share/owo/components/`,
/// `$OWO_HOME/global/components/`, `/Applications/OwO *.app`, `~/Applications/OwO *.app`) and
/// parses v2 `owo-component.json` manifests fail-closed.
pub fn discover_component_manifests(owo_home: &Path) -> Result<Vec<ComponentManifest>, RpcError> {
    let roots = default_manifest_discovery_roots(owo_home, None)?;
    discover_component_manifests_in_roots(&roots)
}

/// Scans explicit priority-ordered [`ManifestDiscoveryRoots`], deduplicating by `service_id`
/// across roots (first root wins) while failing closed on duplicates within the same root,
/// symlinks (`O_NOFOLLOW`), foreign UID, group/world-writable dirs/manifests (`0o022`), and
/// path traversal.
pub fn discover_component_manifests_in_roots(
    roots: &ManifestDiscoveryRoots,
) -> Result<Vec<ComponentManifest>, RpcError> {
    reject_traversal(&roots.owo_home, "OWO_HOME")?;
    let expected_uid = owo_ctl::transport::current_euid();
    let mut by_service: BTreeMap<String, ComponentManifest> = BTreeMap::new();

    // 1. Priority 1: <install_prefix>/share/owo/components/*.json
    if let Some(ref prefix) = roots.install_prefix {
        reject_traversal(prefix, "install_prefix")?;
        let prefix_comp_dir = prefix.join("share").join("owo").join("components");
        if let Some(json_paths) = scan_verified_flat_dir(&prefix_comp_dir, expected_uid)? {
            merge_root_manifests(&json_paths, prefix, None, expected_uid, &mut by_service)?;
        }
    }

    // 2. Priority 2: $OWO_HOME/global/components/*.json
    let global_comp_dir = roots.owo_home.join("global").join("components");
    check_no_symlink_components_under(&roots.owo_home, &global_comp_dir)?;
    if let Some(json_paths) = scan_verified_flat_dir(&global_comp_dir, expected_uid)? {
        let owning_root = roots
            .install_prefix
            .clone()
            .unwrap_or_else(|| roots.owo_home.join("global"));
        merge_root_manifests(
            &json_paths,
            &owning_root,
            None,
            expected_uid,
            &mut by_service,
        )?;
    }

    // 3 & 4. Priority 3+: <apps_dir>/OwO *.app/Contents/Resources/owo-component.json
    for apps_dir in &roots.app_bundle_dirs {
        reject_traversal(apps_dir, "app_bundle_dir")?;
        let Some(entries) = scan_verified_app_bundles_dir(apps_dir, expected_uid)? else {
            continue;
        };
        let mut seen_in_root: BTreeSet<String> = BTreeSet::new();
        for app_path in entries {
            let Some(name) = app_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("OwO ") || !name.ends_with(".app") {
                continue;
            }
            verify_bundle_chain(&app_path, expected_uid)?;
            let manifest_path = app_path
                .join("Contents")
                .join("Resources")
                .join("owo-component.json");
            if check_not_symlink(&manifest_path)?.is_none() {
                continue;
            }
            let manifest = load_component_manifest(
                &manifest_path,
                &app_path,
                Some(app_path.clone()),
                expected_uid,
            )?;
            if !seen_in_root.insert(manifest.service_id.clone()) {
                return Err(RpcError::InvalidArgument(format!(
                    "duplicate component manifest for service_id '{}' in '{}'",
                    manifest.service_id,
                    apps_dir.display()
                )));
            }
            by_service
                .entry(manifest.service_id.clone())
                .or_insert(manifest);
        }
    }

    Ok(by_service.into_values().collect())
}

fn merge_root_manifests(
    json_paths: &[PathBuf],
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    expected_uid: u32,
    by_service: &mut BTreeMap<String, ComponentManifest>,
) -> Result<(), RpcError> {
    let mut seen_in_root: BTreeMap<String, PathBuf> = BTreeMap::new();
    for path in json_paths {
        let manifest =
            load_component_manifest(path, owning_root, app_bundle_path.clone(), expected_uid)?;
        if let Some(prev) = seen_in_root.get(&manifest.service_id) {
            return Err(RpcError::InvalidArgument(format!(
                "duplicate component manifest for service_id '{}' ('{}' conflicts with '{}')",
                manifest.service_id,
                path.display(),
                prev.display()
            )));
        }
        seen_in_root.insert(manifest.service_id.clone(), path.clone());
        by_service
            .entry(manifest.service_id.clone())
            .or_insert(manifest);
    }
    Ok(())
}

fn scan_verified_flat_dir(dir: &Path, expected_uid: u32) -> Result<Option<Vec<PathBuf>>, RpcError> {
    let Some(meta) = check_not_symlink(dir)? else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "components path '{}' is not a directory",
            dir.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if meta.uid() != expected_uid || (mode & 0o022) != 0 {
        return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: "component directory must be same-UID and not group/world writable".into(),
        }));
    }
    list_sorted_with_ext(dir, "json").map(Some)
}

fn scan_verified_app_bundles_dir(
    dir: &Path,
    expected_uid: u32,
) -> Result<Option<Vec<PathBuf>>, RpcError> {
    let Some(meta) = check_not_symlink(dir)? else {
        return Ok(None);
    };
    if !meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "app bundles path '{}' is not a directory",
            dir.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o7777;
    let is_system_apps = dir == Path::new("/Applications");
    let insecure = if is_system_apps {
        (mode & 0o002) != 0
    } else {
        meta.uid() != expected_uid || (mode & 0o022) != 0
    };
    if insecure {
        return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: "app bundles directory must not be insecurely writable or foreign-owned".into(),
        }));
    }
    let mut entries = Vec::new();
    for entry_res in
        fs::read_dir(dir).map_err(|err| io_err(format!("read_dir '{}'", dir.display()), err))?
    {
        let entry =
            entry_res.map_err(|err| io_err(format!("read_dir entry '{}'", dir.display()), err))?;
        entries.push(entry.path());
    }
    entries.sort();
    Ok(Some(entries))
}

fn is_system_applications_bundle(app_path: &Path) -> bool {
    app_path.parent() == Some(Path::new("/Applications")) && app_path.file_name().is_some()
}

const fn is_trusted_bundle_owner_and_mode(
    uid: u32,
    mode: u32,
    expected_uid: u32,
    allow_root_owner: bool,
) -> bool {
    let owner_ok = uid == expected_uid || (allow_root_owner && uid == 0);
    owner_ok && (mode & 0o022) == 0
}

fn verify_bundle_chain(app_path: &Path, expected_uid: u32) -> Result<(), RpcError> {
    let allow_root_owner = is_system_applications_bundle(app_path);
    let contents = app_path.join("Contents");
    let resources = contents.join("Resources");
    for dir in [app_path, contents.as_path(), resources.as_path()] {
        let Some(meta) = check_not_symlink(dir)? else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Err(RpcError::InvalidArgument(format!(
                "app bundle path '{}' is not a directory",
                dir.display()
            )));
        }
        let mode = meta.permissions().mode() & 0o7777;
        if !is_trusted_bundle_owner_and_mode(meta.uid(), mode, expected_uid, allow_root_owner) {
            return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode,
                uid: meta.uid(),
                expected_uid,
                reason: if allow_root_owner {
                    "system /Applications bundle directory must be same-UID or root-owned and not group/world writable"
                } else {
                    "app bundle directory must be same-UID and not group/world writable"
                }
                .into(),
            }));
        }
    }
    Ok(())
}

/// Resolves every component SQLite database declared in installed `owo-component.json` manifests.
pub fn discover_component_dbs(owo_home: &Path) -> Result<Vec<DiscoveredComponentDb>, RpcError> {
    let manifests = discover_component_manifests(owo_home)?;
    let mut out = Vec::new();
    for manifest in manifests {
        let base_dir = resolve_component_data_dir(owo_home, &manifest.service_id)?;
        for db in manifest.sqlite_dbs {
            let rel = validate_safe_rel_path(&db.rel_path, "storage.sqlite_dbs[].rel_path")?;
            let full_path = base_dir.join(rel);
            check_no_symlink_components_under(owo_home, &full_path)?;
            out.push(DiscoveredComponentDb {
                service_id: manifest.service_id.clone(),
                name: db.name,
                rel_path: db.rel_path,
                full_path,
                schema_version: db.schema_version,
                backup: db.backup,
                rollback: db.rollback,
            });
        }
    }
    Ok(out)
}

/// Validates (and with `fix = true`, repairs) `$OWO_HOME` layout, `0700`/`0600` permissions,
/// `owod.sock`, discovered SQLite DB headers, and component manifest `doctor` probes.
pub fn run_doctor(
    owo_home: &Path,
    socket_path: &Path,
    fix: bool,
) -> Result<DoctorReport, RpcError> {
    run_doctor_with_options(
        owo_home,
        socket_path,
        DoctorOptions {
            fix,
            strict: false,
            prefix: None,
        },
    )
}

/// Runs [`run_doctor`] with explicit `--fix`, `--strict`, and install-prefix resolution options.
pub fn run_doctor_with_options(
    owo_home: &Path,
    socket_path: &Path,
    options: DoctorOptions,
) -> Result<DoctorReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let fix = options.fix;
    let strict = options.strict;
    let install_prefix = resolve_install_prefix(owo_home, options.prefix.as_deref())?;
    let mut checks = Vec::new();

    // 1. Validate root and canonical layout directories (0700, zero intermediate or leaf symlinks).
    check_or_fix_dir_0700("layout.root", owo_home, owo_home, fix, &mut checks);
    for rel in REQUIRED_LAYOUT_DIRS {
        let dir = owo_home.join(rel);
        let id = format!("layout.{}", rel.replace('/', "."));
        check_or_fix_dir_0700(&id, owo_home, &dir, fix, &mut checks);
    }

    // 2. Validate owod.sock path, permissions, and stale-socket status.
    check_or_fix_socket(owo_home, socket_path, fix, &mut checks);

    // 3. Scan component manifests across multi-roots & evaluate storage.sqlite_dbs[] + doctor.checks[].
    let mut components_scanned = 0usize;
    let mut checked_dbs: BTreeSet<PathBuf> = BTreeSet::new();
    let expected_uid = owo_ctl::transport::current_euid();
    let discovery_roots = default_manifest_discovery_roots(owo_home, options.prefix.as_deref())?;
    let mut seen_services: BTreeSet<String> = BTreeSet::new();

    let mut flat_roots: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    if let Some(ref prefix) = discovery_roots.install_prefix {
        flat_roots.push((
            prefix.join("share").join("owo").join("components"),
            prefix.clone(),
            false,
        ));
    }
    flat_roots.push((
        owo_home.join("global").join("components"),
        install_prefix.clone(),
        true,
    ));

    for (comp_dir, owning_root, under_owo_home) in flat_roots {
        if under_owo_home {
            if let Err(err) = check_no_symlink_components_under(owo_home, &comp_dir) {
                checks.push(DoctorCheckResult {
                    id: "components.dir".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(comp_dir.display().to_string()),
                    message: format!("components directory symlink rejected: {err}"),
                    fix_hint: Some(
                        "Replace symlink components under $OWO_HOME with real 0700 directories"
                            .to_owned(),
                    ),
                });
                continue;
            }
        }
        if matches!(check_not_symlink(&comp_dir), Ok(Some(ref m)) if m.is_dir()) {
            match list_sorted_with_ext(&comp_dir, "json") {
                Err(err) => {
                    checks.push(DoctorCheckResult {
                        id: "components.dir.read".to_owned(),
                        status: "failed".to_owned(),
                        target: Some(comp_dir.display().to_string()),
                        message: format!("failed to scan component manifests: {err}"),
                        fix_hint: Some("Verify read permissions on components dir".to_owned()),
                    });
                }
                Ok(files) => {
                    for path in files {
                        match load_component_manifest(&path, &owning_root, None, expected_uid) {
                            Ok(manifest) => {
                                if !seen_services.insert(manifest.service_id.clone()) {
                                    continue;
                                }
                                components_scanned += 1;
                                checks.push(DoctorCheckResult {
                                    id: format!("component.{}.manifest", manifest.service_id),
                                    status: "ok".to_owned(),
                                    target: Some(path.display().to_string()),
                                    message: format!(
                                        "valid v2 manifest for '{}' (v{})",
                                        manifest.service_id, manifest.version
                                    ),
                                    fix_hint: None,
                                });
                                run_component_checks(
                                    owo_home,
                                    &manifest.owning_root,
                                    socket_path,
                                    &manifest,
                                    fix,
                                    &mut checked_dbs,
                                    &mut checks,
                                );
                            }
                            Err(err) => {
                                components_scanned += 1;
                                checks.push(DoctorCheckResult {
                                    id: format!(
                                        "component.manifest.{}",
                                        path.file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("unknown")
                                    ),
                                    status: "failed".to_owned(),
                                    target: Some(path.display().to_string()),
                                    message: format!("invalid component manifest: {err}"),
                                    fix_hint: Some(
                                        "Fix or remove the invalid owo-component.json manifest"
                                            .to_owned(),
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    for apps_dir in &discovery_roots.app_bundle_dirs {
        let Ok(Some(entries)) = scan_verified_app_bundles_dir(apps_dir, expected_uid) else {
            continue;
        };
        for app_path in entries {
            let Some(name) = app_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("OwO ") || !name.ends_with(".app") {
                continue;
            }
            if verify_bundle_chain(&app_path, expected_uid).is_err() {
                continue;
            }
            let manifest_path = app_path
                .join("Contents")
                .join("Resources")
                .join("owo-component.json");
            if !matches!(check_not_symlink(&manifest_path), Ok(Some(_))) {
                continue;
            }
            match load_component_manifest(
                &manifest_path,
                &app_path,
                Some(app_path.clone()),
                expected_uid,
            ) {
                Ok(manifest) => {
                    if !seen_services.insert(manifest.service_id.clone()) {
                        continue;
                    }
                    components_scanned += 1;
                    checks.push(DoctorCheckResult {
                        id: format!("component.{}.manifest", manifest.service_id),
                        status: "ok".to_owned(),
                        target: Some(manifest_path.display().to_string()),
                        message: format!(
                            "valid v2 bundle manifest for '{}' (v{})",
                            manifest.service_id, manifest.version
                        ),
                        fix_hint: None,
                    });
                    run_component_checks(
                        owo_home,
                        &manifest.owning_root,
                        socket_path,
                        &manifest,
                        fix,
                        &mut checked_dbs,
                        &mut checks,
                    );
                }
                Err(err) => {
                    components_scanned += 1;
                    checks.push(DoctorCheckResult {
                        id: format!("component.bundle.{name}"),
                        status: "failed".to_owned(),
                        target: Some(manifest_path.display().to_string()),
                        message: format!("invalid bundle component manifest: {err}"),
                        fix_hint: Some("Reinstall the OwO app bundle".to_owned()),
                    });
                }
            }
        }
    }

    // 4. Inspect any existing *.db files under global/db/ dynamically (zero hardcoded DB names).
    let global_db_dir = owo_home.join("global").join("db");
    match check_no_symlink_components_under(owo_home, &global_db_dir) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "global.db.dir".to_owned(),
                status: "failed".to_owned(),
                target: Some(global_db_dir.display().to_string()),
                message: format!("global/db symlink rejected: {err}"),
                fix_hint: Some("Replace symlinked global/db with a real 0700 directory".to_owned()),
            });
        }
        Ok(()) => {
            if matches!(check_not_symlink(&global_db_dir), Ok(Some(ref m)) if m.is_dir()) {
                match list_sorted_with_ext(&global_db_dir, "db") {
                    Err(err) => {
                        checks.push(DoctorCheckResult {
                            id: "global.db.dir.read".to_owned(),
                            status: "failed".to_owned(),
                            target: Some(global_db_dir.display().to_string()),
                            message: format!("failed to scan global/db: {err}"),
                            fix_hint: Some("Verify read permissions on global/db".to_owned()),
                        });
                    }
                    Ok(db_paths) => {
                        for db_path in db_paths {
                            if checked_dbs.insert(db_path.clone()) {
                                let name =
                                    db_path.file_name().and_then(|n| n.to_str()).unwrap_or("db");
                                check_or_fix_sqlite_db(
                                    &format!("global.db.{name}"),
                                    owo_home,
                                    &db_path,
                                    fix,
                                    &mut checks,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Detect (and with `--fix`, migrate) legacy v1 `~/.config/owo/owo.toml` into `owo.db`.
    if let Some(legacy_path) = default_legacy_owo_toml_path() {
        check_or_migrate_legacy_owo_toml(&legacy_path, socket_path, fix, &mut checks);
    }

    // 6. Report (and with `--fix`, restart) supervised components owod marks degraded or missing.
    check_or_fix_supervised_components(socket_path, fix, &mut checks);

    let fixed_count = checks.iter().filter(|c| c.status == "fixed").count();
    let warn_count = checks.iter().filter(|c| c.status == "warn").count();
    let failed_count = checks.iter().filter(|c| c.status == "failed").count();

    Ok(DoctorReport {
        ok: failed_count == 0 && (!strict || warn_count == 0),
        fix_mode: fix,
        strict_mode: strict,
        components_scanned,
        fixed_count,
        warn_count,
        failed_count,
        checks,
    })
}

/// Timeout for reading supervision state from owod.
const SUPERVISION_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// `service.start` waits up to owod's 5s cold-start budget.
const SUPERVISION_START_TIMEOUT: Duration = Duration::from_secs(10);

fn check_or_fix_supervised_components(
    socket_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    // owod being offline is already reported by the socket check; nothing to supervise then.
    let Ok(mut rpc) = RpcClient::connect(socket_path, SUPERVISION_READ_TIMEOUT) else {
        return;
    };
    let health = match rpc.call_raw("service.health", Map::new()) {
        Ok(health) => health,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "components.supervision".to_owned(),
                status: "warn".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: format!("cannot read component supervision from owod: {err}"),
                fix_hint: Some("Run `owo daemon status`".to_owned()),
            });
            return;
        }
    };
    checks.extend(supervision_checks(&health, fix, |service_id| {
        let mut params = Map::new();
        params.insert(
            "service_id".to_owned(),
            Value::String(service_id.to_owned()),
        );
        RpcClient::connect(socket_path, SUPERVISION_START_TIMEOUT)
            .and_then(|mut rpc| rpc.call_raw("service.start", params))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }));
}

/// Turns `service.health` `supervised[]` into doctor checks. Degraded fails, offline warns, and
/// with `fix` each one is restarted through `start`.
fn supervision_checks(
    health: &Map<String, Value>,
    fix: bool,
    mut start: impl FnMut(&str) -> Result<(), String>,
) -> Vec<DoctorCheckResult> {
    let entries = health
        .get("supervised")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    entries
        .iter()
        .filter_map(|entry| {
            let service_id = entry.get("service_id")?.as_str()?;
            let status = entry.get("status")?.as_str()?;
            let failing = match status {
                "degraded" => "failed",
                // `pending` is already being relaunched by owod; starting it again would race.
                "missing" => "warn",
                _ => return None,
            };
            let id = format!("component.{service_id}.supervision");
            let target = Some(service_id.to_owned());
            if !fix {
                return Some(DoctorCheckResult {
                    id,
                    status: failing.to_owned(),
                    target,
                    message: format!("supervised component '{service_id}' is {status}"),
                    fix_hint: Some(format!("Run `owo doctor --fix` to restart '{service_id}'")),
                });
            }
            Some(match start(service_id) {
                Ok(()) => DoctorCheckResult {
                    id,
                    status: "fixed".to_owned(),
                    target,
                    message: format!("restarted {status} component '{service_id}'"),
                    fix_hint: None,
                },
                Err(err) => DoctorCheckResult {
                    id,
                    status: "failed".to_owned(),
                    target,
                    message: format!("failed to restart {status} component '{service_id}': {err}"),
                    fix_hint: Some(format!("Run `owo log query` and check '{service_id}'")),
                },
            })
        })
        .collect()
}

fn default_legacy_owo_toml_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    let home_path = PathBuf::from(home);
    reject_traversal(&home_path, "HOME").ok()?;
    Some(home_path.join(".config").join("owo").join("owo.toml"))
}

/// Validates and (when `fix = true`) migrates a legacy v1 `~/.config/owo/owo.toml` file into
/// `owod`'s `owo.db` via `config.import_batch` (`tag: "legacy-owo-toml"`), rejecting secret-typed
/// keys with macOS Keychain guidance and archiving the migrated file to `.migrated` for idempotency.
pub fn check_or_migrate_legacy_owo_toml(
    legacy_path: &Path,
    socket_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let target_str = legacy_path.display().to_string();
    if let Some(parent) = legacy_path.parent() {
        if let Err(err) = check_not_symlink(parent) {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("refused symlinked legacy config directory: {err}"),
                fix_hint: Some("Replace symlinked ~/.config/owo with a real directory".to_owned()),
            });
            return;
        }
    }
    let meta = match check_not_symlink(legacy_path) {
        Ok(Some(m)) => m,
        Ok(None) => return,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("refused symlinked legacy owo.toml: {err}"),
                fix_hint: Some(
                    "Remove the symlink or replace it with a regular 0600 file before migrating"
                        .to_owned(),
                ),
            });
            return;
        }
    };
    if !meta.is_file() {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: "legacy owo.toml path is not a regular file".to_owned(),
            fix_hint: Some(
                "Remove or replace the non-regular entry at ~/.config/owo/owo.toml".to_owned(),
            ),
        });
        return;
    }
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.permissions().mode() & 0o7777;
    if meta.uid() != expected_uid || (mode & 0o022) != 0 {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "refused insecure legacy owo.toml (uid={}, expected_uid={expected_uid}, mode={mode:04o}); must be same-UID and 0600/0644",
                meta.uid()
            ),
            fix_hint: Some("Run `chmod 0600 ~/.config/owo/owo.toml` and retry `owo doctor --fix`".to_owned()),
        });
        return;
    }
    if meta.len() > MAX_LEGACY_TOML_BYTES {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy owo.toml exceeds {MAX_LEGACY_TOML_BYTES}-byte safety cap ({} bytes)",
                meta.len()
            ),
            fix_hint: Some("Inspect ~/.config/owo/owo.toml for unintended large data".to_owned()),
        });
        return;
    }

    let file = match open_regular_nofollow(legacy_path) {
        Ok(f) => f,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("failed to open legacy owo.toml: {err}"),
                fix_hint: Some("Verify read permissions on ~/.config/owo/owo.toml".to_owned()),
            });
            return;
        }
    };
    let mut raw = Vec::new();
    if let Err(err) = Read::take(file, MAX_LEGACY_TOML_BYTES + 1).read_to_end(&mut raw) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!("failed to read legacy owo.toml: {err}"),
            fix_hint: None,
        });
        return;
    }
    if raw.len() as u64 > MAX_LEGACY_TOML_BYTES {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy owo.toml exceeded {MAX_LEGACY_TOML_BYTES}-byte limit while reading"
            ),
            fix_hint: None,
        });
        return;
    }
    let content = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("legacy owo.toml is not valid UTF-8: {err}"),
                fix_hint: None,
            });
            return;
        }
    };

    let parsed = match parse_legacy_owo_toml(&content) {
        Ok(p) => p,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("failed to parse legacy owo.toml: {err}"),
                fix_hint: Some("Fix syntax errors in ~/.config/owo/owo.toml and retry".to_owned()),
            });
            return;
        }
    };

    if !fix {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "warn".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy v1 owo.toml detected ({} non-secret key(s) ready to migrate, {} secret key(s) require Keychain)",
                parsed.entries.len(),
                parsed.rejected_secrets.len()
            ),
            fix_hint: Some(
                "Run `owo doctor --fix` while `owod` is running to import non-secret keys into owo.db"
                    .to_owned(),
            ),
        });
        return;
    }

    if !parsed.entries.is_empty() {
        let mut rpc = match RpcClient::connect(socket_path, LEGACY_MIGRATION_RPC_TIMEOUT) {
            Ok(client) => client,
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: "legacy.owo_toml".to_owned(),
                    status: "warn".to_owned(),
                    target: Some(target_str),
                    message: format!(
                        "cannot migrate legacy owo.toml while owod is offline at {}: {err}",
                        socket_path.display()
                    ),
                    fix_hint: Some(
                        "Start `owod` (`owo daemon start`) and re-run `owo doctor --fix`"
                            .to_owned(),
                    ),
                });
                return;
            }
        };
        let entries_val = match serde_json::to_value(&parsed.entries) {
            Ok(v) => v,
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: "legacy.owo_toml".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target_str),
                    message: format!("failed to encode legacy owo.toml entries: {err}"),
                    fix_hint: None,
                });
                return;
            }
        };
        let mut params = Map::new();
        params.insert("entries".to_owned(), entries_val);
        params.insert(
            "tag".to_owned(),
            Value::String(LEGACY_TOML_IMPORT_TAG.to_owned()),
        );
        if let Err(err) = rpc.call_raw("config.import_batch", params) {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("config.import_batch rejected legacy owo.toml: {err}"),
                fix_hint: Some(
                    "Inspect invalid keys in ~/.config/owo/owo.toml and retry".to_owned(),
                ),
            });
            return;
        }
    }

    let archive_path = append_suffix(legacy_path, ".migrated");
    if let Err(err) = check_not_symlink(&archive_path) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(archive_path.display().to_string()),
            message: format!("refused symlink at legacy archive destination: {err}"),
            fix_hint: Some("Remove the symlink at ~/.config/owo/owo.toml.migrated".to_owned()),
        });
        return;
    }
    if let Err(err) = fs::rename(legacy_path, &archive_path) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "imported legacy owo.toml into owo.db but failed to archive to '{}': {err}",
                archive_path.display()
            ),
            fix_hint: Some(
                "Manually rename ~/.config/owo/owo.toml to ~/.config/owo/owo.toml.migrated"
                    .to_owned(),
            ),
        });
        return;
    }
    let _ = fs::set_permissions(&archive_path, fs::Permissions::from_mode(0o600));

    checks.push(DoctorCheckResult {
        id: "legacy.owo_toml".to_owned(),
        status: "fixed".to_owned(),
        target: Some(archive_path.display().to_string()),
        message: format!(
            "migrated {} non-secret key(s) from legacy owo.toml into owo.db (tag '{}') and archived file",
            parsed.entries.len(),
            LEGACY_TOML_IMPORT_TAG
        ),
        fix_hint: None,
    });

    if !parsed.rejected_secrets.is_empty() {
        let key_names: Vec<&str> = parsed
            .rejected_secrets
            .iter()
            .map(|r| r.key.as_str())
            .collect();
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml.secrets".to_owned(),
            status: "warn".to_owned(),
            target: Some(archive_path.display().to_string()),
            message: format!(
                "rejected {} secret key(s) [{}] — plaintext secrets are never stored in owo.db",
                key_names.len(),
                key_names.join(", ")
            ),
            fix_hint: Some(
                "Store secret values in macOS Keychain and configure 'keychain://<service>/<account>' references via `owo config set`"
                    .to_owned(),
            ),
        });
    }
}

/// Backs up all SQLite databases discovered dynamically via component `storage.sqlite_dbs[]`
/// (plus any existing `*.db` files in `$OWO_HOME/global/db/`) at `0600` permissions.
pub fn execute_backup(owo_home: &Path, out_dir: Option<&Path>) -> Result<BackupReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let _ = check_not_symlink(owo_home)?;

    let (backup_dir, enforce_out_0700) = match out_dir {
        Some(dir) => {
            reject_traversal(dir, "--out")?;
            let _ = check_not_symlink(dir)?;
            ensure_external_dir(dir)?;
            (dir.to_path_buf(), false)
        }
        None => {
            let backups_root = owo_home.join("global").join("backups");
            check_no_symlink_components_under(owo_home, &backups_root)?;
            ensure_dir_0700(&backups_root)?;
            let dir = backups_root.join(format!("backup-{}", now_unix_ms()));
            ensure_dir_0700(&dir)?;
            (dir, true)
        }
    };

    let mut targets: Vec<(String, String, String, PathBuf)> = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for db in discover_component_dbs(owo_home)? {
        if !db.backup {
            continue;
        }
        if check_not_symlink(&db.full_path)?.is_none() {
            continue;
        }
        if seen_paths.insert(db.full_path.clone()) {
            targets.push((db.service_id, db.name, db.rel_path, db.full_path));
        }
    }

    // Dynamically discover any existing *.db files under global/db not already covered by a manifest.
    let global_db_dir = owo_home.join("global").join("db");
    check_no_symlink_components_under(owo_home, &global_db_dir)?;
    if let Some(meta) = check_not_symlink(&global_db_dir)? {
        if meta.is_dir() {
            for p in list_sorted_with_ext(&global_db_dir, "db")? {
                let _ = check_not_symlink(&p)?;
                if seen_paths.insert(p.clone()) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        let _ = validate_safe_filename(name, "global db filename")?;
                        targets.push(("global".to_owned(), name.to_owned(), name.to_owned(), p));
                    }
                }
            }
        }
    }

    let mut databases = Vec::with_capacity(targets.len());
    for (service_id, name, rel_path, src_path) in targets {
        check_no_symlink_components_under(owo_home, &src_path)?;
        ensure_no_uncheckpointed_wal(&src_path)?;

        let archive_rel_path = format!("dbs/{service_id}/{rel_path}");
        let rel_buf = validate_safe_rel_path_max(
            &archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "backup archive path",
        )?;
        let dest_path = backup_dir.join(rel_buf);
        check_no_symlink_components_under(&backup_dir, &dest_path)?;

        let size_bytes = copy_atomic_0600(&src_path, &dest_path, "backup", true)?;
        // Read user_version from the copied archive file (zero TOCTOU between read and copy).
        let user_version = read_sqlite_header_user_version(&dest_path)?;
        databases.push(BackupDbRecord {
            service_id,
            name,
            rel_path,
            archive_rel_path,
            user_version,
            size_bytes,
        });
    }

    let manifest_path = backup_dir.join(BACKUP_MANIFEST_FILENAME);
    let manifest_json = json!({
        "schema_version": 1,
        "created_ts_ms": now_unix_ms(),
        "databases": backup_records_to_json(&databases),
    });
    let encoded = serde_json::to_vec_pretty(&manifest_json)
        .map_err(|err| RpcError::Protocol(format!("serialize backup manifest: {err}")))?;
    if enforce_out_0700 {
        crate::write_atomic_0600(&manifest_path, &encoded, "backup-manifest")?;
    } else {
        write_atomic_0600_external(&manifest_path, &encoded, "backup-manifest")?;
    }

    Ok(BackupReport {
        backup_dir,
        manifest_path,
        databases,
    })
}

/// Restores SQLite databases from `from_dir/backup-manifest.json` strictly into authorized paths
/// declared by installed component manifests' `storage.sqlite_dbs[]` (or `$OWO_HOME/global/db/`),
/// enforcing `0600` permissions, SQLite header `[60..64]` match, and symlink/traversal rejection.
pub fn execute_restore(owo_home: &Path, from_dir: &Path) -> Result<RestoreReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    reject_traversal(from_dir, "--from")?;
    let _ = check_not_symlink(owo_home)?;
    let Some(from_meta) = check_not_symlink(from_dir)? else {
        return Err(RpcError::InvalidArgument(format!(
            "backup directory '{}' does not exist",
            from_dir.display()
        )));
    };
    if !from_meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "backup path '{}' is not a directory",
            from_dir.display()
        )));
    }

    let manifest_path = from_dir.join(BACKUP_MANIFEST_FILENAME);
    let records = read_backup_manifest(&manifest_path)?;

    // Build authorized destination map strictly from discovered storage.sqlite_dbs[].
    let mut authorized: BTreeMap<(String, String), PathBuf> = BTreeMap::new();
    for db in discover_component_dbs(owo_home)? {
        authorized.insert((db.service_id, db.rel_path), db.full_path);
    }

    // Pre-validate every archive, destination, and sibling db-versions.json before mutating disk.
    let mut plan: Vec<(BackupDbRecord, PathBuf, PathBuf)> = Vec::with_capacity(records.len());
    let mut validated_ledgers: BTreeSet<PathBuf> = BTreeSet::new();

    for rec in records {
        let archive_rel = validate_safe_rel_path_max(
            &rec.archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "archive_rel_path",
        )?;
        let src_path = from_dir.join(archive_rel);
        check_no_symlink_components_under(from_dir, &src_path)?;

        let dest_path = if let Some(path) =
            authorized.get(&(rec.service_id.clone(), rec.rel_path.clone()))
        {
            path.clone()
        } else if rec.service_id == "global" {
            let safe_name = validate_safe_filename(&rec.rel_path, "global restore filename")?;
            if !safe_name.ends_with(".db") {
                return Err(RpcError::InvalidArgument(format!(
                    "refusing non-.db global restore target '{safe_name}'"
                )));
            }
            owo_home.join("global").join("db").join(safe_name)
        } else {
            return Err(RpcError::InvalidArgument(format!(
                "refusing restore of undeclared database '{}:{}' (not listed in any installed component storage.sqlite_dbs[])",
                rec.service_id, rec.rel_path
            )));
        };

        check_no_symlink_components_under(owo_home, &dest_path)?;
        if let Some(dest_meta) = check_not_symlink(&dest_path)? {
            if dest_meta.is_dir() {
                return Err(RpcError::InvalidArgument(format!(
                    "refusing to overwrite directory '{}' during restore",
                    dest_path.display()
                )));
            }
        }

        if let Some(parent) = dest_path.parent() {
            let versions_path = parent.join(DB_VERSIONS_FILENAME);
            if validated_ledgers.insert(versions_path.clone())
                && check_not_symlink(&versions_path)?.is_some()
            {
                let _ = read_db_versions_file(&versions_path)?;
            }
        }

        let archived_ver = read_sqlite_header_user_version(&src_path)?;
        if archived_ver != rec.user_version {
            return Err(RpcError::Protocol(format!(
                "backup archive '{}' header user_version ({archived_ver}) does not match manifest ({})",
                src_path.display(),
                rec.user_version
            )));
        }
        plan.push((rec, src_path, dest_path));
    }

    let mut restored = Vec::with_capacity(plan.len());
    for (mut rec, src_path, dest_path) in plan {
        let copied =
            atomic_restore_db_from_snapshot(&src_path, &dest_path, Some(rec.user_version))?;
        rec.size_bytes = copied;

        if let Some(parent) = dest_path.parent() {
            let versions_path = parent.join(DB_VERSIONS_FILENAME);
            if check_not_symlink(&versions_path)?.is_some() {
                if let Some(db_name) = dest_path.file_name().and_then(|n| n.to_str()) {
                    let mut ledger = read_db_versions_file(&versions_path)?;
                    let extra = ledger
                        .get(db_name)
                        .map(|r| r.extra.clone())
                        .unwrap_or_default();
                    ledger.insert(
                        db_name.to_owned(),
                        DbVersionRecord {
                            user_version: rec.user_version,
                            pre_migration_backup: None,
                            updated_ts_ms: now_unix_ms(),
                            extra,
                        },
                    );
                    write_db_versions_file(&versions_path, &ledger)?;
                }
            }
        }
        restored.push(rec);
    }

    Ok(RestoreReport {
        backup_dir: from_dir.to_path_buf(),
        restored,
    })
}

/// CLI entrypoint for `owo doctor [--fix] [--strict]`.
pub fn run_doctor_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let mut fix = false;
    let mut strict = false;
    for arg in args {
        match arg.as_str() {
            "--fix" if !fix => fix = true,
            "--strict" if !strict => strict = true,
            _ => {
                return Err(RpcError::InvalidArgument(
                    "usage: owo doctor [--fix] [--strict]".to_owned(),
                ));
            }
        }
    }
    let owo_home = resolve_owo_home()?;
    let socket_path = resolve_socket_path()?;
    let report = run_doctor_with_options(
        &owo_home,
        &socket_path,
        DoctorOptions {
            fix,
            strict,
            prefix: None,
        },
    )?;
    write_pretty_json(stdout, &report.to_json_value())?;
    if !report.ok {
        if report.failed_count > 0 {
            return Err(RpcError::Protocol(format!(
                "owo doctor found {} failing check(s); rerun with `owo doctor --fix`",
                report.failed_count
            )));
        }
        return Err(RpcError::Protocol(format!(
            "owo doctor --strict failed with {} warning(s)",
            report.warn_count
        )));
    }
    Ok(())
}

/// CLI entrypoint for `owo backup [--out <dir>]`.
pub fn run_backup_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let out_dir = match args {
        [] => None,
        [flag, dir] if flag == "--out" => {
            let p = PathBuf::from(dir);
            reject_traversal(&p, "--out")?;
            Some(p)
        }
        _ => {
            return Err(RpcError::InvalidArgument(
                "usage: owo backup [--out <dir>]".to_owned(),
            ));
        }
    };
    let owo_home = resolve_owo_home()?;
    if let Ok(sock) = resolve_socket_path() {
        if is_socket_actively_listening(&sock) {
            return Err(RpcError::Protocol(
                "refusing offline backup while owod is running; stop the daemon first (`owo daemon stop`)"
                    .to_owned(),
            ));
        }
    }
    let report = execute_backup(&owo_home, out_dir.as_deref())?;
    write_pretty_json(stdout, &report.to_json_value())
}

/// CLI entrypoint for `owo restore --from <dir>`.
pub fn run_restore_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let from_dir = match args {
        [flag, dir] if flag == "--from" => {
            let p = PathBuf::from(dir);
            reject_traversal(&p, "--from")?;
            p
        }
        _ => {
            return Err(RpcError::InvalidArgument(
                "usage: owo restore --from <dir>".to_owned(),
            ));
        }
    };
    let owo_home = resolve_owo_home()?;
    if let Ok(sock) = resolve_socket_path() {
        if is_socket_actively_listening(&sock) {
            return Err(RpcError::Protocol(
                "refusing offline restore while owod is running; stop the daemon first (`owo daemon stop`)"
                    .to_owned(),
            ));
        }
    }
    let report = execute_restore(&owo_home, &from_dir)?;
    write_pretty_json(stdout, &report.to_json_value())
}

fn ensure_no_uncheckpointed_wal(db_path: &Path) -> Result<(), RpcError> {
    let wal_path = append_suffix(db_path, "-wal");
    if let Some(meta) = check_not_symlink(&wal_path)? {
        if meta.len() > 0 {
            return Err(RpcError::Protocol(format!(
                "refusing raw copy of '{}' while non-empty WAL '{}' ({} bytes) is present; stop daemon and checkpoint WAL first",
                db_path.display(),
                wal_path.display(),
                meta.len()
            )));
        }
    }
    Ok(())
}

fn list_sorted_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, RpcError> {
    let mut out = Vec::new();
    for entry_res in
        fs::read_dir(dir).map_err(|err| io_err(format!("read_dir '{}'", dir.display()), err))?
    {
        let entry =
            entry_res.map_err(|err| io_err(format!("read_dir entry '{}'", dir.display()), err))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn load_component_manifest(
    path: &Path,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    expected_uid: u32,
) -> Result<ComponentManifest, RpcError> {
    reject_traversal(path, "component manifest")?;
    // Open once with `O_NOFOLLOW`, verify UID/mode on the opened FD (`fstat`), and read with a
    // hard 64 KiB bound from that same FD to eliminate TOCTOU races.
    let file = open_regular_nofollow(path)?;
    let meta = file.metadata().map_err(|err| {
        io_err(
            format!("fstat component manifest '{}'", path.display()),
            err,
        )
    })?;
    let mode = meta.permissions().mode() & 0o7777;
    let allow_root_owner = app_bundle_path
        .as_deref()
        .is_some_and(is_system_applications_bundle);
    if !is_trusted_bundle_owner_and_mode(meta.uid(), mode, expected_uid, allow_root_owner) {
        return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: if allow_root_owner {
                "system /Applications bundle manifest must be same-UID or root-owned and not group/world writable"
            } else {
                "component manifest must be same-UID and not group/world writable"
            }
            .into(),
        }));
    }
    let mut buf = Vec::new();
    file.take(MAX_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| io_err(format!("read component manifest '{}'", path.display()), err))?;
    if buf.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(RpcError::Protocol(format!(
            "component manifest '{}' exceeds {MAX_MANIFEST_BYTES}-byte limit",
            path.display()
        )));
    }
    let parsed: Value = serde_json::from_slice(&buf).map_err(|err| {
        RpcError::InvalidArgument(format!(
            "invalid JSON in component manifest '{}': {err}",
            path.display()
        ))
    })?;
    let obj = match parsed {
        Value::Object(map) => map,
        _ => {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' must be a JSON object",
                path.display()
            )));
        }
    };

    if obj.contains_key("direct_socket_path") || obj.contains_key("unix_path") {
        return Err(RpcError::InvalidArgument(format!(
            "component manifest '{}' declares forbidden side-socket field (direct_socket_path/unix_path)",
            path.display()
        )));
    }

    if obj.get("schema_version").and_then(Value::as_u64) != Some(2) {
        return Err(RpcError::InvalidArgument(format!(
            "component manifest '{}' must declare schema_version = 2",
            path.display()
        )));
    }

    let service_id = obj
        .get("service_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "component manifest '{}' missing string 'service_id'",
                path.display()
            ))
        })?
        .to_owned();
    if !is_valid_service_id(&service_id) {
        return Err(RpcError::InvalidArgument(format!(
            "component manifest '{}' has invalid service_id '{service_id}' (must match ^[a-z0-9][a-z0-9-]{{0,31}}$; '_' is banned)",
            path.display()
        )));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "component manifest '{}' missing string 'version'",
                path.display()
            ))
        })?
        .to_owned();

    let launch_obj = obj
        .get("launch")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "component manifest '{}' missing object 'launch'",
                path.display()
            ))
        })?;

    let executable_rel = match obj.get("executable_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let _ = validate_safe_rel_path(s, "executable_rel")?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'executable_rel' must be a string",
                path.display()
            )));
        }
    };
    let launch_label = match launch_obj.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'launch.label' must be a string",
                path.display()
            )));
        }
    };
    let launch_bin_rel = match launch_obj.get("bin_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let _ = validate_safe_rel_path(s, "launch.bin_rel")?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'launch.bin_rel' must be a string",
                path.display()
            )));
        }
    };
    let launch_executable_rel = match launch_obj.get("executable_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let _ = validate_safe_rel_path(s, "launch.executable_rel")?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'launch.executable_rel' must be a string",
                path.display()
            )));
        }
    };
    let mut launch_args = Vec::new();
    if let Some(args_val) = launch_obj.get("args") {
        let Some(arr) = args_val.as_array() else {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'launch.args' must be an array",
                path.display()
            )));
        };
        if arr.len() > 32 {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' exceeds 32 launch.args entries",
                path.display()
            )));
        }
        for item in arr {
            let Some(arg) = item.as_str() else {
                return Err(RpcError::InvalidArgument(format!(
                    "component manifest '{}' launch.args entries must be strings",
                    path.display()
                )));
            };
            if arg.is_empty()
                || arg.len() > 256
                || arg.contains('\0')
                || arg == ".."
                || arg.contains("../")
                || arg.contains("/..")
            {
                return Err(RpcError::InvalidArgument(format!(
                    "component manifest '{}' has invalid launch.args entry '{arg}'",
                    path.display()
                )));
            }
            launch_args.push(arg.to_owned());
        }
    }
    let mut launch_env = BTreeMap::new();
    if let Some(env_val) = launch_obj.get("env") {
        let Some(map) = env_val.as_object() else {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' field 'launch.env' must be an object",
                path.display()
            )));
        };
        if map.len() > 32 {
            return Err(RpcError::InvalidArgument(format!(
                "component manifest '{}' exceeds 32 launch.env entries",
                path.display()
            )));
        }
        for (k, v) in map {
            let kb = k.as_bytes();
            if kb.is_empty()
                || kb.len() > 64
                || !(kb[0].is_ascii_alphabetic() || kb[0] == b'_')
                || !kb.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(RpcError::InvalidArgument(format!(
                    "component manifest '{}' has invalid launch.env key '{k}'",
                    path.display()
                )));
            }
            let Some(vs) = v.as_str() else {
                return Err(RpcError::InvalidArgument(format!(
                    "component manifest '{}' launch.env value for '{k}' must be a string",
                    path.display()
                )));
            };
            if vs.len() > 256 || vs.contains('\0') {
                return Err(RpcError::InvalidArgument(format!(
                    "component manifest '{}' has invalid launch.env value for '{k}'",
                    path.display()
                )));
            }
            launch_env.insert(k.clone(), vs.to_owned());
        }
    }
    let launch_keep_alive = launch_obj
        .get("keep_alive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let launch_run_at_load = launch_obj
        .get("run_at_load")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let launch_on_demand = launch_obj
        .get("on_demand")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bundle_name = obj
        .get("bundle_name")
        .or_else(|| launch_obj.get("bundle_name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let sqlite_dbs = parse_storage_sqlite_dbs(&obj, path)?;
    let (doctor_bin_rel, doctor_checks) = parse_doctor_section(&obj, path)?;

    Ok(ComponentManifest {
        service_id,
        version,
        manifest_path: path.to_path_buf(),
        owning_root: owning_root.to_path_buf(),
        app_bundle_path,
        executable_rel,
        launch_label,
        launch_bin_rel,
        launch_executable_rel,
        launch_args,
        launch_env,
        launch_keep_alive,
        launch_run_at_load,
        launch_on_demand,
        bundle_name,
        sqlite_dbs,
        doctor_bin_rel,
        doctor_checks,
    })
}

fn parse_storage_sqlite_dbs(
    obj: &Map<String, Value>,
    path: &Path,
) -> Result<Vec<ComponentSqliteDbSpec>, RpcError> {
    let Some(storage_val) = obj.get("storage") else {
        return Ok(Vec::new());
    };
    let Some(storage_obj) = storage_val.as_object() else {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' field 'storage' must be an object",
            path.display()
        )));
    };
    let Some(dbs_val) = storage_obj.get("sqlite_dbs") else {
        return Ok(Vec::new());
    };
    let Some(items) = dbs_val.as_array() else {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' field 'storage.sqlite_dbs' must be an array",
            path.display()
        )));
    };
    if items.len() > 16 {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' exceeds 16 storage.sqlite_dbs entries",
            path.display()
        )));
    }

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(rec) = item.as_object() else {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry must be an object",
                path.display()
            )));
        };
        let name = rec.get("name").and_then(Value::as_str).ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry missing 'name'",
                path.display()
            ))
        })?;
        let _ = validate_safe_filename(name, "storage.sqlite_dbs[].name")?;

        let rel_path = rec.get("rel_path").and_then(Value::as_str).ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry missing 'rel_path'",
                path.display()
            ))
        })?;
        let _ = validate_safe_rel_path(rel_path, "storage.sqlite_dbs[].rel_path")?;

        let schema_v64 = rec
            .get("schema_version")
            .and_then(Value::as_u64)
            .filter(|&v| v >= 1)
            .ok_or_else(|| {
                RpcError::InvalidArgument(format!(
                    "manifest '{}' storage.sqlite_dbs entry missing integer schema_version >= 1",
                    path.display()
                ))
            })?;
        let schema_version = u32::try_from(schema_v64).map_err(|_| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' schema_version {schema_v64} exceeds u32",
                path.display()
            ))
        })?;

        let backup = rec.get("backup").and_then(Value::as_bool).unwrap_or(true);
        let rollback = rec.get("rollback").and_then(Value::as_bool).unwrap_or(true);

        out.push(ComponentSqliteDbSpec {
            name: name.to_owned(),
            rel_path: rel_path.to_owned(),
            schema_version,
            backup,
            rollback,
        });
    }
    Ok(out)
}

fn parse_doctor_section(
    obj: &Map<String, Value>,
    path: &Path,
) -> Result<(Option<String>, Vec<ComponentDoctorCheckSpec>), RpcError> {
    let Some(doc_val) = obj.get("doctor") else {
        return Ok((None, Vec::new()));
    };
    let Some(doc_obj) = doc_val.as_object() else {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' field 'doctor' must be an object",
            path.display()
        )));
    };
    let bin_rel = match doc_obj.get("bin_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let _ = validate_safe_rel_path(s, "doctor.bin_rel")?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' field 'doctor.bin_rel' must be a string",
                path.display()
            )));
        }
    };

    let mut checks = Vec::new();
    if let Some(checks_val) = doc_obj.get("checks") {
        let Some(arr) = checks_val.as_array() else {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' field 'doctor.checks' must be an array",
                path.display()
            )));
        };
        if arr.len() > 32 {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' exceeds 32 doctor.checks entries",
                path.display()
            )));
        }
        for item in arr {
            let Some(rec) = item.as_object() else {
                return Err(RpcError::InvalidArgument(format!(
                    "manifest '{}' doctor.checks entry must be an object",
                    path.display()
                )));
            };
            let id = rec
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor.checks entry missing 'id'",
                        path.display()
                    ))
                })?
                .to_owned();
            let kind = rec
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor.checks entry missing 'kind'",
                        path.display()
                    ))
                })?
                .to_owned();
            if !matches!(
                kind.as_str(),
                "path_exists" | "mode_check" | "sqlite_header" | "socket_dial" | "command"
            ) {
                return Err(RpcError::InvalidArgument(format!(
                    "manifest '{}' doctor check '{id}' has unsupported kind '{kind}'",
                    path.display()
                )));
            }
            let target_rel = match rec.get("target_rel") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let _ = validate_safe_rel_path(s, "doctor.checks[].target_rel")?;
                    Some(s.clone())
                }
                Some(_) => {
                    return Err(RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor check '{id}' target_rel must be string",
                        path.display()
                    )));
                }
            };
            let fix_hint = rec
                .get("fix_hint")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            checks.push(ComponentDoctorCheckSpec {
                id,
                kind,
                target_rel,
                fix_hint,
            });
        }
    }

    Ok((bin_rel, checks))
}

fn check_or_fix_dir_0700(
    id: &str,
    owo_home: &Path,
    dir: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = check_no_symlink_components_under(owo_home, dir) {
        checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(dir.display().to_string()),
            message: format!("directory symlink rejected: {err}"),
            fix_hint: Some("Replace symlink with a real 0700 directory".to_owned()),
        });
        return;
    }

    match check_not_symlink(dir) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: id.to_owned(),
                status: "failed".to_owned(),
                target: Some(dir.display().to_string()),
                message: format!("directory check failed: {err}"),
                fix_hint: Some("Replace symlink with a real 0700 directory".to_owned()),
            });
        }
        Ok(None) => {
            if fix {
                match ensure_dir_0700(dir) {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: "created missing directory with 0700 permissions".to_owned(),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("failed to create directory: {err}"),
                        fix_hint: Some(format!("mkdir -m 0700 '{}'", dir.display())),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "required directory is missing".to_owned(),
                    fix_hint: Some("Run `owo doctor --fix` to create directory at 0700".to_owned()),
                });
            }
        }
        Ok(Some(meta)) => {
            if !meta.is_dir() {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "expected directory, found non-directory".to_owned(),
                    fix_hint: Some(
                        "Move conflicting file out of the way and re-run `owo doctor --fix`"
                            .to_owned(),
                    ),
                });
                return;
            }
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!(
                        "directory owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering and fix ownership/permissions manually (not auto-fixed by `owo doctor --fix`)",
                        dir.display()
                    )),
                });
            } else if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!(
                        "refusing group/world-writable directory (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, then remove it or run `chmod 0700 '{}'` manually (not auto-fixed by `owo doctor --fix`)",
                        dir.display(),
                        dir.display()
                    )),
                });
            } else if mode == 0o700 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "ok".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "directory exists with 0700 permissions".to_owned(),
                    fix_hint: None,
                });
            } else if fix {
                match ensure_dir_0700(dir) {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("tightened directory permissions from {mode:04o} to 0700"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("failed to tighten permissions from {mode:04o}: {err}"),
                        fix_hint: Some(format!(
                            "Inspect '{}' for tampering, then run `chmod 0700 '{}'` manually",
                            dir.display(),
                            dir.display()
                        )),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!("directory mode is {mode:04o}, expected 0700"),
                    fix_hint: Some(
                        "Run `owo doctor --fix` to tighten permissions to 0700".to_owned(),
                    ),
                });
            }
        }
    }
}

fn check_or_fix_socket(
    owo_home: &Path,
    socket_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = validate_socket_path(socket_path) {
        checks.push(DoctorCheckResult {
            id: "socket.path".to_owned(),
            status: "failed".to_owned(),
            target: Some(socket_path.display().to_string()),
            message: format!("invalid socket path: {err}"),
            fix_hint: Some(
                "Ensure OWO_HOME or OWO_CTL_SOCK keeps owod.sock <= 103 bytes".to_owned(),
            ),
        });
        return;
    }

    if socket_path.starts_with(owo_home) {
        if let Err(err) = check_no_symlink_components_under(owo_home, socket_path) {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "failed".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: format!("socket path symlink refused: {err}"),
                fix_hint: Some("Remove symlink in socket path and restart owod".to_owned()),
            });
            return;
        }
    }

    match check_not_symlink(socket_path) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "failed".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: format!("socket symlink refused: {err}"),
                fix_hint: Some("Remove symlink at owod.sock and restart owod".to_owned()),
            });
        }
        Ok(None) => {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "warn".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: "owod.sock is not present (daemon appears offline)".to_owned(),
                fix_hint: Some("Start owod via `owo daemon start`".to_owned()),
            });
        }
        Ok(Some(meta)) => {
            if !meta.file_type().is_socket() {
                checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: "owod.sock exists but is not a Unix domain socket".to_owned(),
                    fix_hint: Some(
                        "Remove non-socket file at owod.sock and restart owod".to_owned(),
                    ),
                });
                return;
            }
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!(
                        "owod.sock owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, remove it manually, and restart owod",
                        socket_path.display()
                    )),
                });
                return;
            }
            if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!(
                        "refusing group/world-writable owod.sock (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, remove it or run `chmod 0600 '{}'` manually, and restart owod",
                        socket_path.display(),
                        socket_path.display()
                    )),
                });
                return;
            }
            if mode != 0o600 {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!("owod.sock mode is {mode:04o}, expected 0600"),
                    fix_hint: Some(
                        "Restart owod to recreate owod.sock with 0600 permissions".to_owned(),
                    ),
                });
                return;
            }
            match UnixStream::connect(socket_path) {
                Ok(_stream) => checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "ok".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: "owod.sock is listening with 0600 permissions".to_owned(),
                    fix_hint: None,
                }),
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    if fix {
                        match fs::remove_file(socket_path) {
                            Ok(()) => checks.push(DoctorCheckResult {
                                id: "socket.owod".to_owned(),
                                status: "fixed".to_owned(),
                                target: Some(socket_path.display().to_string()),
                                message: "removed stale disconnected owod.sock".to_owned(),
                                fix_hint: None,
                            }),
                            Err(rm_err) => checks.push(DoctorCheckResult {
                                id: "socket.owod".to_owned(),
                                status: "failed".to_owned(),
                                target: Some(socket_path.display().to_string()),
                                message: format!("failed to remove stale socket: {rm_err}"),
                                fix_hint: Some(
                                    "Remove stale owod.sock manually and restart owod".to_owned(),
                                ),
                            }),
                        }
                    } else {
                        checks.push(DoctorCheckResult {
                            id: "socket.owod".to_owned(),
                            status: "failed".to_owned(),
                            target: Some(socket_path.display().to_string()),
                            message: "owod.sock is stale (connection refused)".to_owned(),
                            fix_hint: Some(
                                "Run `owo doctor --fix` to remove stale socket".to_owned(),
                            ),
                        });
                    }
                }
                Err(err) => checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "warn".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!("could not probe owod.sock: {err}"),
                    fix_hint: Some("Check `owo daemon status`".to_owned()),
                }),
            }
        }
    }
}

/// Resolves an optional install prefix from explicit override, `OWO_PREFIX`, `releases/current`,
/// or `current_exe()` walking up `bin/`/`libexec/`.
fn resolve_install_prefix_opt(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<Option<PathBuf>, RpcError> {
    if let Some(prefix) = explicit_prefix {
        reject_traversal(prefix, "OWO_PREFIX")?;
        return Ok(Some(prefix.to_path_buf()));
    }
    if let Some(env_prefix) = std::env::var_os("OWO_PREFIX").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_prefix);
        reject_traversal(&path, "OWO_PREFIX")?;
        return Ok(Some(path));
    }
    let releases_dir = owo_home.join("global").join("releases");
    let current_link = releases_dir.join("current");
    if let Ok(meta) = fs::symlink_metadata(&current_link) {
        if meta.file_type().is_symlink() {
            if let Ok(link_target) = fs::read_link(&current_link) {
                let candidate = if link_target.is_absolute() {
                    link_target
                } else {
                    releases_dir.join(link_target)
                };
                if reject_traversal(&candidate, "releases/current").is_ok() && candidate.is_dir() {
                    return Ok(Some(candidate));
                }
            }
        } else if meta.is_dir() {
            return Ok(Some(current_link));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let is_bin_dir = parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| matches!(n, "bin" | "libexec"));
            if is_bin_dir {
                if let Some(prefix) = parent.parent() {
                    return Ok(Some(prefix.to_path_buf()));
                }
            }
        }
    }
    Ok(None)
}

/// Resolves the active install prefix for prefix-relative `path_exists` probes (`libexec/*`, `bin/*`).
fn resolve_install_prefix(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<PathBuf, RpcError> {
    if let Some(prefix) = resolve_install_prefix_opt(owo_home, explicit_prefix)? {
        return Ok(prefix);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return Ok(parent.to_path_buf());
        }
    }
    Ok(owo_home.join("global").join("releases").join("current"))
}

fn is_prefix_relative_probe_target(manifest: &ComponentManifest, rel: &str) -> bool {
    rel.starts_with("libexec/")
        || rel.starts_with("bin/")
        || rel.starts_with("share/")
        || rel.starts_with("Applications/")
        || rel.starts_with("Contents/")
        || manifest.executable_rel.as_deref() == Some(rel)
        || manifest.launch_bin_rel.as_deref() == Some(rel)
        || manifest.launch_executable_rel.as_deref() == Some(rel)
}

fn run_component_checks(
    owo_home: &Path,
    install_prefix: &Path,
    socket_path: &Path,
    manifest: &ComponentManifest,
    fix: bool,
    checked_dbs: &mut BTreeSet<PathBuf>,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let base_dir = match resolve_component_data_dir(owo_home, &manifest.service_id) {
        Ok(dir) => dir,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: format!("component.{}.data_dir", manifest.service_id),
                status: "failed".to_owned(),
                target: None,
                message: format!("failed to resolve component data dir: {err}"),
                fix_hint: None,
            });
            return;
        }
    };

    for db in &manifest.sqlite_dbs {
        let db_path = base_dir.join(&db.rel_path);
        let db_id = format!("component.{}.db.{}", manifest.service_id, db.name);
        if let Err(err) = check_no_symlink_components_under(owo_home, &db_path) {
            checks.push(DoctorCheckResult {
                id: db_id,
                status: "failed".to_owned(),
                target: Some(db_path.display().to_string()),
                message: format!("component database symlink refused: {err}"),
                fix_hint: Some(
                    "Replace symlinked path with a real 0700 dir / 0600 SQLite file".to_owned(),
                ),
            });
            continue;
        }
        match check_not_symlink(&db_path) {
            Ok(Some(_)) => {
                checked_dbs.insert(db_path.clone());
                check_or_fix_sqlite_db(&db_id, owo_home, &db_path, fix, checks);
            }
            Ok(None) => {}
            Err(err) => checks.push(DoctorCheckResult {
                id: db_id,
                status: "failed".to_owned(),
                target: Some(db_path.display().to_string()),
                message: format!("component database check failed: {err}"),
                fix_hint: Some("Replace symlinked DB with a real 0600 SQLite file".to_owned()),
            }),
        }
    }

    for probe in &manifest.doctor_checks {
        let check_id = format!("component.{}.probe.{}", manifest.service_id, probe.id);
        match probe.kind.as_str() {
            "path_exists" => {
                let Some(ref rel) = probe.target_rel else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: None,
                        message: "path_exists probe missing target_rel".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                };
                let (check_root, target) = if is_prefix_relative_probe_target(manifest, rel) {
                    (install_prefix, install_prefix.join(rel))
                } else {
                    (owo_home, base_dir.join(rel))
                };
                if let Err(err) = check_no_symlink_components_under(check_root, &target) {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("target path symlink rejected: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                }
                match check_not_symlink(&target) {
                    Ok(Some(_)) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "ok".to_owned(),
                        target: Some(target.display().to_string()),
                        message: "target path exists".to_owned(),
                        fix_hint: None,
                    }),
                    Ok(None) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: "expected target path does not exist".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("target path rejected: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    }),
                }
            }
            "mode_check" => {
                let Some(ref rel) = probe.target_rel else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: None,
                        message: "mode_check probe missing target_rel".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                };
                let target = base_dir.join(rel);
                check_or_fix_target_mode(
                    &check_id,
                    owo_home,
                    &target,
                    fix,
                    probe.fix_hint.as_deref(),
                    checks,
                );
            }
            "sqlite_header" => {
                let Some(ref rel) = probe.target_rel else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: None,
                        message: "sqlite_header probe missing target_rel".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                };
                let target = base_dir.join(rel);
                if let Err(err) = check_no_symlink_components_under(owo_home, &target) {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("SQLite header path symlink rejected: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                }
                match read_sqlite_header_user_version(&target) {
                    Ok(ver) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "ok".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("valid SQLite 3 header (user_version={ver})"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("SQLite header check failed: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    }),
                }
            }
            "socket_dial" => {
                if socket_path.starts_with(owo_home)
                    && check_no_symlink_components_under(owo_home, socket_path).is_err()
                    || check_not_symlink(socket_path).is_err()
                {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(socket_path.display().to_string()),
                        message: "socket_dial refused symlinked socket path".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                }
                let status = if is_socket_actively_listening(socket_path) {
                    "ok"
                } else {
                    "warn"
                };
                checks.push(DoctorCheckResult {
                    id: check_id,
                    status: status.to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: if status == "ok" {
                        "owod.sock reachable".to_owned()
                    } else {
                        "owod.sock offline".to_owned()
                    },
                    fix_hint: probe.fix_hint.clone(),
                });
            }
            _ => {
                checks.push(DoctorCheckResult {
                    id: check_id,
                    status: "warn".to_owned(),
                    target: manifest.doctor_bin_rel.clone(),
                    message: "external command doctor probe skipped in offline mode".to_owned(),
                    fix_hint: probe.fix_hint.clone(),
                });
            }
        }
    }
}

fn check_or_fix_target_mode(
    id: &str,
    owo_home: &Path,
    target: &Path,
    fix: bool,
    fix_hint: Option<&str>,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = check_no_symlink_components_under(owo_home, target) {
        checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("symlink refused: {err}"),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        });
        return;
    }

    match check_not_symlink(target) {
        Err(err) => checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("symlink refused: {err}"),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        }),
        Ok(None) => checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "warn".to_owned(),
            target: Some(target.display().to_string()),
            message: "target path does not exist yet".to_owned(),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        }),
        Ok(Some(meta)) => {
            let expected = if meta.is_dir() { 0o700 } else { 0o600 };
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!(
                        "path owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering and fix ownership/permissions manually (not auto-fixed by `owo doctor --fix`)",
                        target.display()
                    )),
                });
            } else if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!(
                        "refusing group/world-writable path (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, then remove it or run `chmod {expected:04o} '{}'` manually (not auto-fixed by `owo doctor --fix`)",
                        target.display(),
                        target.display()
                    )),
                });
            } else if mode == expected {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "ok".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!("permissions are {expected:04o}"),
                    fix_hint: None,
                });
            } else if fix {
                let res = if meta.is_dir() {
                    ensure_dir_0700(target)
                } else {
                    harden_regular_file_0600(target)
                };
                match res {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("tightened permissions from {mode:04o} to {expected:04o}"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("failed to tighten permissions: {err}"),
                        fix_hint: Some(format!(
                            "Inspect '{}' for tampering, then run `chmod {expected:04o} '{}'` manually",
                            target.display(),
                            target.display()
                        )),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!("permissions are {mode:04o}, expected {expected:04o}"),
                    fix_hint: fix_hint
                        .map(ToOwned::to_owned)
                        .or_else(|| Some("Run `owo doctor --fix`".to_owned())),
                });
            }
        }
    }
}

fn check_or_fix_sqlite_db(
    id: &str,
    owo_home: &Path,
    db_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    check_or_fix_target_mode(&format!("{id}.mode"), owo_home, db_path, fix, None, checks);
    if check_no_symlink_components_under(owo_home, db_path).is_err() {
        return;
    }
    match read_sqlite_header_user_version(db_path) {
        Ok(ver) => checks.push(DoctorCheckResult {
            id: format!("{id}.header"),
            status: "ok".to_owned(),
            target: Some(db_path.display().to_string()),
            message: format!("valid SQLite 3 header (user_version={ver})"),
            fix_hint: None,
        }),
        Err(err) => checks.push(DoctorCheckResult {
            id: format!("{id}.header"),
            status: "failed".to_owned(),
            target: Some(db_path.display().to_string()),
            message: format!("invalid SQLite header: {err}"),
            fix_hint: Some(
                "Restore from backup (`owo restore`) or run offline `owo rollback`".to_owned(),
            ),
        }),
    }
}

fn read_backup_manifest(manifest_path: &Path) -> Result<Vec<BackupDbRecord>, RpcError> {
    let obj = read_json_object_bounded(manifest_path, MAX_MANIFEST_BYTES, "backup manifest")?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(RpcError::Protocol(
            "unsupported backup-manifest.json schema_version (expected 1)".to_owned(),
        ));
    }
    let Some(items) = obj.get("databases").and_then(Value::as_array) else {
        return Err(RpcError::Protocol(
            "backup-manifest.json missing 'databases' array".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(rec) = item.as_object() else {
            return Err(RpcError::Protocol(
                "backup-manifest.json database entry must be an object".to_owned(),
            ));
        };
        let service_id = req_str(rec, "service_id")?;
        if service_id != "global" && !is_valid_service_id(service_id) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid service_id '{service_id}' in backup manifest"
            )));
        }
        let name = validate_safe_filename(req_str(rec, "name")?, "backup name")?.to_owned();
        let rel_path = req_str(rec, "rel_path")?.to_owned();
        let _ = validate_safe_rel_path(&rel_path, "backup rel_path")?;
        let archive_rel_path = req_str(rec, "archive_rel_path")?.to_owned();
        let _ = validate_safe_rel_path_max(
            &archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "backup archive_rel_path",
        )?;
        let user_version_u64 =
            rec.get("user_version")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    RpcError::Protocol("backup entry missing integer 'user_version'".to_owned())
                })?;
        let user_version = u32::try_from(user_version_u64).map_err(|_| {
            RpcError::Protocol(format!(
                "backup user_version {user_version_u64} exceeds u32"
            ))
        })?;
        let size_bytes = rec.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
        out.push(BackupDbRecord {
            service_id: service_id.to_owned(),
            name,
            rel_path,
            archive_rel_path,
            user_version,
            size_bytes,
        });
    }
    Ok(out)
}

fn req_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str, RpcError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::Protocol(format!("backup entry missing string '{field}'")))
}

fn backup_records_to_json(records: &[BackupDbRecord]) -> Vec<Value> {
    records
        .iter()
        .map(|rec| {
            json!({
                "service_id": rec.service_id,
                "name": rec.name,
                "rel_path": rec.rel_path,
                "archive_rel_path": rec.archive_rel_path,
                "user_version": rec.user_version,
                "size_bytes": rec.size_bytes,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(tag: &str) -> Result<Self, io::Error> {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "owo-cli-doctor-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn supervised_health() -> Map<String, Value> {
        let health = json!({
            "supervised": [
                { "service_id": "auth", "status": "degraded", "recent_launches": 5 },
                { "service_id": "ptyd", "status": "missing", "recent_launches": 0 },
                { "service_id": "mux", "status": "running", "recent_launches": 1 },
                { "service_id": "stats", "status": "stopped", "recent_launches": 0 }
            ]
        });
        health.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn supervision_checks_report_degraded_and_missing_without_restarting() {
        let mut started = Vec::new();
        let checks = supervision_checks(&supervised_health(), false, |id| {
            started.push(id.to_owned());
            Ok(())
        });
        let got: Vec<(&str, &str)> = checks
            .iter()
            .map(|c| (c.id.as_str(), c.status.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("component.auth.supervision", "failed"),
                ("component.ptyd.supervision", "warn")
            ]
        );
        assert!(
            started.is_empty(),
            "doctor without --fix must not start anything"
        );
    }

    #[test]
    fn supervision_checks_fix_restarts_degraded_and_missing_only() {
        let mut started = Vec::new();
        let checks = supervision_checks(&supervised_health(), true, |id| {
            started.push(id.to_owned());
            if id == "ptyd" {
                Err("cold_start_failed".to_owned())
            } else {
                Ok(())
            }
        });
        assert_eq!(started, ["auth", "ptyd"]);
        let statuses: Vec<&str> = checks.iter().map(|c| c.status.as_str()).collect();
        assert_eq!(statuses, ["fixed", "failed"]);
        assert!(checks[1].message.contains("cold_start_failed"));
    }

    #[test]
    fn supervision_checks_tolerate_old_owod_without_supervised_field() {
        let checks = supervision_checks(&Map::new(), true, |_| Err("unreachable".to_owned()));
        assert!(checks.is_empty());
    }

    #[test]
    fn system_applications_bundle_predicate_matches_only_system_applications() {
        assert!(is_system_applications_bundle(Path::new(
            "/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/home/dev/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/tmp/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/Sub/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/.."
        )));
    }

    #[test]
    fn trusted_bundle_owner_and_mode_allows_root_0755_only_under_system_applications() {
        let user_uid = 501;

        assert!(is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(0, 0o644, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o755, user_uid, true
        ));

        // Reject group/world writable 0775 / 0757 / 0664 even when owned by root.
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o775, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o757, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o664, user_uid, true));

        // Reject non-root foreign UID even under /Applications.
        assert!(!is_trusted_bundle_owner_and_mode(
            999, 0o755, user_uid, true
        ));

        // Preserve strict same-UID on ~/Applications and $OWO_HOME.
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, false));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o644, user_uid, false));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o755, user_uid, false
        ));
    }

    #[test]
    fn verify_bundle_chain_rejects_group_writable_symlink_and_foreign_uid(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("bundle-chain")?;
        let app = tmp.0.join("OwO Mux.app");
        let contents = app.join("Contents");
        let resources = contents.join("Resources");
        fs::create_dir_all(&resources)?;
        for dir in [&app, &contents, &resources] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        let uid = owo_ctl::transport::current_euid();

        assert!(verify_bundle_chain(&app, uid).is_ok());

        // Foreign UID rejected for non-/Applications bundles.
        let foreign_uid = uid.wrapping_add(1);
        assert!(matches!(
            verify_bundle_chain(&app, foreign_uid),
            Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions { .. }))
        ));

        // Group-writable 0775 rejected.
        fs::set_permissions(&contents, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            verify_bundle_chain(&app, uid),
            Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions { .. }))
        ));
        fs::set_permissions(&contents, fs::Permissions::from_mode(0o755))?;

        // Symlink inside bundle chain rejected.
        let target_res = tmp.0.join("target-res");
        fs::create_dir_all(&target_res)?;
        fs::remove_dir(&resources)?;
        symlink(&target_res, &resources)?;
        assert!(matches!(
            verify_bundle_chain(&app, uid),
            Err(RpcError::Ctl(owo_ctl::CtlError::SymlinkRefused(_)))
        ));

        Ok(())
    }

    #[test]
    fn bundle_doctor_probe_resolves_contents_macos_against_app_bundle_root(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("bundle-probe")?;
        let owo_home = tmp.0.join("owo-home");
        fs::create_dir_all(&owo_home)?;
        let app = tmp.0.join("OwO Mux.app");
        let macos = app.join("Contents").join("MacOS");
        let resources = app.join("Contents").join("Resources");
        fs::create_dir_all(&macos)?;
        fs::create_dir_all(&resources)?;
        let bin = macos.join("owo-mux");
        fs::write(&bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;

        let manifest_path = resources.join("owo-component.json");
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&json!({
                "schema_version": 2,
                "service_id": "mux",
                "version": "2.0.0",
                "executable_rel": "Contents/MacOS/owo-mux",
                "bundle_name": "OwO Mux.app",
                "launch": {
                    "bin_rel": "Contents/MacOS/owo-mux",
                    "bundle_name": "OwO Mux.app",
                    "label": "dev.owo.mux",
                    "on_demand": true
                },
                "doctor": {
                    "supports_fix": false,
                    "checks": [{
                        "id": "mux-bin",
                        "kind": "path_exists",
                        "target_rel": "Contents/MacOS/owo-mux",
                        "fix_hint": "Reinstall OwO Mux.app"
                    }]
                }
            }))?,
        )?;
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644))?;

        let uid = owo_ctl::transport::current_euid();
        let manifest = load_component_manifest(&manifest_path, &app, Some(app.clone()), uid)?;
        let mut checked_dbs = BTreeSet::new();
        let mut checks = Vec::new();
        run_component_checks(
            &owo_home,
            &manifest.owning_root,
            &owo_home.join("global/run/owod.sock"),
            &manifest,
            false,
            &mut checked_dbs,
            &mut checks,
        );
        let probe = checks
            .iter()
            .find(|c| c.id == "component.mux.probe.mux-bin")
            .ok_or("missing mux-bin probe")?;
        assert_eq!(probe.status, "ok", "unexpected probe result: {probe:?}");
        assert_eq!(
            probe.target.as_deref(),
            Some(bin.to_string_lossy().as_ref())
        );

        Ok(())
    }
}
