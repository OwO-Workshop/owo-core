//! Regression tests for Issue #383: One Canonical Version (`owo activate`, shared `.activate.lock`,
//! zero-symlink materialization, chronological release IDs + `release.json`, native Darwin
//! `renamex_np(RENAME_SWAP)` + pre-swap DR continuity + `lsregister` + non-`.app` `apps-archive/`,
//! and `release.json`-aware `owo rollback`).
//!
//! Uses `common::sandboxed_owo_cmd` and `/tmp/owo*` temp roots so tests NEVER touch live
//! `/Applications`, `~/Applications`, `~/Library/LaunchAgents`, or `~/.owo`.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_cli::lifecycle::{
    acquire_activate_lock, execute_activate_with_swapper, execute_offline_rollback,
    next_chronological_release_id, parse_activate_args, read_release_metadata,
    resolve_canonical_apps_dir, select_continuity_dr, swap_app_bundle,
    verify_bundle_dr_matches_team_id, ActivateMode, ActivateOptions, AppSwapSystem,
    RollbackOptions, SwapAppOptions, ACTIVATE_LOCK_FILENAME, APPS_ARCHIVE_DIRNAME,
    GUI_APP_BINARIES, METADATA_NEVER_INDEX_FILENAME, RELEASE_METADATA_FILENAME,
};
use owo_cli::rpc_client::RpcError;
use owo_cli::{parse_route, Route, LOCAL_BOOTSTRAP_COMMANDS};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = PathBuf::from(format!(
            "/tmp/owoact-{tag}-{}-{}-{seq}",
            std::process::id(),
            nanos % 100_000
        ));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_exec(path: &Path, body: &str) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn make_fake_app(
    root: &Path,
    bundle_name: &str,
    exe_name: &str,
    version: &str,
    with_sysx: bool,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let app = root.join(bundle_name);
    let macos = app.join("Contents/MacOS");
    fs::create_dir_all(&macos)?;
    write_exec(&macos.join(exe_name), &format!("#!/bin/sh\necho {version}\n"))?;
    fs::write(
        app.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleVersion</key><string>{version}</string></dict></plist>"
        ),
    )?;
    if with_sysx {
        let sysx = app.join("Contents/Library/SystemExtensions/dev.owo.cam.systemextension");
        fs::create_dir_all(&sysx)?;
        fs::write(sysx.join("marker"), "sysx")?;
    }
    Ok(app)
}

#[derive(Default)]
struct FakeAppSwapper {
    verified: Vec<PathBuf>,
    existing_dr: Option<String>,
    dr_fail: bool,
    sig_fail: bool,
    unregistered: Vec<PathBuf>,
    registered: Vec<PathBuf>,
}

impl AppSwapSystem for FakeAppSwapper {
    fn verify_bundle_signature(&mut self, staged_app: &Path) -> Result<(), RpcError> {
        self.verified.push(staged_app.to_path_buf());
        if self.sig_fail {
            return Err(RpcError::Protocol("injected codesign verify failure".to_owned()));
        }
        Ok(())
    }

    fn read_designated_requirement(
        &mut self,
        _existing_app: &Path,
    ) -> Result<Option<String>, RpcError> {
        Ok(self.existing_dr.clone())
    }

    fn verify_dr_continuity(
        &mut self,
        _staged_app: &Path,
        existing_dr: &str,
    ) -> Result<(), RpcError> {
        if self.dr_fail {
            return Err(RpcError::Protocol(format!(
                "DR continuity check failed for requirement: {existing_dr}"
            )));
        }
        Ok(())
    }

    fn lsregister_unregister(&mut self, bundle_path: &Path) -> Result<(), RpcError> {
        self.unregistered.push(bundle_path.to_path_buf());
        Ok(())
    }

    fn lsregister_register(&mut self, bundle_path: &Path) -> Result<(), RpcError> {
        self.registered.push(bundle_path.to_path_buf());
        Ok(())
    }
}

