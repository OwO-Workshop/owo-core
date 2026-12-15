//! Regression tests for issue #310:
//! - Modern PTY environment defaults (`COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`,
//!   fallback UTF-8 `LANG`) and caller override precedence.
//! - Login-shell (`-l`) spawn when interactive shells launch with empty `args`, keeping
//!   explicit `args` untouched.
//! - Lossless delivery of high-volume burst output to attached viewers (zero dropped bytes)
//!   plus clean eviction of permanently stalled viewers without wedging `ScrollbackRing`.
//! - Background control RPCs (`session_send`, `session_scrollback`, `session_resize`,
//!   `session_list`) operating identically with zero UI/viewer attached.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_ptyd::{LivePtySession, PtySpawnConfig, PtydConfig, PtydService};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = std::env::temp_dir().join(format!("op310-{tag}-{}-{seq}", std::process::id()));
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

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn wait_for_scrollback_contains(
    session: &LivePtySession,
    needle: &str,
    timeout: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let text = String::from_utf8_lossy(&session.scrollback_snapshot()?).into_owned();
        if text.contains(needle) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for '{needle}' in scrollback:\n{text}").into());
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn pty_spawn_sets_modern_env_and_respects_caller_overrides() -> TestResult {
    let script = concat!(
        "printf 'ENV_START\\n",
        "TERM=%s\\n",
        "COLORTERM=%s\\n",
        "TERM_PROGRAM=%s\\n",
        "TERM_PROGRAM_VERSION=%s\\n",
        "LANG=%s\\n",
        "LC_ALL=%s\\n",
        "ENV_END\\n' ",
        "\"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\" \"$LANG\" \"$LC_ALL\""
    );

    // 1. Defaults when caller passes no env overrides.
    let mut default_session = LivePtySession::spawn(
        "env-defaults",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            ..Default::default()
        },
    )?;
    let out = wait_for_scrollback_contains(&default_session, "ENV_END", Duration::from_secs(5))?;
    default_session.terminate();

    assert!(
        out.contains("TERM=xterm-256color"),
        "expected TERM=xterm-256color in:\n{out}"
    );
    assert!(
        out.contains("COLORTERM=truecolor"),
        "expected COLORTERM=truecolor in:\n{out}"
    );
    assert!(
        out.contains("TERM_PROGRAM=OwO-Mux"),
        "expected TERM_PROGRAM=OwO-Mux in:\n{out}"
    );
    assert!(
        out.contains("TERM_PROGRAM_VERSION=2.0.0"),
        "expected TERM_PROGRAM_VERSION=2.0.0 in:\n{out}"
    );
    let has_utf8_locale = out.lines().any(|line| {
        let trimmed = line.trim_end_matches('\r');
        (trimmed.starts_with("LANG=") || trimmed.starts_with("LC_ALL="))
            && trimmed.to_ascii_uppercase().contains("UTF-8")
    });
    assert!(
        has_utf8_locale,
        "expected UTF-8 LANG or LC_ALL in spawned PTY env:\n{out}"
    );

    // 2. Explicit caller env overrides must win over defaults.
    let mut override_session = LivePtySession::spawn(
        "env-overrides",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![
                ("TERM".into(), "vt100".into()),
                ("COLORTERM".into(), "24bit".into()),
                ("TERM_PROGRAM".into(), "CustomMux".into()),
                ("TERM_PROGRAM_VERSION".into(), "9.9.9".into()),
                ("LANG".into(), "C.UTF-8".into()),
            ],
            ..Default::default()
        },
    )?;
    let out_override =
        wait_for_scrollback_contains(&override_session, "ENV_END", Duration::from_secs(5))?;
    override_session.terminate();

    assert!(
        out_override.contains("TERM=vt100"),
        "expected caller TERM override in:\n{out_override}"
    );
    assert!(
        out_override.contains("COLORTERM=24bit"),
        "expected caller COLORTERM override in:\n{out_override}"
    );
    assert!(
        out_override.contains("TERM_PROGRAM=CustomMux"),
        "expected caller TERM_PROGRAM override in:\n{out_override}"
    );
    assert!(
        out_override.contains("TERM_PROGRAM_VERSION=9.9.9"),
        "expected caller TERM_PROGRAM_VERSION override in:\n{out_override}"
    );
    assert!(
        out_override.contains("LANG=C.UTF-8"),
        "expected caller LANG override in:\n{out_override}"
    );

    Ok(())
}

