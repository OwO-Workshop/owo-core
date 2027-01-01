//! `TabBacking` type-level delete/chmod firewall, `ValidatedRepoPath` (`RULE-036` secret-path
//! denylist + `TccScopeGate` + `O_NOFOLLOW` bounded reads), and managed-only mirror filesystem
//! helpers.
//!
//! Security boundary:
//! - Every mutating mirror helper (`write_managed_mirror`, `unlink_managed_mirror`,
//!   `chmod_managed_mirror_0600`, `rename_managed_mirror`) accepts ONLY `&ManagedSlug`, never
//!   [`TabBacking`] or [`ValidatedRepoPath`]. Passing a `LinkedRepo` path is a compile error.
//! - Managed mirror helpers verify both `<workbooks_root>` and `<workbooks_root>/<wb_id>` are
//!   non-symlink directories before touching any mirror file.
//! - External repo files are opened strictly with `O_NOFOLLOW | O_NONBLOCK`, bounded to
//!   [`MAX_TAB_BYTES`] and [`MAX_TAB_LINES`], and rejected if any ancestor inside `repo_root` is
//!   a symlink or if the path matches `RULE-036` secret locations or a paused `TccScopeGate`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use owo_ctl::sqlite_fs::{
    O_NOFOLLOW, TempPathGuard, check_not_symlink, ensure_dir_0700, fsync_dir,
    harden_regular_file_0600, open_regular_nofollow, unique_tmp_path, write_atomic_0600,
};
use owo_ctl::{TccGateDecision, TccScopeGate, UmaskGuard};

use crate::core::limits::{LimitError, MAX_TAB_BYTES, validate_tab_source};
use crate::store::{StoreError, map_ctl_store_err};

/// Secret directory/file component names blocked by `RULE-036` (case-insensitive for APFS).
const SECRET_PATH_COMPONENTS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".pypirc",
];

fn validate_slug_like(raw: &str) -> Result<(), StoreError> {
    if raw.is_empty() || raw.len() > 64 {
        return Err(StoreError::InvalidIdentifier);
    }
    let bytes = raw.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(StoreError::InvalidIdentifier);
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(StoreError::InvalidIdentifier);
    }
    Ok(())
}

/// Validated workbook identifier (`[a-z0-9][a-z0-9_-]{0,63}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkbookId(String);