#[test]
fn activate_is_registered_local_bootstrap_command_and_parses_flags() -> TestResult {
    assert!(LOCAL_BOOTSTRAP_COMMANDS.contains(&"activate"));
    assert_eq!(
        parse_route(&["activate", "--from-homebrew"]),
        Route::LocalBootstrap {
            command: "activate".to_owned(),
            args: vec!["--from-homebrew".to_owned()],
        }
    );

    let parsed = parse_activate_args(&[
        "--from-homebrew".to_owned(),
        "--prefix".to_owned(),
        "/tmp/owo-fake-brew".to_owned(),
        "--dry-run".to_owned(),
    ])?;
    assert!(matches!(parsed.mode, ActivateMode::FromHomebrew { .. }));
    assert!(parsed.dry_run);

    let swap_parsed = parse_activate_args(&[
        "--swap-app".to_owned(),
        "/tmp/owo-stage/OwO Mux.app".to_owned(),
        "--apps-dir".to_owned(),
        "/tmp/owo-apps".to_owned(),
        "--lock-held".to_owned(),
    ])?;
    assert!(matches!(swap_parsed.mode, ActivateMode::SwapApp { .. }));
    assert!(swap_parsed.lock_held);
    Ok(())
}

#[test]
fn activate_from_homebrew_materializes_zero_symlinks_canonical_layout_and_release_json()
-> TestResult {
    let tmp = TempDir::new("brew-mat")?;
    let owo_home = tmp.path().join("owo-home");
    let brew = tmp.path().join("brew");
    let cellar = brew.join("Cellar/owo-core/2.0.0");

    // Populate Cellar real files + Homebrew-style symlinks in bin/, libexec/, share/owo/components/.
    write_exec(&cellar.join("bin/owo"), "#!/bin/sh\necho owo\n")?;
    write_exec(&cellar.join("bin/owod"), "#!/bin/sh\necho owod\n")?;
    write_exec(&cellar.join("libexec/owo-ptyd"), "#!/bin/sh\necho ptyd\n")?;
    write_exec(&cellar.join("libexec/owo-authd"), "#!/bin/sh\necho authd\n")?;
    write_exec(&cellar.join("libexec/owo-stats"), "#!/bin/sh\necho stats\n")?;
    // Even if a legacy prefix had a GUI binary under libexec/, activate MUST omit it!
    write_exec(&cellar.join("libexec/owo-mux"), "#!/bin/sh\necho mux-gui\n")?;
    write_exec(
        &cellar.join("libexec/owo-buddy-app"),
        "#!/bin/sh\necho buddy-gui\n",
    )?;
    fs::create_dir_all(cellar.join("share/owo/components"))?;
    fs::write(
        cellar.join("share/owo/components/ptyd.json"),
        r#"{"schema_version":2,"service_id":"ptyd","version":"2.0.0"}"#,
    )?;

    fs::create_dir_all(brew.join("bin"))?;
    fs::create_dir_all(brew.join("libexec"))?;
    fs::create_dir_all(brew.join("share/owo/components"))?;
    symlink(cellar.join("bin/owo"), brew.join("bin/owo"))?;
    symlink(cellar.join("bin/owod"), brew.join("bin/owod"))?;
    symlink(cellar.join("libexec/owo-ptyd"), brew.join("libexec/owo-ptyd"))?;
    symlink(
        cellar.join("libexec/owo-authd"),
        brew.join("libexec/owo-authd"),
    )?;
    symlink(
        cellar.join("libexec/owo-stats"),
        brew.join("libexec/owo-stats"),
    )?;
    symlink(cellar.join("libexec/owo-mux"), brew.join("libexec/owo-mux"))?;
    symlink(
        cellar.join("libexec/owo-buddy-app"),
        brew.join("libexec/owo-buddy-app"),
    )?;
    symlink(
        cellar.join("share/owo/components/ptyd.json"),
        brew.join("share/owo/components/ptyd.json"),
    )?;

    let opts = ActivateOptions {
        mode: ActivateMode::FromHomebrew {
            prefix: Some(brew.clone()),
        },
        apps_dir: Some(tmp.path().join("apps")),
        archive_dir: None,
        release_id: None,
        source: None,
        commits: BTreeMap::new(),
        skip_dr_check: true,
        skip_lsregister: true,
        dry_run: false,
        lock_held: false,
        unregister_paths: Vec::new(),
    };
    let mut swapper = FakeAppSwapper::default();
    let report = execute_activate_with_swapper(&owo_home, &opts, &mut swapper)?;
    assert!(report.ok);
    assert!(report.release_id.contains('T') && report.release_id.contains('Z'));

    let current = owo_home.join("global/releases/current");
    let release_dir = owo_home.join("global/releases").join(&report.release_id);
    assert_eq!(fs::read_link(&current)?, PathBuf::from(&report.release_id));

    // Canonical layout: bin/{owo,owod}, libexec/<daemon>, share/owo/components/<service_id>.json.
    for rel in [
        "bin/owo",
        "bin/owod",
        "libexec/owo-ptyd",
        "libexec/owo-authd",
        "libexec/owo-stats",
        "share/owo/components/ptyd.json",
        RELEASE_METADATA_FILENAME,
    ] {
        let p = release_dir.join(rel);
        let meta = fs::symlink_metadata(&p)?;
        assert!(
            !meta.file_type().is_symlink(),
            "materialized entry '{}' must not be a symlink",
            p.display()
        );
        assert!(meta.is_file());
    }

    // Zero GUI binaries in libexec/, zero root-level daemon dupes.
    for gui in GUI_APP_BINARIES {
        assert!(
            !release_dir.join("libexec").join(gui).exists(),
            "GUI binary '{gui}' must not be materialized into libexec/"
        );
    }
    for root_dupe in ["owo-ptyd", "owo-authd", "owo-stats", "owo-mux", "owo-buddy-app"] {
        assert!(
            !release_dir.join(root_dupe).exists(),
            "root-level dupe '{root_dupe}' must not exist in canonical release"
        );
    }

    let meta = read_release_metadata(&release_dir)?.ok_or("missing release.json")?;
    assert_eq!(meta.release_id, report.release_id);
    assert_eq!(meta.source, "homebrew");
    Ok(())
}

