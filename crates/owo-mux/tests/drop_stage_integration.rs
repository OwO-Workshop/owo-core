//! Integration tests for macOS screenshot drop staging (`OwO-Workshop/owo-core#445`).
//!
//! Verifies:
//! - `TemporaryItems/NSIRD_screencaptureui_*` files stage atomically into
//!   `<owo_home>/products/mux/drops/` with `0700` dir / `0600` file permissions.
//! - Pasteboard `public.png` / `public.tiff` bytes stage cleanly when a transient file is
//!   absent or unreadable (`EPERM`/`ENOENT`).
//! - Regular workspace / Desktop / Downloads paths pass through untouched without copying.
//! - Bounded retention cleanup prunes older drops and stale `.promise-*` directories by count,
//!   byte budget, and age while preserving the newly staged file.
//! - Fail-closed rejection of symlinks, FIFOs, `..`/`.` traversal, directories, out-of-dir
//!   promises, and empty/oversized inputs.

use std::error::Error;
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use owo_ctl::{Clock, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::drop_stage::{
    cleanup_promise_dir, ensure_drops_dir, is_transient_screenshot_path, prepare_promise_dir,
    prune_drops_dir, stage_dropped_paths, stage_image_bytes, stage_promised_file,
    stage_transient_file, DropRetentionConfig,
};
use owo_mux::shell::BoringShell;
use owo_mux::text_editor::{decode_file_url, extract_file_url_paths, DroppedPayload};

type TestResult = Result<(), Box<dyn Error>>;

const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
    b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
    0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
    b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Result<Self, Box<dyn Error>> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "owo-mux-drop-stage-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
    rects.iter().find(|r| r.id == id)
}

#[test]
fn transient_screencaptureui_file_stages_atomically_0700_0600_and_routes_to_pty() -> TestResult {
    let tmp = TempDirGuard::new("transient")?;
    let owo_home = tmp.path().join("owo-home");
    let src_dir = tmp
        .path()
        .join("TemporaryItems")
        .join("NSIRD_screencaptureui_AbCd123");
    fs::create_dir_all(&src_dir)?;
    let src_file = src_dir.join("Screenshot 2026-12-22 at 10.05.32\u{202F}AM.png");
    fs::write(&src_file, TINY_PNG)?;

    assert!(is_transient_screenshot_path(&src_file));
    assert!(!is_transient_screenshot_path(Path::new(
        "/tmp/Desktop/Screenshot 2026-12-22.png"
    )));
    assert!(!is_transient_screenshot_path(Path::new(
        "/tmp/TemporaryItems/NSIRD_screencaptureui_abc/../../etc/passwd"
    )));
    assert!(!is_transient_screenshot_path(Path::new(
        "/tmp/TemporaryItems/nested/NSIRD_screencaptureui_abc/shot.png"
    )));

    let mut fallback_called = false;
    let outcome = stage_dropped_paths(
        &owo_home,
        &[src_file.to_string_lossy().into_owned()],
        DropRetentionConfig::default(),
        || {
            fallback_called = true;
            None
        },
    )?;
    assert!(!fallback_called, "readable transient file must not invoke pasteboard fallback");
    assert_eq!(outcome.unresolved_transients, 0);
    assert_eq!(outcome.paths.len(), 1);

    let staged = PathBuf::from(&outcome.paths[0]);
    let drops_dir = owo_home.join("products").join("mux").join("drops");
    assert_eq!(staged.parent(), Some(drops_dir.as_path()));
    assert_eq!(staged.extension().and_then(|e| e.to_str()), Some("png"));
    assert_eq!(fs::read(&staged)?, TINY_PNG);

    // Permissions: drops dir 0700, staged file 0600.
    let dir_mode = fs::symlink_metadata(&drops_dir)?.permissions().mode() & 0o777;
    let file_mode = fs::symlink_metadata(&staged)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "drops dir must enforce 0700");
    assert_eq!(file_mode, 0o600, "staged drop file must enforce 0600");

    // Removing the transient TemporaryItems source leaves the staged file readable for child shells.
    fs::remove_dir_all(&src_dir)?;
    assert_eq!(fs::read(&staged)?, TINY_PNG);

    // Route the staged path into BoringShell -> attached PTY and confirm it arrives cleanly.
    let clock = ManualClock::new(1_000);
    let mut shell = BoringShell::new();
    let (client_stream, mut pty_peer) = UnixStream::pair()?;
    pty_peer.set_nonblocking(true)?;
    shell.attach_active_pty_stream(client_stream)?;

    let (_, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let view_rect = find_rect(&rects, "terminal_viewport").ok_or("missing terminal_viewport")?;
    let view_pt = (
        view_rect.x + view_rect.width * 0.5,
        view_rect.y + view_rect.height * 0.5,
    );
    let action = shell.handle_dropped_payload(
        &DroppedPayload::LocalFiles(outcome.paths.clone()),
        view_pt,
        1_440,
        900,
    );
    assert_eq!(action, "drop_files:pty:1");

    let mut pty_buf = vec![0u8; 512];
    let n = pty_peer.read(&mut pty_buf)?;
    let pasted = std::str::from_utf8(&pty_buf[..n])?;
    assert_eq!(pasted, outcome.paths[0]);

    Ok(())
}

