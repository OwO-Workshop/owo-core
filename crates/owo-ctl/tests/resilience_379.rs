//! Regression tests for issue #379 (`owo-ctl` resilience primitives):
//! - `ServiceInstanceLock` (`flock(LOCK_EX | LOCK_NB)`, `0600`, `O_NOFOLLOW`, fail-closed)
//! - `ProductDaemonRunner` clean non-retrying conflict exit + `SessionExit::Draining` wake jitter
//! - `SyncCursor` (`hub_epoch`, `last_seen_seq`, `*.lagged`, `resync_required`)
//! - `CtlClient::call_buffering` (preserves interleaved `Envelope::Notify` frames)
//! - `DaemonSession::connect_and_register` (hello + register while buffering startup notifies)
//! - `RegisterParams` `build_commit` provenance helpers and validation

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use owo_ctl::{
    AbilityManifest, BackoffConfig, ClientIdentity, Clock, CtlError, CtlServerSession,
    CtlUnixListener, DaemonSession, Envelope, ErrorCode, ErrorObject, HelloParams, HelloSnapshot,
    MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    PeerAuthPolicy, PeerRole, ProductDaemonRunner, RegisterParams, RegisterResult, RunnerExit,
    ServerConfig, ServiceInstanceLock, SessionExit, SyncCursor, SyncStep, WAKE_JITTER_MAX_MS,
    WAKE_JITTER_MIN_MS, is_conflict_error, is_valid_build_commit, sim::SimClock,
};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, io::Error> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owo-ctl-379-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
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

fn make_hello(service_id: &str) -> HelloParams {
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(service_id.to_owned()),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: format!("{service_id}-test"),
        },
        capabilities: vec!["state.publish".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    }
}

fn make_register(service_id: &str) -> RegisterParams {
    RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["state.publish".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    }
}

#[test]
fn service_instance_lock_enforces_singleton_permissions_and_symlink_safety() -> TestResult {
    let dir = TempDir::new("lock")?;
    let sock_path = dir.path().join("owod.sock");

    // 1. First acquire succeeds and creates `0600` `.ptyd.lock` inside `run_dir`.
    let lock1 = ServiceInstanceLock::try_acquire_for_socket(&sock_path, "ptyd")?
        .ok_or("expected first lock acquire to succeed")?;
    assert_eq!(lock1.lock_path(), dir.path().join(".ptyd.lock"));
    let meta = fs::symlink_metadata(lock1.lock_path())?;
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    // 2. Second concurrent acquire returns Ok(None) (contention -> clean exit 0).
    let contended = ServiceInstanceLock::try_acquire_for_socket(&sock_path, "ptyd")?;
    assert!(
        contended.is_none(),
        "second lock acquisition must report contention via Ok(None)"
    );

    // 3. Dropping the first lock releases flock so a successor acquires cleanly.
    drop(lock1);
    let lock2 = ServiceInstanceLock::try_acquire(dir.path(), "ptyd")?
        .ok_or("expected lock re-acquire after drop to succeed")?;
    drop(lock2);

    // 4. Invalid service_id and reserved "owod" (collides with .owod.lock) fail closed.
    assert!(matches!(
        ServiceInstanceLock::try_acquire(dir.path(), "../evil"),
        Err(CtlError::InvalidParams(_))
    ));
    assert!(matches!(
        ServiceInstanceLock::try_acquire(dir.path(), "bad_underscore"),
        Err(CtlError::InvalidParams(_))
    ));
    assert!(matches!(
        ServiceInstanceLock::try_acquire(dir.path(), "owod"),
        Err(CtlError::InvalidParams(_))
    ));
    assert!(matches!(
        ServiceInstanceLock::try_acquire_for_socket(Path::new("owod.sock"), "ptyd"),
        Err(CtlError::InvalidPath { .. })
    ));

    // 5. Symlink lock file fails closed (`O_NOFOLLOW`).
    let target = dir.path().join("decoy");
    fs::write(&target, b"decoy")?;
    let symlink_lock = dir.path().join(".buddy.lock");
    std::os::unix::fs::symlink(&target, &symlink_lock)?;
    assert!(matches!(
        ServiceInstanceLock::try_acquire(dir.path(), "buddy"),
        Err(CtlError::SymlinkRefused(_))
    ));

    // 6. Group/world-writable lock file (`0o620`) fails closed without modifying mode.
    let bad_lock = dir.path().join(".stats.lock");
    fs::write(&bad_lock, b"")?;
    fs::set_permissions(&bad_lock, fs::Permissions::from_mode(0o620))?;
    assert!(matches!(
        ServiceInstanceLock::try_acquire(dir.path(), "stats"),
        Err(CtlError::InsecurePermissions { .. })
    ));
    Ok(())
}