#[test]
fn atomic_app_swap_enforces_dr_continuity_sysx_guard_non_app_archive_and_lsregister() -> TestResult {
    let tmp = TempDir::new("appswap")?;
    let apps_dir = tmp.path().join("Applications");
    fs::create_dir_all(&apps_dir)?;
    let archive_dir = tmp.path().join("release-v2").join(APPS_ARCHIVE_DIRNAME);

    let canonical = make_fake_app(&apps_dir, "OwO Mux.app", "owo-mux", "2.0.0.100", false)?;
    let staged = make_fake_app(
        &tmp.path().join("staging"),
        "OwO Mux.app",
        "owo-mux",
        "2.0.0.200",
        false,
    )?;

    // 1. Fail-closed on DR continuity mismatch BEFORE mutating canonical .app!
    let mut bad_dr = FakeAppSwapper {
        existing_dr: Some("identifier \"dev.owo.mux\" and anchor apple generic".to_owned()),
        dr_fail: true,
        ..Default::default()
    };
    let swap_opts = SwapAppOptions {
        bundle_name: "OwO Mux.app".to_owned(),
        apps_dir: apps_dir.clone(),
        archive_dir: Some(archive_dir.clone()),
        skip_dr_check: false,
        skip_lsregister: false,
        unregister_paths: vec![tmp.path().join("legacy/OwO Mux.app")],
    };
    assert!(swap_app_bundle(&staged, &swap_opts, &mut bad_dr).is_err());
    // Original v100 bundle MUST remain untouched.
    assert!(fs::read_to_string(canonical.join("Contents/Info.plist"))?.contains("2.0.0.100"));
    assert!(!archive_dir.exists());

    // 2. Successful native Darwin renamex_np(RENAME_SWAP) archives v100 as non-.app with .metadata_never_index.
    let mut good = FakeAppSwapper {
        existing_dr: Some("identifier \"dev.owo.mux\" and anchor apple generic".to_owned()),
        ..Default::default()
    };
    let rep = swap_app_bundle(&staged, &swap_opts, &mut good)?;
    assert!(rep.swapped_existing);
    assert!(rep.dr_verified);
    assert_eq!(rep.canonical_path, canonical);
    assert!(fs::read_to_string(canonical.join("Contents/Info.plist"))?.contains("2.0.0.200"));

    // Archived backup must NOT end in `.app` and must carry `.metadata_never_index`.
    let archived = rep.archive_path.ok_or("expected archive_path")?;
    assert!(archived.is_dir());
    assert!(
        !archived.to_string_lossy().ends_with(".app"),
        "archive path must not end with .app: {}",
        archived.display()
    );
    assert!(fs::read_to_string(archived.join("Contents/Info.plist"))?.contains("2.0.0.100"));
    assert!(archive_dir.join(METADATA_NEVER_INDEX_FILENAME).is_file());
    assert_eq!(good.registered, vec![canonical.clone()]);
    assert!(good
        .unregistered
        .contains(&tmp.path().join("legacy/OwO Mux.app")));

    // 3. Refuse replacing a bundle that contains Contents/Library/SystemExtensions.
    let sysx_app = make_fake_app(
        &apps_dir,
        "OwO Speak.app",
        "owo-speak",
        "2.0.0.100",
        true,
    )?;
    let staged_speak = make_fake_app(
        &tmp.path().join("staging"),
        "OwO Speak.app",
        "owo-speak",
        "2.0.0.300",
        false,
    )?;
    let speak_opts = SwapAppOptions {
        bundle_name: "OwO Speak.app".to_owned(),
        apps_dir: apps_dir.clone(),
        archive_dir: Some(archive_dir),
        skip_dr_check: true,
        skip_lsregister: true,
        unregister_paths: Vec::new(),
    };
    assert!(swap_app_bundle(&staged_speak, &speak_opts, &mut good).is_err());
    assert!(sysx_app
        .join("Contents/Library/SystemExtensions/dev.owo.cam.systemextension/marker")
        .is_file());
    Ok(())
}