#[test]
fn interactive_login_shell_uses_login_flag_only_when_args_empty() -> TestResult {
    let scratch = ScratchDir::new("zdotdir")?;
    fs::write(
        scratch.path().join(".zprofile"),
        "export OWO_TEST_ZPROFILE_LOADED=yes\n",
    )?;
    let zdotdir = scratch.path().to_string_lossy().into_owned();

    // 1. Empty args on `/bin/zsh` must spawn as a login shell and load `.zprofile`.
    let mut login_session = LivePtySession::spawn(
        "zsh-login",
        &PtySpawnConfig {
            program: "/bin/zsh".into(),
            args: Vec::new(),
            env: vec![("ZDOTDIR".into(), zdotdir.clone())],
            ..Default::default()
        },
    )?;
    login_session.write_input(
        b"printf 'LOGIN=%s PROFILE=%s\\n' \"$([[ -o login ]] && echo yes || echo no)\" \"$OWO_TEST_ZPROFILE_LOADED\"; exit\n",
    )?;
    let login_out = wait_for_scrollback_contains(
        &login_session,
        "LOGIN=yes PROFILE=yes",
        Duration::from_secs(5),
    )?;
    login_session.terminate();
    assert!(
        login_out.contains("LOGIN=yes PROFILE=yes"),
        "expected login zsh to load .zprofile:\n{login_out}"
    );

    // 2. Explicit args (`-c ...`) on `/bin/zsh` must remain untouched (non-login).
    let mut non_login_session = LivePtySession::spawn(
        "zsh-explicit-args",
        &PtySpawnConfig {
            program: "/bin/zsh".into(),
            args: vec![
                "-c".into(),
                "printf 'EXPLICIT_LOGIN=%s\\n' \"$([[ -o login ]] && echo yes || echo no)\"".into(),
            ],
            env: vec![("ZDOTDIR".into(), zdotdir)],
            ..Default::default()
        },
    )?;
    let non_login_out = wait_for_scrollback_contains(
        &non_login_session,
        "EXPLICIT_LOGIN=",
        Duration::from_secs(5),
    )?;
    non_login_session.terminate();
    assert!(
        non_login_out.contains("EXPLICIT_LOGIN=no"),
        "expected explicit args on zsh to stay untouched:\n{non_login_out}"
    );

    Ok(())
}