#[test]
fn pasteboard_png_and_tiff_fallback_stages_when_transient_file_missing_or_absent() -> TestResult {
    let tmp = TempDirGuard::new("fallback")?;
    let owo_home = tmp.path().join("owo-home");
    let missing_transient = tmp
        .path()
        .join("TemporaryItems")
        .join("NSIRD_screencaptureui_vanished")
        .join("Screenshot.png");

    // 1. Missing transient file falls back to pasteboard PNG bytes once.
    let mut calls = 0usize;
    let staged_from_missing = stage_dropped_paths(
        &owo_home,
        &[missing_transient.to_string_lossy().into_owned()],
        DropRetentionConfig::default(),
        || {
            calls += 1;
            Some((TINY_PNG.to_vec(), "png"))
        },
    )?;
    assert_eq!(calls, 1);
    assert_eq!(staged_from_missing.unresolved_transients, 0);
    assert_eq!(staged_from_missing.paths.len(), 1);
    let png_path = PathBuf::from(&staged_from_missing.paths[0]);
    assert_eq!(png_path.extension().and_then(|e| e.to_str()), Some("png"));
    assert_eq!(fs::read(&png_path)?, TINY_PNG);
    assert_eq!(
        fs::symlink_metadata(&png_path)?.permissions().mode() & 0o777,
        0o600
    );

    // 2. Empty file list falls back to pasteboard TIFF bytes cleanly.
    let fake_tiff = b"MM\x00\x2a\x00\x00\x00\x08fake-tiff-payload";
    let staged_tiff = stage_dropped_paths(
        &owo_home,
        &[],
        DropRetentionConfig::default(),
        || Some((fake_tiff.to_vec(), "tiff")),
    )?;
    assert_eq!(staged_tiff.unresolved_transients, 0);
    assert_eq!(staged_tiff.paths.len(), 1);
    let tiff_path = PathBuf::from(&staged_tiff.paths[0]);
    assert_eq!(tiff_path.extension().and_then(|e| e.to_str()), Some("tiff"));
    assert_eq!(fs::read(&tiff_path)?, fake_tiff);

    // 3. Mixed regular + unreadable transient without pasteboard bytes flags unresolved_transients
    // so the caller can dispatch NSFilePromiseReceiver while keeping the regular path.
    let mixed_unresolved = stage_dropped_paths(
        &owo_home,
        &[
            "/nonexistent/Desktop/notes.txt".to_owned(),
            missing_transient.to_string_lossy().into_owned(),
        ],
        DropRetentionConfig::default(),
        || None,
    )?;
    assert_eq!(mixed_unresolved.paths, vec!["/nonexistent/Desktop/notes.txt"]);
    assert_eq!(mixed_unresolved.unresolved_transients, 1);

    Ok(())
}

#[test]
fn regular_workspace_and_desktop_paths_pass_through_without_copying() -> TestResult {
    let tmp = TempDirGuard::new("passthrough")?;
    let owo_home = tmp.path().join("owo-home");
    let regular_paths = vec![
        "/nonexistent/Desktop/Screenshot 2026-12-22.png".to_owned(),
        "/nonexistent/workspace/src/main.rs".to_owned(),
    ];

    let mut fallback_called = false;
    let out = stage_dropped_paths(
        &owo_home,
        &regular_paths,
        DropRetentionConfig::default(),
        || {
            fallback_called = true;
            Some((TINY_PNG.to_vec(), "png"))
        },
    )?;
    assert_eq!(out.paths, regular_paths);
    assert_eq!(out.unresolved_transients, 0);
    assert!(!fallback_called);
    assert!(
        !owo_home.join("products").join("mux").join("drops").exists(),
        "passthrough drops must not create drops directory or copy regular files"
    );

    // Mixed drop: regular path stays untouched while transient screenshot stages into drops/.
    let transient_dir = tmp
        .path()
        .join("TemporaryItems")
        .join("NSIRD_screencaptureui_mixed");
    fs::create_dir_all(&transient_dir)?;
    let transient_file = transient_dir.join("Shot.png");
    fs::write(&transient_file, TINY_PNG)?;
    let mixed = vec![
        regular_paths[0].clone(),
        transient_file.to_string_lossy().into_owned(),
    ];
    let mixed_out = stage_dropped_paths(&owo_home, &mixed, DropRetentionConfig::default(), || None)?;
    assert_eq!(mixed_out.unresolved_transients, 0);
    assert_eq!(mixed_out.paths.len(), 2);
    assert_eq!(mixed_out.paths[0], regular_paths[0]);
    assert_ne!(mixed_out.paths[1], mixed[1]);
    assert_eq!(fs::read(&mixed_out.paths[1])?, TINY_PNG);

    Ok(())
}