#[test]
fn activate_lock_prevents_concurrent_activation_and_rollback_uses_chronological_release_json()
-> TestResult {
    let tmp = TempDir::new("lock-rb")?;
    let owo_home = tmp.path().join("owo-home");
    let releases = owo_home.join("global/releases");
    fs::create_dir_all(&releases)?;
    fs::set_permissions(&releases, fs::Permissions::from_mode(0o700))?;

    // Hold .activate.lock and prove a second acquisition fails closed immediately.
    let guard = acquire_activate_lock(&releases)?;
    assert!(releases.join(ACTIVATE_LOCK_FILENAME).is_file());
    assert!(acquire_activate_lock(&releases).is_err());
    drop(guard);

    // Chronological IDs sort in creation order even if git SHAs would sort backwards (ffff... -> 0000...).
    let id1 = next_chronological_release_id(&releases, 1_700_000_000_000, Some("ffffffffffff"));
    let src1 = tmp.path().join("src1");
    write_exec(&src1.join("bin/owo"), "#!/bin/sh\necho v1\n")?;
    write_exec(&src1.join("bin/owod"), "#!/bin/sh\necho v1\n")?;
    let mut swapper = FakeAppSwapper::default();
    let r1 = execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromDir { from_dir: src1 },
            apps_dir: Some(tmp.path().join("apps")),
            archive_dir: None,
            release_id: Some(id1.clone()),
            source: Some("cutting-edge".to_owned()),
            commits: BTreeMap::from([("core".to_owned(), "f".repeat(40))]),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    )?;

    let id2 = next_chronological_release_id(&releases, 1_700_000_005_000, Some("000000000000"));
    assert!(id2 > id1, "chronological ID {id2} must sort after {id1}");
    let src2 = tmp.path().join("src2");
    write_exec(&src2.join("bin/owo"), "#!/bin/sh\necho v2\n")?;
    write_exec(&src2.join("bin/owod"), "#!/bin/sh\necho v2\n")?;
    let r2 = execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromDir { from_dir: src2 },
            apps_dir: Some(tmp.path().join("apps")),
            archive_dir: None,
            release_id: Some(id2.clone()),
            source: Some("cutting-edge".to_owned()),
            commits: BTreeMap::from([("core".to_owned(), "0".repeat(40))]),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    )?;
    assert_eq!(r1.release_id, id1);
    assert_eq!(r2.release_id, id2);

    // Offline rollback selects true prior release via release.json previous_release_id.
    let rb = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: Some(owo_home.join("global/db")),
            dry_run: false,
        },
    )?;
    assert!(rb.ok);
    assert_eq!(rb.release_restored_to, Some(PathBuf::from(&id1)));
    assert_eq!(fs::read_link(releases.join("current"))?, PathBuf::from(&id1));
    Ok(())
}