#[test]
fn product_daemon_runner_exits_cleanly_on_conflict_without_retrying() {
    let clock = SimClock::new(10_000);
    let shutdown = AtomicBool::new(false);
    let mut runner = ProductDaemonRunner::new(BackoffConfig::default(), 0x379, clock.clone());

    let conflict_err = CtlError::Remote(ErrorObject::new(
        ErrorCode::Conflict,
        "service 'ptyd' is already registered live",
    ));
    assert!(is_conflict_error(&conflict_err));

    let mut connect_attempts = 0usize;
    let exit = runner.run(
        &shutdown,
        || -> Result<(), CtlError> {
            connect_attempts += 1;
            Err(CtlError::Remote(ErrorObject::new(
                ErrorCode::Conflict,
                "service 'ptyd' is already registered live",
            )))
        },
        |()| SessionExit::Shutdown,
    );

    assert_eq!(exit, RunnerExit::Shutdown);
    assert!(runner.exited_on_conflict());
    assert_eq!(connect_attempts, 1, "conflict must never retry");
    assert_eq!(clock.now_ms(), 10_000, "conflict must exit with zero sleep");
    assert!(matches!(
        runner.last_error(),
        Some(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict
    ));

    // Also verify Conflict returned from `serve()` via `SessionExit::Error(Conflict)` exits cleanly.
    let mut serve_attempts = 0usize;
    let serve_exit = runner.run(
        &shutdown,
        || -> Result<(), CtlError> {
            serve_attempts += 1;
            Ok(())
        },
        |()| {
            SessionExit::Error(CtlError::Remote(ErrorObject::new(
                ErrorCode::Conflict,
                "conflict during session",
            )))
        },
    );
    assert_eq!(serve_exit, RunnerExit::Shutdown);
    assert!(runner.exited_on_conflict());
    assert_eq!(serve_attempts, 1, "serve-phase conflict must never retry");
    assert_eq!(clock.now_ms(), 10_000);
}

#[test]
fn product_daemon_runner_adds_seeded_jitter_to_hub_draining_without_backoff_penalty() -> TestResult {
    let clock_a = SimClock::new(2_000);
    let clock_b = SimClock::new(2_000);
    let shutdown = AtomicBool::new(false);
    let cfg = BackoffConfig {
        initial_ms: 100,
        max_ms: 400,
        jitter_pct: 0,
    };

    let run_once = |clock: &SimClock, seed: u64| -> Vec<u64> {
        let mut runner = ProductDaemonRunner::new(cfg, seed, clock.clone());
        let mut times = Vec::new();
        let mut step = 0usize;
        let exit = runner.run(
            &shutdown,
            || {
                times.push(clock.now_ms());
                step += 1;
                Ok(step)
            },
            |n| {
                if n == 1 {
                    SessionExit::Draining {
                        reconnect_after_ms: 150,
                    }
                } else {
                    SessionExit::Shutdown
                }
            },
        );
        assert_eq!(exit, RunnerExit::Shutdown);
        assert!(!runner.exited_on_conflict());
        assert_eq!(runner.machine().attempt(), 0);
        times
    };

    let times_a = run_once(&clock_a, 0xCAFE_0379);
    let times_b = run_once(&clock_b, 0xCAFE_0379);
    assert_eq!(times_a, times_b, "same seed must yield deterministic drain jitter");
    assert_eq!(times_a.len(), 2);
    let delta = times_a[1].saturating_sub(times_a[0]);
    assert!(
        (150 + WAKE_JITTER_MIN_MS..=150 + WAKE_JITTER_MAX_MS).contains(&delta),
        "expected drain wait in {}..={} ms, got {delta} ms",
        150 + WAKE_JITTER_MIN_MS,
        150 + WAKE_JITTER_MAX_MS
    );
    Ok(())
}

#[test]
fn sync_cursor_tracks_epoch_seq_lagged_and_resync_required() {
    let mut cursor = SyncCursor::from_hello(Some(7));
    assert_eq!(cursor.hub_epoch(), Some(7));
    assert_eq!(cursor.last_seen_seq(), None);
    assert!(!cursor.needs_resync());

    // Normal monotonic notifications advance cursor on epoch 7.
    let mut p1 = Map::new();
    p1.insert("hub_epoch".into(), json!(7));
    assert_eq!(
        cursor.observe_notify("state.delta", Some(10), &p1),
        SyncStep::Accepted
    );
    assert_eq!(cursor.since_seq_for_epoch(Some(7)), Some(10));
    assert_eq!(cursor.since_seq_for_epoch(Some(8)), None);

    // Duplicate / stale seq is rejected cleanly.
    assert_eq!(
        cursor.observe_notify("state.delta", Some(10), &p1),
        SyncStep::Stale
    );
    assert_eq!(
        cursor.observe_notify("state.delta", Some(9), &p1),
        SyncStep::Stale
    );

    // `*.lagged` forces resync and suppresses `since_seq`.
    let lagged = Map::new();
    assert_eq!(
        cursor.observe_notify("event.lagged", Some(11), &lagged),
        SyncStep::ResyncRequired
    );
    assert!(cursor.needs_resync());
    assert_eq!(cursor.since_seq_for_epoch(Some(7)), None);

    // Notifications arriving while `resync_required` is true must NOT advance `last_seen_seq`.
    assert_eq!(
        cursor.observe_notify("state.delta", Some(11), &p1),
        SyncStep::ResyncRequired
    );
    assert_eq!(cursor.last_seen_seq(), Some(10));

    cursor.clear_resync();
    assert!(!cursor.needs_resync());
    assert_eq!(cursor.since_seq_for_epoch(Some(7)), Some(10));

    // `resync_required: true` in notification params forces resync without advancing `last_seen_seq`.
    let mut resync_params = Map::new();
    resync_params.insert("resync_required".into(), Value::Bool(true));
    assert_eq!(
        cursor.observe_notify("state.delta", Some(12), &resync_params),
        SyncStep::ResyncRequired
    );
    assert!(cursor.needs_resync());
    assert_eq!(cursor.last_seen_seq(), Some(10));
    cursor.clear_resync();

    // Reconnect on same epoch preserves `since_seq`; reconnect on new epoch resets and requires resync.
    assert_eq!(cursor.on_reconnect(Some(7)), SyncStep::Accepted);
    assert_eq!(cursor.since_seq_for_epoch(Some(7)), Some(10));

    assert_eq!(cursor.on_reconnect(Some(8)), SyncStep::ResyncRequired);
    assert_eq!(cursor.hub_epoch(), Some(8));
    assert_eq!(cursor.last_seen_seq(), None);
    assert!(cursor.needs_resync());
    assert_eq!(cursor.since_seq_for_epoch(Some(8)), None);

    // Epoch rollover via notify resets `last_seen_seq` to None (never advances on unapplied delta).
    cursor.clear_resync();
    let mut p8 = Map::new();
    p8.insert("hub_epoch".into(), json!(8));
    assert_eq!(cursor.observe_notify("state.delta", Some(3), &p8), SyncStep::Accepted);
    let mut p9 = Map::new();
    p9.insert("hub_epoch".into(), json!(9));
    assert_eq!(
        cursor.observe_notify("state.delta", Some(50), &p9),
        SyncStep::ResyncRequired
    );
    assert_eq!(cursor.hub_epoch(), Some(9));
    assert_eq!(cursor.last_seen_seq(), None);

    // `(None -> Some(epoch))` reconnect with a prior epochless sequence must force resync.
    let mut epochless = SyncCursor::new();
    assert_eq!(
        epochless.observe_notify("state.delta", Some(4), &Map::new()),
        SyncStep::Accepted
    );
    assert_eq!(epochless.last_seen_seq(), Some(4));
    assert_eq!(epochless.on_reconnect(Some(12)), SyncStep::ResyncRequired);
    assert_eq!(epochless.hub_epoch(), Some(12));
    assert_eq!(epochless.last_seen_seq(), None);
    assert!(epochless.needs_resync());
}

#[test]
fn call_buffering_and_daemon_session_preserve_interleaved_startup_notifications() -> TestResult {
    let dir = TempDir::new("buffering")?;
    let sock = dir.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock)?;

    let server_thread = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut srv = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig {
            hub_epoch: 42,
            ..ServerConfig::default()
        };
        let _hello = srv
            .accept_hello(
                &cfg,
                "ses_0123456789abcdef".to_owned(),
                HelloSnapshot {
                    theme_preset: None,
                    config_rev: 1,
                },
            )
            .map_err(|e| e.to_string())?;

        // 1. Pre-register startup `config.get`: send an interleaved notification before replying.
        let env1 = srv.recv_envelope().map_err(|e| e.to_string())?;
        let req_id1 = match env1 {
            Envelope::Req { id, method, .. } if method == "config.get" => id,
            other => return Err(format!("expected config.get req, got {other:?}")),
        };
        let mut n1 = Map::new();
        n1.insert("hub_epoch".into(), json!(42));
        n1.insert("key".into(), json!("display.biome"));
        srv.send_notify("config.changed", Some(101), Some(1_000), n1)
            .map_err(|e| e.to_string())?;
        srv.send_response_ok(req_id1, Map::new())
            .map_err(|e| e.to_string())?;

        // 2. `service.register`: send a lagged notify before replying.
        let env2 = srv.recv_envelope().map_err(|e| e.to_string())?;
        let req_id2 = match env2 {
            Envelope::Req { id, method, .. } if method == "service.register" => id,
            other => return Err(format!("expected service.register req, got {other:?}")),
        };
        let mut n2 = Map::new();
        n2.insert("dropped".into(), json!(5));
        srv.send_notify("event.lagged", Some(102), Some(1_001), n2)
            .map_err(|e| e.to_string())?;
        let reg_res = RegisterResult {
            registered: true,
            service_id: "ptyd".to_owned(),
            registry_rev: 3,
        };
        let Value::Object(reg_map) =
            serde_json::to_value(&reg_res).map_err(|e| e.to_string())?
        else {
            return Err("register result not object".into());
        };
        srv.send_response_ok(req_id2, reg_map)
            .map_err(|e| e.to_string())?;

        // 3. Post-register RPC while a forwarded `service.call` (`Envelope::Req`) arrives first!
        let env3 = srv.recv_envelope().map_err(|e| e.to_string())?;
        let req_id3 = match env3 {
            Envelope::Req { id, method, .. } if method == "state.get" => id,
            other => return Err(format!("expected state.get req, got {other:?}")),
        };
        let mut fwd_params = Map::new();
        fwd_params.insert("action".into(), json!("ping"));
        let _ = srv
            .send_request("service.call", fwd_params)
            .map_err(|e| e.to_string())?;
        srv.send_response_ok(req_id3, Map::new())
            .map_err(|e| e.to_string())?;
        Ok(())
    });

    let hello = make_hello("ptyd");
    let reg = make_register("ptyd").with_build_commit("abc1234deadbeef");
    let mut session = DaemonSession::connect(
        &sock,
        Duration::from_secs(2),
        &PeerAuthPolicy::default(),
        &hello,
        SyncCursor::new(),
    )?;
    assert!(session.register.is_none());
    assert_eq!(session.hello.hub_epoch, Some(42));
    assert_eq!(session.cursor.hub_epoch(), Some(42));

    // Pre-register startup call buffers interleaved notification.
    let _ = session.call_buffering("config.get", Map::new())?;
    assert_eq!(session.buffered_frames.len(), 1);

    // Register buffers lagged notification.
    let reg_res = session.register(&reg)?;
    assert_eq!(reg_res.service_id, "ptyd");
    assert_eq!(session.buffered_frames.len(), 2);

    // Post-register call buffers an interleaved forwarded `Envelope::Req` without failing!
    let _ = session.call_buffering("state.get", Map::new())?;
    assert_eq!(session.buffered_frames.len(), 3);
    assert!(matches!(
        &session.buffered_frames[2],
        Envelope::Req { method, .. } if method == "service.call"
    ));

    let steps: Vec<SyncStep> = session
        .buffered_frames
        .iter()
        .map(|env| session.cursor.observe_envelope(env))
        .collect();
    assert_eq!(
        steps,
        vec![SyncStep::Accepted, SyncStep::ResyncRequired, SyncStep::Accepted]
    );
    assert!(session.cursor.needs_resync());
    let reclaimed = session.into_cursor();
    assert_eq!(reclaimed.hub_epoch(), Some(42));
    assert_eq!(reclaimed.last_seen_seq(), Some(101));

    server_thread
        .join()
        .map_err(|_| "server thread panicked")?
        .map_err(|e| format!("server error: {e}"))?;
    Ok(())
}