#[test]
fn bounded_retention_prunes_old_drops_and_stale_promise_dirs() -> TestResult {
    let tmp = TempDirGuard::new("prune")?;
    let owo_home = tmp.path().join("owo-home");
    let drops_dir = ensure_drops_dir(&owo_home)?;

    // Stage 5 files with a max_files=3 policy; only the newest 3 remain.
    let cfg = DropRetentionConfig {
        max_files: 3,
        max_total_bytes: 1024 * 1024,
        max_age: Duration::from_secs(3600),
        max_file_bytes: 64 * 1024,
    };
    let mut paths = Vec::new();
    for idx in 0..5u8 {
        let mut payload = TINY_PNG.to_vec();
        payload.push(idx);
        let p = stage_image_bytes(&owo_home, &payload, "png", cfg)?;
        paths.push(p);
    }

    let remaining: Vec<PathBuf> = fs::read_dir(&drops_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(remaining.len(), 3, "retention cap must keep exactly 3 newest files");
    assert!(paths[4].is_file(), "newest drop must survive pruning");
    assert!(!paths[0].exists(), "oldest drop must be pruned");

    // Tight byte cap keeps newest file and drops older ones exceeding byte budget.
    let byte_cfg = DropRetentionConfig {
        max_files: 10,
        max_total_bytes: (TINY_PNG.len() as u64) + 20,
        max_age: Duration::from_secs(3600),
        max_file_bytes: 64 * 1024,
    };
    let newest = stage_image_bytes(&owo_home, TINY_PNG, "png", byte_cfg)?;
    let remaining_after_bytes: Vec<PathBuf> = fs::read_dir(&drops_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(remaining_after_bytes, vec![newest.clone()]);

    // Orphaned `.promise-*` subdir (with nested folder) is reaped once older than STALE_TEMP_AGE.
    let orphan_promise = prepare_promise_dir(&owo_home)?;
    fs::create_dir_all(orphan_promise.join("bundle.rtfd"))?;
    fs::write(orphan_promise.join("bundle.rtfd").join("img.png"), TINY_PNG)?;

    // Age pruning using synthetic future clock removes expired file + stale `.promise-*` tree.
    let pruned = prune_drops_dir(
        &drops_dir,
        DropRetentionConfig {
            max_files: 10,
            max_total_bytes: 1024 * 1024,
            max_age: Duration::from_secs(60),
            max_file_bytes: 64 * 1024,
        },
        None,
        SystemTime::now() + Duration::from_secs(7200),
    )?;
    assert_eq!(pruned, 2);
    assert!(!newest.exists());
    assert!(!orphan_promise.exists(), "stale .promise-* dir must be reaped");

    Ok(())
}

#[test]
fn security_boundaries_reject_symlinks_fifos_traversal_out_of_dir_promises_and_oversized_inputs(
) -> TestResult {
    let tmp = TempDirGuard::new("security")?;
    let owo_home = tmp.path().join("owo-home");
    let real_file = tmp.path().join("real.png");
    fs::write(&real_file, TINY_PNG)?;

    // 1. Reject symlink source file.
    let link_src = tmp.path().join("link.png");
    symlink(&real_file, &link_src)?;
    assert!(
        stage_transient_file(&owo_home, &link_src, DropRetentionConfig::default()).is_err(),
        "symlink source file must be rejected"
    );

    // 2. Reject FIFO (named pipe) immediately without blocking (`O_NONBLOCK` + `S_IFREG`).
    let fifo_path = tmp.path().join("blocked.fifo");
    let fifo_cstr = CString::new(fifo_path.as_os_str().as_bytes())?;
    // SAFETY: Creates a test FIFO inside our private temporary directory.
    assert_eq!(unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) }, 0);
    assert!(
        stage_transient_file(&owo_home, &fifo_path, DropRetentionConfig::default()).is_err(),
        "FIFO source must fail closed immediately without blocking"
    );

    // 3. Reject `..` and interior `.` path traversal in source.
    let traversal = tmp
        .path()
        .join("TemporaryItems")
        .join("..")
        .join("real.png");
    assert!(
        stage_transient_file(&owo_home, &traversal, DropRetentionConfig::default()).is_err(),
        "path with '..' must be rejected"
    );
    let dot_segment = PathBuf::from(format!("{}/./real.png", tmp.path().display()));
    assert!(
        stage_transient_file(&owo_home, &dot_segment, DropRetentionConfig::default()).is_err(),
        "path with interior '.' segment must be rejected"
    );

    // 4. Reject directory as source.
    assert!(
        stage_transient_file(&owo_home, tmp.path(), DropRetentionConfig::default()).is_err(),
        "directory source must be rejected"
    );

    // 5. Reject empty and oversized payloads.
    assert!(
        stage_image_bytes(&owo_home, &[], "png", DropRetentionConfig::default()).is_err(),
        "empty image payload must be rejected"
    );
    let tiny_cap = DropRetentionConfig {
        max_file_bytes: 8,
        ..DropRetentionConfig::default()
    };
    assert!(
        stage_image_bytes(&owo_home, TINY_PNG, "png", tiny_cap).is_err(),
        "oversized image payload must be rejected"
    );

    // 6. Reject symlinked drops directory.
    let symlink_home = tmp.path().join("sym-home");
    let products_mux = symlink_home.join("products").join("mux");
    fs::create_dir_all(&products_mux)?;
    let decoy = tmp.path().join("decoy-drops");
    fs::create_dir_all(&decoy)?;
    symlink(&decoy, products_mux.join("drops"))?;
    assert!(
        stage_image_bytes(&symlink_home, TINY_PNG, "png", DropRetentionConfig::default()).is_err(),
        "symlink drops directory must be rejected fail-closed"
    );

    // 7. Promise staging enforces parent `(st_dev, st_ino)` == `promise_dir`, sets 0600, and
    // cleans up nested subdirectories safely without following symlinks.
    let promise_dir = prepare_promise_dir(&owo_home)?;
    assert_eq!(
        fs::symlink_metadata(&promise_dir)?.permissions().mode() & 0o777,
        0o700
    );
    assert!(
        stage_promised_file(
            &owo_home,
            &promise_dir,
            &real_file,
            DropRetentionConfig::default()
        )
        .is_err(),
        "promised file outside promise_dir must be rejected"
    );
    let promised_file = promise_dir.join("Promised Screenshot.png");
    fs::write(&promised_file, TINY_PNG)?;
    let nested_dir = promise_dir.join("nested");
    fs::create_dir_all(&nested_dir)?;
    fs::write(nested_dir.join("extra.txt"), b"ok")?;
    let staged_promised = stage_promised_file(
        &owo_home,
        &promise_dir,
        &promised_file,
        DropRetentionConfig::default(),
    )?;
    assert_eq!(fs::read(&staged_promised)?, TINY_PNG);
    assert_eq!(
        fs::symlink_metadata(&staged_promised)?.permissions().mode() & 0o777,
        0o600
    );
    cleanup_promise_dir(&owo_home, &promise_dir)?;
    assert!(!promise_dir.exists(), "promise staging subdir and nested children must be cleaned up");

    Ok(())
}

#[test]
fn file_url_extraction_handles_localhost_multiline_and_narrow_nbsp() {
    let raw = "file://LOCALHOST/var/folders/aa/bb/T/TemporaryItems/NSIRD_screencaptureui_1/Shot%201%E2%80%AFAM.png\r\nfile:///.file/id=123.456\nfile:///tmp/second%20file.txt\n";
    let decoded = extract_file_url_paths(raw);
    assert_eq!(
        decoded,
        vec![
            "/var/folders/aa/bb/T/TemporaryItems/NSIRD_screencaptureui_1/Shot 1\u{202F}AM.png"
                .to_owned(),
            "/tmp/second file.txt".to_owned(),
        ]
    );
    assert_eq!(
        decode_file_url("file://LOCALHOST/tmp/hello%20world.png"),
        Some("/tmp/hello world.png".to_owned())
    );
}