#[test]
fn cli_activate_from_dir_runs_sandboxed_and_forbid_guard_blocks_host_apps() -> TestResult {
    let tmp = TempDir::new("cli-sandbox")?;
    let home = tmp.path().join("home");
    let owo_home = tmp.path().join("owo-home");
    let src = tmp.path().join("src");
    let apps = tmp.path().join("apps");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&apps)?;
    write_exec(&src.join("bin/owo"), "#!/bin/sh\necho owo\n")?;
    write_exec(&src.join("bin/owod"), "#!/bin/sh\necho owod\n")?;
    write_exec(&src.join("libexec/owo-stats"), "#!/bin/sh\necho stats\n")?;

    // OWO_APP_LAUNCH=forbid blocks resolving host /Applications when --apps-dir is omitted.
    let res_forbid = resolve_canonical_apps_dir(None, Some(&home), Some("forbid"));
    assert!(res_forbid.is_err());

    // Sandboxed CLI invocation with explicit --apps-dir succeeds and emits structured JSON.
    let out = common::sandboxed_owo_cmd(&home, &owo_home)?
        .args([
            "activate",
            "--from-dir",
            &src.display().to_string(),
            "--apps-dir",
            &apps.display().to_string(),
            "--no-dr-check",
            "--no-lsregister",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(parsed["ok"], true);
    let rel_id = parsed["release_id"]
        .as_str()
        .ok_or("missing release_id in CLI output")?;
    assert!(owo_home
        .join("global/releases")
        .join(rel_id)
        .join("bin/owod")
        .is_file());
    assert!(read_release_metadata(&owo_home.join("global/releases").join(rel_id))?.is_some());
    Ok(())
}

#[test]
fn review_ratchet_archive_path_persisted_partial_swap_rollback_and_archive_failure_swap_back()
-> TestResult {
    let tmp = TempDir::new("ratchet-swap")?;
    let owo_home = tmp.path().join("owo-home");
    let apps_dir = tmp.path().join("Applications");
    fs::create_dir_all(&apps_dir)?;
    let mux_canon = make_fake_app(&apps_dir, "OwO Mux.app", "owo-mux", "2.0.0.100", false)?;
    let buddy_canon = make_fake_app(
        &apps_dir,
        "OwO Buddy.app",
        "owo-buddy-app",
        "2.0.0.100",
        false,
    )?;

    // 1. Successful 2-app activate records REAL committed `archive_path` under releases/<id>/apps-archive/
    //    (never a deleted `.activate.*` temp path!).
    let src_good = tmp.path().join("src-good");
    write_exec(&src_good.join("bin/owo"), "#!/bin/sh\necho owo\n")?;
    write_exec(&src_good.join("bin/owod"), "#!/bin/sh\necho owod\n")?;
    let _ = make_fake_app(&src_good, "OwO Mux.app", "owo-mux", "2.0.0.200", false)?;
    let _ = make_fake_app(
        &src_good,
        "OwO Buddy.app",
        "owo-buddy-app",
        "2.0.0.200",
        false,
    )?;
    let mut swapper = FakeAppSwapper::default();
    let rep = execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromDir { from_dir: src_good },
            apps_dir: Some(apps_dir.clone()),
            archive_dir: None,
            release_id: None,
            source: Some("dev-swap".to_owned()),
            commits: BTreeMap::new(),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    )?;
    let rel_dir = owo_home.join("global/releases").join(&rep.release_id);
    let meta = read_release_metadata(&rel_dir)?.ok_or("missing release.json")?;
    for bundle in ["OwO Mux.app", "OwO Buddy.app"] {
        let arch = meta.apps[bundle]["archive_path"]
            .as_str()
            .ok_or("missing archive_path in release.json")?;
        assert!(
            !arch.contains(".activate."),
            "archive_path must not point at deleted .activate.* temp dir: {arch}"
        );
        assert!(Path::new(arch).is_dir(), "archive_path must exist: {arch}");
    }

    // 2. Failing 2nd app (OwO Buddy.app containing SystemExtensions) MUST roll back 1st app (OwO Mux.app).
    let src_partial = tmp.path().join("src-partial");
    write_exec(&src_partial.join("bin/owo"), "#!/bin/sh\necho owo3\n")?;
    write_exec(&src_partial.join("bin/owod"), "#!/bin/sh\necho owod3\n")?;
    let _ = make_fake_app(&src_partial, "OwO Mux.app", "owo-mux", "2.0.0.300", false)?;
    let _ = make_fake_app(
        &src_partial,
        "OwO Buddy.app",
        "owo-buddy-app",
        "2.0.0.300",
        true,
    )?;
    let partial_res = execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromDir {
                from_dir: src_partial,
            },
            apps_dir: Some(apps_dir.clone()),
            archive_dir: None,
            release_id: None,
            source: Some("dev-swap".to_owned()),
            commits: BTreeMap::new(),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    );
    assert!(partial_res.is_err());
    assert!(
        fs::read_to_string(mux_canon.join("Contents/Info.plist"))?.contains("2.0.0.200"),
        "OwO Mux.app must be rolled back to 2.0.0.200 when 2nd app fails"
    );
    assert!(
        fs::read_to_string(buddy_canon.join("Contents/Info.plist"))?.contains("2.0.0.200")
    );

    // 3. Archive write failure after atomic swap MUST compensate-swap previous .app right back!
    let bad_archive_parent = tmp.path().join("not-a-dir");
    fs::write(&bad_archive_parent, "regular-file")?;
    let staged_v4 = make_fake_app(
        &tmp.path().join("v4"),
        "OwO Mux.app",
        "owo-mux",
        "2.0.0.400",
        false,
    )?;
    let fail_arch = swap_app_bundle(
        &staged_v4,
        &SwapAppOptions {
            bundle_name: "OwO Mux.app".to_owned(),
            apps_dir: apps_dir.clone(),
            archive_dir: Some(bad_archive_parent),
            skip_dr_check: true,
            skip_lsregister: true,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    );
    assert!(fail_arch.is_err());
    assert!(
        fs::read_to_string(mux_canon.join("Contents/Info.plist"))?.contains("2.0.0.200"),
        "failed archive write must swap previous 2.0.0.200 bundle back to canonical path"
    );
    Ok(())
}