#[test]
fn register_params_build_commit_roundtrip_and_validation() -> TestResult {
    assert!(is_valid_build_commit("a1b2c3d"));
    assert!(is_valid_build_commit("2.0.0+abc1234-dirty"));
    assert!(!is_valid_build_commit(""));
    assert!(!is_valid_build_commit("has space"));
    assert!(!is_valid_build_commit("bad\nline"));
    assert!(!is_valid_build_commit(&"a".repeat(65)));

    let reg = make_register("ptyd").with_build_commit("deadbeef1234");
    assert_eq!(reg.build_commit(), Some("deadbeef1234"));
    reg.validate()?;

    let encoded = serde_json::to_value(&reg)?;
    assert_eq!(encoded.get("build_commit"), Some(&json!("deadbeef1234")));
    let decoded: RegisterParams = serde_json::from_value(encoded)?;
    assert_eq!(decoded.build_commit(), Some("deadbeef1234"));

    // Invalid build_commit fails closed in validate().
    let bad = make_register("ptyd").with_build_commit("bad commit with spaces");
    assert!(matches!(bad.validate(), Err(CtlError::InvalidParams(_))));

    let mut non_str = make_register("ptyd");
    non_str.extra.insert("build_commit".into(), json!(12345));
    assert!(matches!(non_str.validate(), Err(CtlError::InvalidParams(_))));
    Ok(())
}
