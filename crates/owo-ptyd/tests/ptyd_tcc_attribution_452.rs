//! Regression & integration tests for OwO-Workshop/owo-core#452:
//! - Nested signed-helper `OwO Mux.app/Contents/Helpers/OwO Pty.app` packaging and bound
//!   `Info.plist` (`dev.owo.ptyd`, `LSUIElement`, Files & Folders + AppleEvents descriptions).
//! - `detect_tcc_attribution` stable bundle vs bare/versioned/symlinked fail-closed behavior.
//! - Canonical `releases/current/bin/owo` PATH injection for child PTYs spawned by bundled `owo-ptyd`.
//! - `owo-authd` (`auth.perm_audit` / `auth.perm_guide`) integration against packaged `OwO Pty.app`.
//! - `service.register` wire frame budget (`< 8,192 B`).

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use owo_authd::{
    evaluate_dr_stability, AuthConfig, AuthError, AuthService, AuthStore, BundleAuditEntry,
    BundleAuditor, BundleSigningInspection, MemoryKeychainBackend, PermAuditRequest,
    PermGuideRequest, TccStatus,
};
use owo_ctl::{Envelope, RegisterParams, MAX_FRAME_BYTES};
use owo_ptyd::{
    build_ability_manifest, detect_tcc_attribution, LivePtySession, PtySpawnConfig,
    TccAttributionMode, PTY_HELPER_BUNDLE_ID, SERVICE_ID,
};
use serde_json::{Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = std::env::temp_dir().join(format!("op452-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "could not resolve repo root".into())
}

fn package_mux_with_ptyd_helper(out_dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = repo_root()?;
    let script = root.join("scripts/package-mux-app.sh");
    // Use the real compiled `owo-ptyd` binary so `otool -L` and `Security.framework` inspect a
    // real Mach-O executable on macOS.
    let ptyd_bin = PathBuf::from(env!("CARGO_BIN_EXE_owo-ptyd"));
    let out = Command::new("bash")
        .arg(&script)
        .arg("--out")
        .arg(out_dir)
        .arg("--ptyd-binary")
        .arg(&ptyd_bin)
        .arg("--no-sign")
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "package-mux-app.sh failed ({}):\nstdout={}\nstderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out_dir.join("OwO Mux.app/Contents/Helpers/OwO Pty.app"))
}

struct StableTeamDrAuditor {
    team_id: String,
}

impl BundleAuditor for StableTeamDrAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError> {
        let inspection = BundleSigningInspection {
            bundle_id: PTY_HELPER_BUNDLE_ID.to_owned(),
            signature_valid: true,
            validity_status: 0,
            is_adhoc: false,
            signing_identifier: Some(PTY_HELPER_BUNDLE_ID.to_owned()),
            team_identifier: Some(self.team_id.clone()),
            cdhash_bytes: Some(vec![0x11, 0x22, 0x33, 0x44]),
            designated_requirement: Some(format!(
                "identifier \"{PTY_HELPER_BUNDLE_ID}\" and anchor apple generic and certificate leaf[subject.OU] = \"{}\"",
                self.team_id
            )),
        };
        Ok(evaluate_dr_stability(
            bundle_path,
            &inspection,
            expected_team_id,
        ))
    }
}

#[test]
fn detect_tcc_attribution_distinguishes_packaged_bundle_bare_versioned_and_symlinks() -> TestResult
{
    let tmp = ScratchDir::new("tcc-attr")?;
    let apps = tmp.path().join("Applications");
    fs::create_dir_all(&apps)?;

    // 1. Real packaged OwO Mux.app/Contents/Helpers/OwO Pty.app -> Bundle, dev.owo.ptyd, stable.
    let helper_app = package_mux_with_ptyd_helper(&apps)?;
    let helper_exe = helper_app.join("Contents/MacOS/owo-ptyd");
    assert!(helper_exe.is_file());
    let bundled = detect_tcc_attribution(&helper_exe);
    assert_eq!(bundled.mode, TccAttributionMode::Bundle);
    assert_eq!(bundled.bundle_id.as_deref(), Some(PTY_HELPER_BUNDLE_ID));
    assert_eq!(
        bundled.bundle_path.as_deref(),
        Some(helper_app.to_string_lossy().as_ref())
    );
    assert!(bundled.stable_path);

    // 2. Bare unbundled releases/<ts>/libexec/owo-ptyd -> BareExecutable, unstable.
    let bare = tmp
        .path()
        .join("global/releases/20261223T000000Z-0001/libexec/owo-ptyd");
    if let Some(parent) = bare.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&bare, b"#!/bin/sh\nexit 0\n")?;
    let bare_attr = detect_tcc_attribution(&bare);
    assert_eq!(bare_attr.mode, TccAttributionMode::BareExecutable);
    assert_eq!(bare_attr.bundle_id, None);
    assert!(!bare_attr.stable_path);

    // 3. A .app bundle nested inside a versioned `releases/` directory -> stable_path == false.
    let versioned_apps = tmp.path().join("global/releases/rev-1");
    fs::create_dir_all(&versioned_apps)?;
    let versioned_helper = package_mux_with_ptyd_helper(&versioned_apps)?;
    let versioned_attr = detect_tcc_attribution(&versioned_helper.join("Contents/MacOS/owo-ptyd"));
    assert_eq!(versioned_attr.mode, TccAttributionMode::Bundle);
    assert_eq!(
        versioned_attr.bundle_id.as_deref(),
        Some(PTY_HELPER_BUNDLE_ID)
    );
    assert!(!versioned_attr.stable_path);

    // 4. Symlinked Info.plist fails closed to BareExecutable.
    let sym_apps = tmp.path().join("SymlinkApps");
    fs::create_dir_all(&sym_apps)?;
    let sym_helper = package_mux_with_ptyd_helper(&sym_apps)?;
    let decoy_plist = tmp.path().join("decoy.plist");
    fs::copy(sym_helper.join("Contents/Info.plist"), &decoy_plist)?;
    fs::remove_file(sym_helper.join("Contents/Info.plist"))?;
    symlink(&decoy_plist, sym_helper.join("Contents/Info.plist"))?;
    let sym_plist_attr = detect_tcc_attribution(&sym_helper.join("Contents/MacOS/owo-ptyd"));
    assert_eq!(sym_plist_attr.mode, TccAttributionMode::BareExecutable);
    assert!(!sym_plist_attr.stable_path);

    // 5. Symlinked executable inside Contents/MacOS fails closed.
    let sym_exec_apps = tmp.path().join("SymlinkExecApps");
    fs::create_dir_all(&sym_exec_apps)?;
    let sym_exec_helper = package_mux_with_ptyd_helper(&sym_exec_apps)?;
    let sym_exe = sym_exec_helper.join("Contents/MacOS/owo-ptyd");
    fs::remove_file(&sym_exe)?;
    symlink(&bare, &sym_exe)?;
    let sym_exec_attr = detect_tcc_attribution(&sym_exe);
    assert_eq!(sym_exec_attr.mode, TccAttributionMode::BareExecutable);
    assert!(!sym_exec_attr.stable_path);

    // 6. Relative path, traversal, `.app`-only name, nested-dict CFBundleIdentifier spoofing,
    //    and symlinked enclosing `Helpers` dir all fail closed.
    assert_eq!(
        detect_tcc_attribution(Path::new("OwO Pty.app/Contents/MacOS/owo-ptyd")).mode,
        TccAttributionMode::BareExecutable
    );
    assert_eq!(
        detect_tcc_attribution(Path::new("/Applications/../Applications/.app/Contents/MacOS/owo-ptyd")).mode,
        TccAttributionMode::BareExecutable
    );

    let nested_spoof_apps = tmp.path().join("NestedSpoofApps");
    fs::create_dir_all(&nested_spoof_apps)?;
    let nested_helper = package_mux_with_ptyd_helper(&nested_spoof_apps)?;
    fs::write(
        nested_helper.join("Contents/Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>Nested</key>
  <dict>
    <key>CFBundleIdentifier</key>
    <string>dev.owo.ptyd</string>
  </dict>
</dict>
</plist>
"#,
    )?;
    assert_eq!(
        detect_tcc_attribution(&nested_helper.join("Contents/MacOS/owo-ptyd")).mode,
        TccAttributionMode::BareExecutable
    );

    let sym_helpers_root = tmp.path().join("SymHelpersApps/OwO Mux.app/Contents");
    fs::create_dir_all(&sym_helpers_root)?;
    symlink(
        versioned_helper.parent().ok_or("missing Helpers parent")?,
        sym_helpers_root.join("Helpers"),
    )?;
    assert_eq!(
        detect_tcc_attribution(
            &sym_helpers_root.join("Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd")
        )
        .mode,
        TccAttributionMode::BareExecutable
    );

    // 7. Live `owo-ptyd --health` executed from the packaged OwO Pty.app reports Bundle attribution.
    let health_out = Command::new(&helper_exe)
        .args(["--health", "--socket"])
        .arg(tmp.path().join("nonexistent-owod.sock"))
        .output()?;
    assert!(
        health_out.status.success(),
        "bundled owo-ptyd --health failed: {}",
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health_json: Value = serde_json::from_slice(&health_out.stdout)?;
    assert_eq!(health_json["tcc_attribution"]["mode"], "bundle");
    assert_eq!(
        health_json["tcc_attribution"]["bundle_id"],
        PTY_HELPER_BUNDLE_ID
    );
    assert_eq!(health_json["tcc_attribution"]["stable_path"], true);

    Ok(())
}

#[test]
fn authd_perm_audit_and_perm_guide_surface_packaged_ptyd_helper_bundle() -> TestResult {
    let tmp = ScratchDir::new("authd-ptyd")?;
    let apps = tmp.path().join("Applications");
    fs::create_dir_all(&apps)?;
    let helper_app = package_mux_with_ptyd_helper(&apps)?;

    // 1. Live macOS Security.framework audit on the unsigned packaged OwO Pty.app extracts
    //    `dev.owo.ptyd` from the bound Info.plist and flags missing/unstable DR fail-closed.
    let (store, _) = AuthStore::open(&tmp.path().join("auth-live.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let audit = svc.perm_audit(&PermAuditRequest {
        host_id: None,
        bundle_paths: Some(vec![helper_app.to_string_lossy().into_owned()]),
        expected_team_id: None,
    })?;
    assert_eq!(audit.audited_count, 1);
    assert_eq!(audit.bundles.len(), 1);
    assert_eq!(audit.bundles[0].bundle_id, PTY_HELPER_BUNDLE_ID);
    assert!(!audit.bundles[0].dr_stable);

    // 2. With a unified Team ID DR, auth.perm_audit marks dev.owo.ptyd dr_stable == true.
    let (stable_store, _) = AuthStore::open(&tmp.path().join("auth-stable.db"))?;
    let mut stable_svc = AuthService::new(
        stable_store,
        MemoryKeychainBackend::new(),
        AuthConfig::default(),
    );
    stable_svc.set_bundle_auditor(Box::new(StableTeamDrAuditor {
        team_id: "TEAMOWO123".to_owned(),
    }));
    let stable_audit = stable_svc.perm_audit(&PermAuditRequest {
        host_id: None,
        bundle_paths: Some(vec![helper_app.to_string_lossy().into_owned()]),
        expected_team_id: Some("TEAMOWO123".to_owned()),
    })?;
    assert_eq!(stable_audit.stable_count, 1);
    assert_eq!(stable_audit.unstable_count, 0);
    assert_eq!(stable_audit.bundles[0].bundle_id, PTY_HELPER_BUNDLE_ID);
    assert!(stable_audit.bundles[0].dr_stable);
    assert!(stable_audit.bundles[0].dr_fingerprint.starts_with("sha256:"));

    // 3. auth.perm_guide returns verified System Settings deep links for dev.owo.ptyd.
    for (perm, expected_url_suffix, expected_restart) in [
        ("full_disk_access", "Privacy_AllFiles", true),
        ("automation", "Privacy_Automation", false),
        ("code_signing", "Privacy", false),
    ] {
        let guide = stable_svc.perm_guide(&PermGuideRequest {
            host_id: None,
            bundle_id: PTY_HELPER_BUNDLE_ID.to_owned(),
            permission: perm.to_owned(),
        })?;
        assert_eq!(guide.bundle_id, PTY_HELPER_BUNDLE_ID);
        assert_eq!(guide.permission, perm);
        assert!(
            guide.settings_url.starts_with("x-apple.systempreferences:")
                && guide.settings_url.ends_with(expected_url_suffix),
            "unexpected settings_url for {perm}: {}",
            guide.settings_url
        );
        assert_eq!(guide.requires_app_restart, expected_restart);
        assert!(!guide.steps.is_empty());
        if perm == "code_signing" {
            assert_eq!(guide.current_status, TccStatus::Granted);
            assert_eq!(guide.dr_stable, Some(true));
        }
    }

    Ok(())
}

#[test]
fn pty_spawn_prepends_canonical_releases_current_bin_to_child_path() -> TestResult {
    let tmp = ScratchDir::new("pty-path")?;
    let owo_home = tmp.path().join("owo-home");
    let release_rev = owo_home.join("global/releases/20261223T000000Z-0001-abcdef123456");
    let canon_bin = release_rev.join("bin");
    fs::create_dir_all(&canon_bin)?;
    let fake_owo = canon_bin.join("owo");
    fs::write(&fake_owo, b"#!/bin/sh\necho owo-ok\n")?;
    fs::set_permissions(&fake_owo, fs::Permissions::from_mode(0o700))?;
    symlink(
        "20261223T000000Z-0001-abcdef123456",
        owo_home.join("global/releases/current"),
    )?;

    let expected_bin_dir = owo_home.join("global/releases/current/bin");
    let mut session = LivePtySession::spawn(
        "canon-bin-path",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'PATH_OUT=%s\\n' \"$PATH\"".into()],
            env: vec![
                ("OWO_HOME".into(), owo_home.to_string_lossy().into_owned()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            ..Default::default()
        },
    )?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut scrollback = String::new();
    while Instant::now() < deadline {
        scrollback = String::from_utf8_lossy(&session.scrollback_snapshot()?).into_owned();
        if scrollback.contains("PATH_OUT=") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    session.terminate();

    let expected_prefix = format!("PATH_OUT={}:/usr/bin:/bin", expected_bin_dir.display());
    assert!(
        scrollback.contains(&expected_prefix),
        "expected canonical releases/current/bin prepended to PTY PATH ({expected_prefix}), got:\n{scrollback}"
    );

    // Negative security checks: absolute symlink `bin -> /tmp/...`, symlinked `bin/owo`, and
    // group-writable `bin/` must NEVER be prepended to child PTY PATH.
    let attacker_dir = tmp.path().join("attacker-bin");
    fs::create_dir_all(&attacker_dir)?;
    fs::write(attacker_dir.join("owo"), b"#!/bin/sh\necho evil\n")?;
    fs::set_permissions(attacker_dir.join("owo"), fs::Permissions::from_mode(0o700))?;

    let spawn_and_read_path = |home_dir: &Path| -> Result<String, Box<dyn std::error::Error>> {
        let mut sess = LivePtySession::spawn(
            "path-neg",
            &PtySpawnConfig {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "printf 'PATH_OUT=%s\\n' \"$PATH\"".into()],
                env: vec![
                    ("OWO_HOME".into(), home_dir.to_string_lossy().into_owned()),
                    ("PATH".into(), "/usr/bin:/bin".into()),
                ],
                ..Default::default()
            },
        )?;
        let dl = Instant::now() + Duration::from_secs(5);
        let mut out = String::new();
        while Instant::now() < dl {
            out = String::from_utf8_lossy(&sess.scrollback_snapshot()?).into_owned();
            if out.contains("PATH_OUT=") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        sess.terminate();
        Ok(out)
    };

    // (a) Absolute symlink `releases/current/bin -> attacker_dir` rejected.
    let sym_bin_home = tmp.path().join("sym-bin-home");
    let sym_rel = sym_bin_home.join("global/releases/rev-sym");
    fs::create_dir_all(&sym_rel)?;
    symlink(&attacker_dir, sym_rel.join("bin"))?;
    symlink("rev-sym", sym_bin_home.join("global/releases/current"))?;
    let sym_bin_out = spawn_and_read_path(&sym_bin_home)?;
    assert!(
        sym_bin_out.contains("PATH_OUT=/usr/bin:/bin"),
        "absolute symlink releases/current/bin must not be prepended:\n{sym_bin_out}"
    );

    // (b) Group-writable `releases/current/bin` rejected.
    let gw_home = tmp.path().join("gw-bin-home");
    let gw_bin = gw_home.join("global/releases/rev-gw/bin");
    fs::create_dir_all(&gw_bin)?;
    fs::write(gw_bin.join("owo"), b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&gw_bin, fs::Permissions::from_mode(0o775))?;
    symlink("rev-gw", gw_home.join("global/releases/current"))?;
    let gw_out = spawn_and_read_path(&gw_home)?;
    assert!(
        gw_out.contains("PATH_OUT=/usr/bin:/bin"),
        "group-writable releases/current/bin must not be prepended:\n{gw_out}"
    );

    // (c) Symlinked `releases/current/bin/owo` rejected.
    let sym_owo_home = tmp.path().join("sym-owo-home");
    let sym_owo_bin = sym_owo_home.join("global/releases/rev-sowo/bin");
    fs::create_dir_all(&sym_owo_bin)?;
    fs::set_permissions(&sym_owo_bin, fs::Permissions::from_mode(0o700))?;
    symlink(attacker_dir.join("owo"), sym_owo_bin.join("owo"))?;
    symlink("rev-sowo", sym_owo_home.join("global/releases/current"))?;
    let sym_owo_out = spawn_and_read_path(&sym_owo_home)?;
    assert!(
        sym_owo_out.contains("PATH_OUT=/usr/bin:/bin"),
        "symlinked releases/current/bin/owo must not be prepended:\n{sym_owo_out}"
    );

    // (d) Legacy flat `releases/current/owo` still works when `bin/` is absent.
    let flat_home = tmp.path().join("flat-owo-home");
    let flat_rel = flat_home.join("global/releases/rev-flat");
    fs::create_dir_all(&flat_rel)?;
    fs::write(flat_rel.join("owo"), b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(flat_rel.join("owo"), fs::Permissions::from_mode(0o700))?;
    symlink("rev-flat", flat_home.join("global/releases/current"))?;
    let flat_out = spawn_and_read_path(&flat_home)?;
    let expected_flat = format!(
        "PATH_OUT={}:/usr/bin:/bin",
        flat_home.join("global/releases/current").display()
    );
    assert!(
        flat_out.contains(&expected_flat),
        "expected legacy flat releases/current fallback ({expected_flat}), got:\n{flat_out}"
    );
    Ok(())
}

#[test]
fn ptyd_register_frame_stays_strictly_under_8192_bytes_after_452() -> TestResult {
    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: 4242,
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };
    let Value::Object(params) = serde_json::to_value(&reg)? else {
        return Err("expected object".into());
    };
    let env = Envelope::Req {
        id: 1,
        method: "service.register".to_owned(),
        params,
    };
    let wire_len = serde_json::to_vec(&env)?.len() + 4;
    assert!(
        wire_len < 8_192,
        "full service.register frame ({wire_len} B) must stay strictly < 8,192 B"
    );
    assert!(wire_len <= MAX_FRAME_BYTES);
    Ok(())
}