#[test]
fn review_ratchet_homebrew_ignores_unrelated_libexec_from_dir_rejects_symlink_subdir_and_legacy_no_roll_forward()
-> TestResult {
    let tmp = TempDir::new("ratchet-brew")?;
    let owo_home = tmp.path().join("owo-home");
    let brew = tmp.path().join("brew");
    let cellar = brew.join("Cellar/owo-core/2.0.0");
    write_exec(&cellar.join("bin/owo"), "#!/bin/sh\necho owo\n")?;
    write_exec(&cellar.join("bin/owod"), "#!/bin/sh\necho owod\n")?;
    write_exec(&cellar.join("libexec/owo-stats"), "#!/bin/sh\necho stats\n")?;

    // Plant opt/owo-core/bin and unrelated third-party binary + external symlink in brew/libexec.
    fs::create_dir_all(brew.join("opt/owo-core/bin"))?;
    symlink(cellar.join("bin/owo"), brew.join("opt/owo-core/bin/owo"))?;
    symlink(cellar.join("bin/owod"), brew.join("opt/owo-core/bin/owod"))?;
    fs::create_dir_all(brew.join("libexec"))?;
    symlink(
        cellar.join("libexec/owo-stats"),
        brew.join("libexec/owo-stats"),
    )?;
    write_exec(&brew.join("libexec/unrelated-tool"), "#!/bin/sh\necho x\n")?;
    let outside = tmp.path().join("outside-file");
    fs::write(&outside, "external")?;
    symlink(&outside, brew.join("libexec/foreign-symlink"))?;

    let mut swapper = FakeAppSwapper::default();
    let rep = execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromHomebrew {
                prefix: Some(brew.clone()),
            },
            apps_dir: Some(tmp.path().join("apps")),
            archive_dir: None,
            release_id: None,
            source: None,
            commits: BTreeMap::new(),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    )?;
    let rel_dir = owo_home.join("global/releases").join(&rep.release_id);
    assert!(rel_dir.join("bin/owo").is_file());
    assert!(rel_dir.join("libexec/owo-stats").is_file());
    assert!(!rel_dir.join("libexec/unrelated-tool").exists());
    assert!(!rel_dir.join("libexec/foreign-symlink").exists());

    // --from-dir MUST reject a symlinked `libexec/` subdirectory.
    let bad_dir = tmp.path().join("bad-from-dir");
    write_exec(&bad_dir.join("bin/owo"), "#!/bin/sh\necho owo\n")?;
    let ext_libexec = tmp.path().join("ext-libexec");
    write_exec(&ext_libexec.join("owo-stats"), "#!/bin/sh\necho stats\n")?;
    symlink(&ext_libexec, bad_dir.join("libexec"))?;
    assert!(execute_activate_with_swapper(
        &owo_home,
        &ActivateOptions {
            mode: ActivateMode::FromDir { from_dir: bad_dir },
            apps_dir: Some(tmp.path().join("apps")),
            archive_dir: None,
            release_id: None,
            source: None,
            commits: BTreeMap::new(),
            skip_dr_check: true,
            skip_lsregister: true,
            dry_run: false,
            lock_held: false,
            unregister_paths: Vec::new(),
        },
        &mut swapper,
    )
    .is_err());

    // Legacy current release (no release.json, name `rev-2026-12-15`) MUST NOT roll forward to
    // newer `20261217T...` release carrying release.json.
    let releases = owo_home.join("global/releases");
    let legacy = releases.join("rev-2026-12-15-abc");
    fs::create_dir_all(&legacy)?;
    fs::remove_file(releases.join("current"))?;
    symlink("rev-2026-12-15-abc", releases.join("current"))?;
    let rb = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: Some(owo_home.join("global/db")),
            dry_run: true,
        },
    )?;
    assert_eq!(
        rb.release_restored_to, None,
        "legacy current release must never roll forward to newer chronological release.json release"
    );
    Ok(())
}