impl WorkbookId {
    /// Parses and validates a workbook identifier slug.
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// Returns the validated workbook identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated tab identifier (`[a-z0-9][a-z0-9_-]{0,63}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(String);

impl TabId {
    /// Parses and validates a tab identifier slug.
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// Returns the validated tab identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated managed tab mirror filename slug (`<slug>.mmd`).
///
/// Destructive and mode-mutating mirror filesystem helpers accept ONLY `&ManagedSlug` (never
/// [`TabBacking`] or [`ValidatedRepoPath`]) so linked user repo files cannot be unlinked,
/// renamed, or chmod'd by `owo-calcd`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManagedSlug(String);

impl ManagedSlug {
    /// Parses and validates a managed mirror filename slug.
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        validate_slug_like(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// Returns the validated slug string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

fn strip_macos_volume_prefixes(parts: &[String]) -> &[String] {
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

fn starts_with_components_ci(path_parts: &[String], prefix_parts: &[String]) -> bool {
    !prefix_parts.is_empty()
        && path_parts.len() >= prefix_parts.len()
        && path_parts[..prefix_parts.len()]
            .iter()
            .zip(prefix_parts.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn is_env_secret_component(lower: &str) -> bool {
    lower == ".env"
        || lower == ".envrc"
        || lower.starts_with(".env.")
        || lower.starts_with(".env_")
        || lower.starts_with(".env-")
        || lower.ends_with(".env")
        || lower.contains(".env.")
}

/// Checks whether `path` targets a `RULE-036` secret, keychain, system, `calc.db`, or `$OWO_HOME`
/// location.
///
/// Pure lexical check (zero filesystem I/O) failing closed on relative paths, NUL bytes, or `..`
/// components before any file is opened.
#[must_use]
pub fn is_denied_secret_or_system_path(
    path: &Path,
    home_override: Option<&Path>,
    owo_home_override: Option<&Path>,
) -> bool {
    if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
        return true;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return true;
    }

    let raw_parts = normalized_components(path);
    if raw_parts.is_empty() {
        return true;
    }

    // Refuse raw `System` OS root unless it is the macOS `System` / `Volumes` / `Data` firmlink prefix.
    if raw_parts[0].eq_ignore_ascii_case("System") {
        let is_data_vol = raw_parts.len() >= 3
            && raw_parts[1].eq_ignore_ascii_case("Volumes")
            && raw_parts[2].eq_ignore_ascii_case("Data");
        if !is_data_vol {
            return true;
        }
    }

    let effective = strip_macos_volume_prefixes(&raw_parts);
    if effective.is_empty() {
        return true;
    }

    // Block OS system configuration and system roots (`/etc`, `/private/etc`, `/System`).
    if effective[0].eq_ignore_ascii_case("etc") || effective[0].eq_ignore_ascii_case("System") {
        return true;
    }

    // Block secret directories, `.env*` files/dirs, `*keychain*`, `.owo`, and `calc.db*`.
    for comp in effective {
        let lower = comp.to_ascii_lowercase();
        if SECRET_PATH_COMPONENTS.contains(&lower.as_str())
            || is_env_secret_component(&lower)
            || lower.contains("keychain")
            || lower == ".owo"
            || lower == "calc.db"
            || lower.starts_with("calc.db-")
            || lower.starts_with("calc.db.")
        {
            return true;
        }
    }

    // Block explicit `$OWO_HOME` subtrees so managed state/credentials can never be linked.
    if let Some(owo_home) = owo_home_override {
        let owo_raw = normalized_components(owo_home);
        let owo_eff = strip_macos_volume_prefixes(&owo_raw);
        if starts_with_components_ci(effective, owo_eff) {
            return true;
        }
    }

    // Block `$HOME/.config/{gh,gcloud}` cloud/git CLI credential stores.
    if let Some(home) = home_override {
        let home_raw = normalized_components(home);
        let home_eff = strip_macos_volume_prefixes(&home_raw);
        if starts_with_components_ci(effective, home_eff) && effective.len() > home_eff.len() + 1 {
            let child = effective[home_eff.len()].to_ascii_lowercase();
            let grandchild = effective[home_eff.len() + 1].to_ascii_lowercase();
            if child == ".config" && matches!(grandchild.as_str(), "gh" | "gcloud") {
                return true;
            }
        }
    }

    false
}

/// Validated external git-repository `.mmd` / `.math.md` path (`LinkedRepo` backing).
///
/// Never accepted by any managed mirror unlink/chmod/rename helper.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidatedRepoPath(PathBuf);

impl ValidatedRepoPath {
    /// Lexically validates an external `.mmd` / `.math.md` path against traversal, extension, and
    /// `RULE-036` secret-path denylist using process `$HOME` and `$OWO_HOME`.
    pub fn parse(path: &Path) -> Result<Self, StoreError> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let owo_home = std::env::var_os("OWO_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::parse_with_home(path, home.as_deref(), owo_home.as_deref())
    }

    /// Lexically validates an external `.mmd` / `.math.md` path with explicit `home` and
    /// `owo_home` overrides (hermetic testing without environment mutation).
    pub fn parse_with_home(
        path: &Path,
        home_override: Option<&Path>,
        owo_home_override: Option<&Path>,
    ) -> Result<Self, StoreError> {
        let raw_bytes = path.as_os_str().as_bytes();
        if raw_bytes.contains(&0) {
            return Err(StoreError::InvalidPath("linked repo path contains NUL byte"));
        }
        if !path.is_absolute() {
            return Err(StoreError::InvalidPath("linked repo path must be absolute"));
        }
        if raw_bytes.ends_with(b"/") {
            return Err(StoreError::InvalidPath(
                "linked repo path must not end with '/'",
            ));
        }
        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(StoreError::InvalidPath(
                    "linked repo path must not contain '..'",
                ));
            }
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(StoreError::InvalidPath(
                "linked repo path missing valid UTF-8 filename",
            ));
        };
        if !(file_name.ends_with(".mmd") || file_name.ends_with(".math.md")) {
            return Err(StoreError::InvalidPath(
                "linked repo path must end with .mmd or .math.md",
            ));
        }
        if is_denied_secret_or_system_path(path, home_override, owo_home_override) {
            return Err(StoreError::InvalidPath(
                "linked repo path refused by RULE-036 secret/system denylist",
            ));
        }
        Ok(Self(path.to_path_buf()))
    }

    /// Validates `path` inside `repo_root` against `RULE-036`, `TccScopeGate`, symlink escapes
    /// (every component beneath `repo_root` plus `O_NOFOLLOW` on target), and reads bounded UTF-8
    /// source enforcing [`MAX_TAB_BYTES`] and [`MAX_TAB_LINES`].
    ///
    /// Re-verifies component non-symlink invariants and `(dev, ino)` identity after opening the
    /// `O_NOFOLLOW` file descriptor so an intermediate-directory symlink swap between validation
    /// and `open(2)` fails closed.
    pub fn validate_and_read_in_repo(
        path: &Path,
        repo_root: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<(Self, String), StoreError> {
        let (validated, canonical_target, expected_inode) =
            Self::validate_existing_in_repo_detail(path, repo_root, tcc_gate)?;
        let file = match open_regular_nofollow(&canonical_target) {
            Ok(f) => f,
            Err(owo_ctl::CtlError::SymlinkRefused(p)) => return Err(StoreError::SymlinkRefused(p)),
            Err(owo_ctl::CtlError::Io { ref source, .. }) => {
                return Err(map_tcc_or_io_err(&canonical_target, source, tcc_gate));
            }
            Err(other) => return Err(map_ctl_store_err(other)),
        };

        // Post-open verification closes intermediate-directory symlink swap races without `unsafe`.
        let fd_meta = file
            .metadata()
            .map_err(|err| map_tcc_or_io_err(&canonical_target, &err, tcc_gate))?;
        let (_, _, post_inode) =
            Self::validate_existing_in_repo_detail(path, repo_root, tcc_gate)?;
        let fd_inode = (fd_meta.dev(), fd_meta.ino());
        if fd_inode != expected_inode || fd_inode != post_inode {
            return Err(StoreError::InvalidPath(
                "linked repo path changed concurrently during open",
            ));
        }

        let mut buf = Vec::new();
        let cap = (MAX_TAB_BYTES as u64).saturating_add(1);
        (&file)
            .take(cap)
            .read_to_end(&mut buf)
            .map_err(|err| map_tcc_or_io_err(&canonical_target, &err, tcc_gate))?;
        if buf.len() > MAX_TAB_BYTES {
            return Err(StoreError::Limit(LimitError::PayloadTooLarge {
                bytes: buf.len(),
                max_bytes: MAX_TAB_BYTES,
            }));
        }
        let text = String::from_utf8(buf)
            .map_err(|_| StoreError::InvalidPath("linked repo file is not valid UTF-8"))?;
        let _ = validate_tab_source(&text)?;
        tcc_gate.observe_success(&canonical_target);
        Ok((validated, text))
    }

    /// Validates `path` exists as a non-symlink regular file confined to `repo_root` and permitted
    /// by `tcc_gate` and `RULE-036` (zero content read).
    pub fn validate_existing_in_repo(
        path: &Path,
        repo_root: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<Self, StoreError> {
        let (validated, _, _) = Self::validate_existing_in_repo_detail(path, repo_root, tcc_gate)?;
        Ok(validated)
    }

    fn validate_existing_in_repo_detail(
        path: &Path,
        repo_root: &Path,
        tcc_gate: &mut TccScopeGate,
    ) -> Result<(Self, PathBuf, (u64, u64)), StoreError> {
        let validated = Self::parse(path)?;

        // Gate BOTH `path` and `repo_root` on macOS TCC protected folders BEFORE touching the
        // filesystem so unauthorized background reads never trigger OS TCC prompts or EPERM storms.
        if let TccGateDecision::Paused { .. } = tcc_gate.gate_path(path) {
            return Err(StoreError::InvalidPath(
                "linked repo path blocked by TccScopeGate",
            ));
        }
        if !repo_root.is_absolute() {
            return Err(StoreError::InvalidPath("repo root must be absolute"));
        }
        let clean_root = owo_ctl::strip_trailing_slashes(repo_root);
        if let TccGateDecision::Paused { .. } = tcc_gate.gate_path(&clean_root) {
            return Err(StoreError::InvalidPath(
                "linked repo root blocked by TccScopeGate",
            ));
        }

        let root_meta = fs::symlink_metadata(&clean_root)
            .map_err(|err| map_tcc_or_io_err(&clean_root, &err, tcc_gate))?;
        if root_meta.file_type().is_symlink() {
            return Err(StoreError::SymlinkRefused(clean_root));
        }
        if !root_meta.is_dir() {
            return Err(StoreError::InvalidPath("repo root is not a directory"));
        }

        let canonical_root = fs::canonicalize(&clean_root)
            .map_err(|err| map_tcc_or_io_err(&clean_root, &err, tcc_gate))?;
        let rel = if let Ok(r) = path.strip_prefix(&clean_root) {
            r.to_path_buf()
        } else if let Ok(r) = path.strip_prefix(&canonical_root) {
            r.to_path_buf()
        } else {
            return Err(StoreError::InvalidPath(
                "linked repo path escapes repository root",
            ));
        };

        let mut cursor = clean_root.clone();
        let mut last_meta: Option<fs::Metadata> = None;
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    cursor.push(seg);
                    let meta = fs::symlink_metadata(&cursor)
                        .map_err(|err| map_tcc_or_io_err(&cursor, &err, tcc_gate))?;
                    if meta.file_type().is_symlink() {
                        return Err(StoreError::SymlinkRefused(cursor));
                    }
                    last_meta = Some(meta);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(StoreError::InvalidPath(
                        "linked repo path contains disallowed component",
                    ));
                }
            }
        }

        let Some(leaf_meta) = last_meta else {
            return Err(StoreError::InvalidPath(
                "linked repo path must be a file beneath repository root",
            ));
        };
        if !leaf_meta.is_file() {
            return Err(StoreError::InvalidPath(
                "linked repo path is not a regular file",
            ));
        }

        // Re-check canonicalized path against repo root containment, RULE-036, and TccScopeGate.
        let canonical_target = fs::canonicalize(&cursor)
            .map_err(|err| map_tcc_or_io_err(&cursor, &err, tcc_gate))?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err(StoreError::InvalidPath(
                "canonicalized linked repo path escapes repository root",
            ));
        }
        let _ = Self::parse(&canonical_target)?;
        if let TccGateDecision::Paused { .. } = tcc_gate.gate_path(&canonical_target) {
            return Err(StoreError::InvalidPath(
                "canonicalized linked repo path blocked by TccScopeGate",
            ));
        }

        Ok((validated, canonical_target, (leaf_meta.dev(), leaf_meta.ino())))
    }