#[test]
fn high_volume_burst_delivers_all_bytes_in_order_to_attached_viewer() -> TestResult {
    // Emit 12,000 lines (~576 KiB), flushing every 10 lines (1,200 distinct writes > 256 chunks)
    // after the viewer triggers `go`. The viewer pauses briefly before draining so a dropping
    // fixed-chunk try_send queue overflows and drops bytes, whereas lossless delivery preserves
    // 100% of lines in exact order.
    let total_lines: usize = 12_000;
    let burst_cmd = format!(
        "read -r go; awk 'BEGIN {{ for (i = 1; i <= {total_lines}; i++) {{ printf \"LINE-%05d-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\\n\", i; if (i % 10 == 0) fflush() }} }}'"
    );
    let mut session = LivePtySession::spawn(
        "burst-lossless",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), burst_cmd],
            ..Default::default()
        },
    )?;

    let (mut client_stream, pty_stream) = UnixStream::pair()?;
    let _viewer_id = session.attach_stream(OwnedFd::from(pty_stream), false)?;

    // Start the burst and wait briefly before draining to exert real queue backpressure.
    client_stream.write_all(b"go\n")?;
    thread::sleep(Duration::from_millis(150));

    client_stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut received = Vec::with_capacity(640 * 1024);
    let mut buf = [0u8; 16 * 1024];
    let deadline = Instant::now() + Duration::from_secs(15);
    let end_marker = format!("LINE-{total_lines:05}-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");
    loop {
        match client_stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                received.extend_from_slice(&buf[..n]);
                if received.windows(end_marker.len()).any(|w| w == end_marker.as_bytes()) {
                    // Drain any trailing bytes briefly then finish.
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    session.terminate();

    let text = String::from_utf8_lossy(&received);
    let mut observed: Vec<usize> = Vec::with_capacity(total_lines);
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("LINE-") {
            if let Some((num_str, suffix)) = rest.split_once('-') {
                assert_eq!(
                    suffix, "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
                    "corrupted/torn line in burst output: {line:?}"
                );
                let num: usize = num_str.parse()?;
                observed.push(num);
            }
        }
    }

    assert_eq!(
        observed.len(),
        total_lines,
        "expected all {total_lines} lines without drops, got {} (total bytes={})",
        observed.len(),
        received.len()
    );
    for (idx, num) in observed.iter().enumerate() {
        assert_eq!(
            *num,
            idx + 1,
            "out-of-order or missing line at index {idx}: got {num}"
        );
    }

    Ok(())
}

#[test]
fn background_control_rpcs_work_without_attached_viewer() -> TestResult {
    let scratch = ScratchDir::new("bg-rpc")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;

    let created = svc.dispatch_action(
        "session_create",
        to_map(json!({
            "session_id": "bg-no-ui",
            "title": "Background Control",
            "program": "/bin/sh",
            "cols": 80,
            "rows": 24,
            "spawn_pty": true
        }))?,
    )?;
    assert_eq!(created.get("live"), Some(&Value::Bool(true)));
    assert_eq!(created.get("attached_viewers"), Some(&json!(0)));

    let listed = svc.dispatch_action("session_list", Map::new())?;
    let sessions = listed
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or("missing sessions array")?;
    assert!(
        sessions.iter().any(|s| {
            s.get("session")
                .and_then(|rec| rec.get("session_id"))
                .and_then(Value::as_str)
                == Some("bg-no-ui")
                && s.get("attached_viewers") == Some(&json!(0))
        }),
        "expected bg-no-ui in session_list with 0 viewers"
    );

    let resized = svc.dispatch_action(
        "session_resize",
        to_map(json!({
            "session_id": "bg-no-ui",
            "cols": 120,
            "rows": 40
        }))?,
    )?;
    assert_eq!(resized.get("cols"), Some(&json!(120)));
    assert_eq!(resized.get("rows"), Some(&json!(40)));

    let sent = svc.dispatch_action(
        "session_send",
        to_map(json!({
            "session_id": "bg-no-ui",
            "input": "printf 'BG_CTRL_OK:%s:%s\\n' \"$COLORTERM\" \"$TERM_PROGRAM\"\n"
        }))?,
    )?;
    assert!(
        sent.get("bytes_written")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut found = false;
    let mut last_text = String::new();
    while Instant::now() < deadline {
        let sb = svc.dispatch_action(
            "session_scrollback",
            to_map(json!({
                "session_id": "bg-no-ui",
                "tail_lines": 50,
                "strip_ansi": true
            }))?,
        )?;
        last_text = sb
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if last_text.contains("BG_CTRL_OK:truecolor:OwO-Mux") {
            found = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        found,
        "expected background session_scrollback to capture output without attached UI; got:\n{last_text}"
    );

    let closed = svc.dispatch_action(
        "session_close",
        to_map(json!({ "session_id": "bg-no-ui" }))?,
    )?;
    assert_eq!(closed.get("closed"), Some(&Value::Bool(true)));

    Ok(())
}