#[test]
fn lifecycle_dr_verifier_fails_closed_on_ou_mismatch_and_safely_heals_legacy_install() -> TestResult
{
    let target = Path::new("/tmp/OwO Mux.app");
    let valid_dvv = "Identifier=dev.owo.mux\nTeamIdentifier=TEAM123456\nCodeDirectory v=20500 size=100 flags=0x10000(runtime)\n";
    let matching_dr = "designated => identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\"\n";
    let mismatched_dr = "designated => identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"USER654321\"\n";

    // 1. Verifier passes when DR OU == TeamIdentifier, fails closed on mismatch or missing team.
    assert!(verify_bundle_dr_matches_team_id(target, valid_dvv, matching_dr).is_ok());
    let Err(mismatch_err) = verify_bundle_dr_matches_team_id(target, valid_dvv, mismatched_dr)
    else {
        return Err("DR OU != TeamIdentifier must fail closed".into());
    };
    assert!(
        mismatch_err.to_string().contains("USER654321")
            && mismatch_err.to_string().contains("TEAM123456"),
        "unexpected error: {mismatch_err}"
    );
    assert!(
        verify_bundle_dr_matches_team_id(
            target,
            "Identifier=dev.owo.mux\nTeamIdentifier=not set\n",
            matching_dr
        )
        .is_err(),
        "DR with subject.OU without TeamIdentifier must fail closed"
    );
    // Plain ad-hoc DR without subject.OU is allowed through the OU consistency helper.
    assert!(verify_bundle_dr_matches_team_id(
        target,
        "Identifier=dev.owo.mux\nTeamIdentifier=not set\nSignature=adhoc\n",
        "designated => identifier \"dev.owo.mux\"\n"
    )
    .is_ok());

    // 2. Healthy existing bundle preserves its verbatim DR.
    let healthy = select_continuity_dr(matching_dr, valid_dvv, true, true);
    assert_eq!(
        healthy.as_deref(),
        Some(
            "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\""
        )
    );

    // 3. Legacy broken existing bundle (valid on-disk seal, fails -v, DR OU != TeamID) heals
    //    safely by synthesizing a strict same-Identifier + same-TeamID continuity requirement.
    let healed = select_continuity_dr(mismatched_dr, valid_dvv, true, false);
    assert_eq!(
        healed.as_deref(),
        Some(
            "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\""
        )
    );

    // 4. Tampered existing bundle (on-disk seal broken) must NOT synthesize a healed DR.
    let tampered = select_continuity_dr(mismatched_dr, valid_dvv, false, false);
    assert_eq!(
        tampered.as_deref(),
        Some(
            "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"USER654321\""
        )
    );

    // 5. Non-Apple DR (lacking `anchor apple generic`) must NOT be rewritten to Apple-anchored DR.
    let non_apple_dr =
        "designated => identifier \"dev.owo.mux\" and certificate leaf[subject.OU] = \"USER654321\"\n";
    let non_apple = select_continuity_dr(non_apple_dr, valid_dvv, true, false);
    assert_eq!(
        non_apple.as_deref(),
        Some("identifier \"dev.owo.mux\" and certificate leaf[subject.OU] = \"USER654321\"")
    );

    Ok(())
}