    /// Returns the validated external path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

pub(crate) fn map_tcc_or_io_err(
    path: &Path,
    err: &std::io::Error,
    tcc_gate: &mut TccScopeGate,
) -> StoreError {
    if tcc_gate.observe_io_error(path, err).is_some() {
        return StoreError::InvalidPath("linked repo access latched by TccScopeGate on EPERM");
    }
    StoreError::Backend(format!("I/O error on '{}': {err}", path.display()))
}

/// Type-level delete/chmod firewall distinguishing managed mirrors from linked repo files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabBacking {
    /// Managed mirror under `~/.owo/products/calc/workbooks/<wb_id>/<slug>.mmd`.
    Managed(ManagedSlug),
    /// External git-repository `.mmd` / `.math.md` file (disk canonical, never unlinked/chmod'd).
    LinkedRepo(ValidatedRepoPath),
}

/// Computes the canonical managed mirror path `<workbooks_root>/<wb_id>/<slug>.mmd`.
#[must_use]
pub fn managed_mirror_path(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> PathBuf {
    workbooks_root
        .join(wb_id.as_str())
        .join(format!("{}.mmd", slug.as_str()))
}

/// Verifies `<workbooks_root>` and `<workbooks_root>/<wb_id>` are NOT symlinks (and are
/// directories when present) before any managed mirror read/write/chmod/unlink/rename.
pub(crate) fn verify_managed_parents_no_symlink(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
) -> Result<PathBuf, StoreError> {
    let clean_root = owo_ctl::strip_trailing_slashes(workbooks_root);
    if let Some(root_meta) = check_not_symlink(&clean_root).map_err(map_ctl_store_err)? {
        if !root_meta.is_dir() {
            return Err(StoreError::InvalidPath("workbooks root is not a directory"));
        }
    }
    let wb_dir = clean_root.join(wb_id.as_str());
    if let Some(wb_meta) = check_not_symlink(&wb_dir).map_err(map_ctl_store_err)? {
        if !wb_meta.is_dir() {
            return Err(StoreError::InvalidPath("workbook mirror path is not a directory"));
        }
    }
    Ok(wb_dir)
}

/// Staged `0600` `O_NOFOLLOW` managed mirror ready to atomically rename after SQLite commits.
pub(crate) struct StagedManagedMirror {
    tmp: TempPathGuard,
    dest: PathBuf,
    wb_dir: PathBuf,
}

impl StagedManagedMirror {
    /// Atomically renames the fsynced temp file onto the destination mirror and fsyncs the parent.
    pub(crate) fn commit(mut self) -> Result<PathBuf, StoreError> {
        let _ = check_not_symlink(&self.dest).map_err(map_ctl_store_err)?;
        fs::rename(self.tmp.path(), &self.dest).map_err(|err| {
            StoreError::Backend(format!(
                "rename staged mirror '{}' -> '{}': {err}",
                self.tmp.path().display(),
                self.dest.display()
            ))
        })?;
        self.tmp.disarm();
        fsync_dir(&self.wb_dir).map_err(map_ctl_store_err)?;
        Ok(self.dest)
    }
}

/// Preflights `0700` non-symlink parent directories, verifies the target mirror is not a symlink or
/// directory, and stages + `fullfsync`s `bytes` into a `0600` `O_NOFOLLOW` temp file BEFORE
/// SQLite commits.
pub(crate) fn stage_managed_mirror_0600(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
    bytes: &[u8],
) -> Result<StagedManagedMirror, StoreError> {
    let clean_root = owo_ctl::strip_trailing_slashes(workbooks_root);
    ensure_dir_0700(&clean_root).map_err(map_ctl_store_err)?;
    let wb_dir = clean_root.join(wb_id.as_str());
    ensure_dir_0700(&wb_dir).map_err(map_ctl_store_err)?;
    let dest = managed_mirror_path(&clean_root, wb_id, slug);
    if let Some(meta) = check_not_symlink(&dest).map_err(map_ctl_store_err)? {
        if meta.is_dir() {
            return Err(StoreError::InvalidPath(
                "refusing to overwrite directory with a managed mirror",
            ));
        }
    }

    let tmp = TempPathGuard::file(unique_tmp_path(&dest, "mmd"));
    {
        let mut writer = {
            let _umask = UmaskGuard::restrict_077().map_err(map_ctl_store_err)?;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(O_NOFOLLOW)
                .open(tmp.path())
                .map_err(|err| {
                    StoreError::Backend(format!("create '{}': {err}", tmp.path().display()))
                })?
        };
        writer
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                StoreError::Backend(format!("chmod 0600 '{}': {err}", tmp.path().display()))
            })?;
        writer.write_all(bytes).map_err(|err| {
            StoreError::Backend(format!("write '{}': {err}", tmp.path().display()))
        })?;
        writer.sync_all().map_err(|err| {
            StoreError::Backend(format!("fsync '{}': {err}", tmp.path().display()))
        })?;
    }

    Ok(StagedManagedMirror { tmp, dest, wb_dir })
}

/// Atomically writes a managed `.mmd` mirror at `0600` (`O_NOFOLLOW`, `0700` parent, `fsync`).
///
/// Accepts ONLY [`ManagedSlug`] — passing a [`TabBacking::LinkedRepo`] path is a compile error:
///
/// ```compile_fail,E0308
/// use std::path::Path;
/// use owo_calcd::store::{ValidatedRepoPath, WorkbookId, write_managed_mirror};
///
/// fn _forbidden(wb: &WorkbookId, linked: &ValidatedRepoPath) {
///     let _ = write_managed_mirror(Path::new("/tmp"), wb, linked, b"x = 1\n");
/// }
/// ```
pub fn write_managed_mirror(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
    bytes: &[u8],
) -> Result<PathBuf, StoreError> {
    let clean_root = owo_ctl::strip_trailing_slashes(workbooks_root);
    ensure_dir_0700(&clean_root).map_err(map_ctl_store_err)?;
    let wb_dir = clean_root.join(wb_id.as_str());
    ensure_dir_0700(&wb_dir).map_err(map_ctl_store_err)?;
    let dest = managed_mirror_path(&clean_root, wb_id, slug);
    write_atomic_0600(&dest, bytes, "mmd").map_err(map_ctl_store_err)?;
    Ok(dest)
}

/// Unlinks a managed `.mmd` mirror, refusing symlinks on parents or leaf and non-regular files.
///
/// Accepts ONLY [`ManagedSlug`] — passing a [`TabBacking::LinkedRepo`] path is a compile error:
///
/// ```compile_fail,E0308
/// use std::path::Path;
/// use owo_calcd::store::{ValidatedRepoPath, WorkbookId, unlink_managed_mirror};
///
/// fn _forbidden(wb: &WorkbookId, linked: &ValidatedRepoPath) {
///     let _ = unlink_managed_mirror(Path::new("/tmp"), wb, linked);
/// }
/// ```
pub fn unlink_managed_mirror(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> Result<bool, StoreError> {
    let wb_dir = verify_managed_parents_no_symlink(workbooks_root, wb_id)?;
    let dest = wb_dir.join(format!("{}.mmd", slug.as_str()));
    let Some(meta) = check_not_symlink(&dest).map_err(map_ctl_store_err)? else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Err(StoreError::InvalidPath(
            "managed mirror target is not a regular file",
        ));
    }
    fs::remove_file(&dest).map_err(|err| {
        StoreError::Backend(format!("unlink managed mirror '{}': {err}", dest.display()))
    })?;
    fsync_dir(&wb_dir).map_err(map_ctl_store_err)?;
    Ok(true)
}

/// Tightens a managed `.mmd` mirror to `0600` via an `O_NOFOLLOW` descriptor, failing closed on
/// parent/leaf symlinks, foreign UID, special bits (`0o7000`), or group/world-writable (`0o022`).
///
/// Accepts ONLY [`ManagedSlug`] — passing a [`TabBacking::LinkedRepo`] path is a compile error:
///
/// ```compile_fail,E0308
/// use std::path::Path;
/// use owo_calcd::store::{ValidatedRepoPath, WorkbookId, chmod_managed_mirror_0600};
///
/// fn _forbidden(wb: &WorkbookId, linked: &ValidatedRepoPath) {
///     let _ = chmod_managed_mirror_0600(Path::new("/tmp"), wb, linked);
/// }
/// ```
pub fn chmod_managed_mirror_0600(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    slug: &ManagedSlug,
) -> Result<(), StoreError> {
    let wb_dir = verify_managed_parents_no_symlink(workbooks_root, wb_id)?;
    let dest = wb_dir.join(format!("{}.mmd", slug.as_str()));
    harden_regular_file_0600(&dest).map_err(map_ctl_store_err)
}

/// Atomically renames a managed `.mmd` mirror from `from_slug` to `to_slug` within the same
/// workbook directory, refusing symlinks on root, workbook dir, source, or dest and fsyncing.
///
/// Accepts ONLY [`ManagedSlug`] — passing a [`TabBacking::LinkedRepo`] path is a compile error:
///
/// ```compile_fail,E0308
/// use std::path::Path;
/// use owo_calcd::store::{ManagedSlug, ValidatedRepoPath, WorkbookId, rename_managed_mirror};
///
/// fn _forbidden(wb: &WorkbookId, from: &ManagedSlug, linked: &ValidatedRepoPath) {
///     let _ = rename_managed_mirror(Path::new("/tmp"), wb, from, linked);
/// }
/// ```
pub fn rename_managed_mirror(
    workbooks_root: &Path,
    wb_id: &WorkbookId,
    from_slug: &ManagedSlug,
    to_slug: &ManagedSlug,
) -> Result<PathBuf, StoreError> {
    let clean_root = owo_ctl::strip_trailing_slashes(workbooks_root);
    ensure_dir_0700(&clean_root).map_err(map_ctl_store_err)?;
    let wb_dir = clean_root.join(wb_id.as_str());
    ensure_dir_0700(&wb_dir).map_err(map_ctl_store_err)?;
    let src = wb_dir.join(format!("{}.mmd", from_slug.as_str()));
    let dst = wb_dir.join(format!("{}.mmd", to_slug.as_str()));
    let Some(src_meta) = check_not_symlink(&src).map_err(map_ctl_store_err)? else {
        return Err(StoreError::InvalidPath("managed mirror source does not exist"));
    };
    if !src_meta.is_file() {
        return Err(StoreError::InvalidPath(
            "managed mirror source is not a regular file",
        ));
    }
    if let Some(dst_meta) = check_not_symlink(&dst).map_err(map_ctl_store_err)? {
        if dst_meta.is_dir() {
            return Err(StoreError::InvalidPath(
                "refusing to rename managed mirror over a directory",
            ));
        }
    }
    fs::rename(&src, &dst).map_err(|err| {
        StoreError::Backend(format!(
            "rename managed mirror '{}' -> '{}': {err}",
            src.display(),
            dst.display()
        ))
    })?;
    fsync_dir(&wb_dir).map_err(map_ctl_store_err)?;
    Ok(dst)
}
