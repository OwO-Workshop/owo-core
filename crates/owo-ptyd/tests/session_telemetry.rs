//! Tier 1 & Tier 2 verification for #477:
//! - `PI_PROGRAM_STATUS=1` default PTY env (caller-overridable)
//! - `ptyd.session_telemetry` partial PATCH, strict validation, `clear: true`, auto-clear
//! - Rate-limited `state.publish` (immediate on status/attention/clear/exit, coalesced <= 250ms)
//! - Bounded (`<= 4_096 B`) `ptyd.overview`, `ptyd.telemetry`, `ptyd.usage` under 50 sessions
//! - Live PTY extraction of `OSC 7501`, `OSC 7577`, and compact `OSC 21337;v=2;...`
//! - Explicit `SessionTelemetry` precedence on `GenericShellProfile` with zero legacy scraping

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::agent_profile::{
    OscProgramStatusKind, OscProgramStatusState, ProviderQuotaReading, TelemetrySource, TokenUsage,
};
use owo_ctl::{Envelope, FRAME_HEADER_LEN, MAX_STATE_PAYLOAD_BYTES, RegisterParams};
use owo_ptyd::{
    build_ability_manifest, CreateSessionParams, LivePtySession, PatchField, PtySpawnConfig,
    PtydConfig, PtydError, PtydService, SessionTelemetryPatch, SERVICE_ID,
    TELEMETRY_PUBLISH_COALESCE,
};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let n = SEQ.fetch_add(1, Ordering::AcqRel);
        let path = std::env::temp_dir().join(format!("op477-{tag}-{}-{n}", std::process::id()));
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

fn to_map(val: Value) -> TestResult<Map<String, Value>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + timeout;
    while !pred()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for condition".into());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}

#[test]
fn pi_program_status_defaults_to_1_and_allows_caller_override() -> TestResult {
    let script = "printf 'PI_STATUS=%s\\nEND\\n' \"$PI_PROGRAM_STATUS\"";

    let mut default_pty = LivePtySession::spawn(
        "pi-env-default",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            ..Default::default()
        },
    )?;
    let mut out_default = String::new();
    wait_until(Duration::from_secs(5), || {
        out_default = String::from_utf8_lossy(&default_pty.scrollback_snapshot()?).into_owned();
        Ok(out_default.contains("END"))
    })?;
    default_pty.terminate();
    assert!(
        out_default.contains("PI_STATUS=1"),
        "expected default PI_PROGRAM_STATUS=1, got:\n{out_default}"
    );

    let mut override_pty = LivePtySession::spawn(
        "pi-env-override",
        &PtySpawnConfig {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("PI_PROGRAM_STATUS".into(), "0".into())],
            ..Default::default()
        },
    )?;
    let mut out_override = String::new();
    wait_until(Duration::from_secs(5), || {
        out_override = String::from_utf8_lossy(&override_pty.scrollback_snapshot()?).into_owned();
        Ok(out_override.contains("END"))
    })?;
    override_pty.terminate();
    assert!(
        out_override.contains("PI_STATUS=0"),
        "expected caller override PI_PROGRAM_STATUS=0, got:\n{out_override}"
    );
    Ok(())
}

#[test]
fn session_telemetry_validation_partial_patch_clear_and_generic_shell_precedence() -> TestResult {
    let scratch = ScratchDir::new("patch")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;

    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("shell-1".into()),
        title: "Generic Shell".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: false,
            ..Default::default()
        })?;

    // Unknown session -> NotFound.
    let err = svc
        .update_session_telemetry(SessionTelemetryPatch {
            session_id: "does-not-exist".into(),
            ctx_pct: PatchField::Set(25),
            ..SessionTelemetryPatch::default()
        })
        .err()
        .ok_or("expected NotFound for unknown session_id")?;
    assert!(matches!(err, PtydError::NotFound(_)), "got {err:?}");

    // Partial PATCH #1: agent, provider, model, tokens (deriving ctx_pct = 42), cost_usd.
    let res1 = svc.dispatch_action(
        "session_telemetry",
        to_map(json!({
            "session_id": "shell-1",
            "agent": "pi",
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "tokens": { "input": 1000, "output": 500, "context_used": 4200, "context_window": 10000 },
            "cost_usd": 0.15,
            "status": "working"
        }))?,
    )?;
    assert_eq!(res1["cleared"], json!(false));
    assert_eq!(res1["telemetry"]["ctx_pct"], json!(42));
    assert_eq!(res1["telemetry"]["source"], json!("explicit"));

    // Partial PATCH #2: add attention + resume_id + quota without clobbering prior fields.
    let res2 = svc.dispatch_action(
        "session_telemetry",
        to_map(json!({
            "session_id": "shell-1",
            "status": "blocked",
            "attention_kind": "permission",
            "attention_message": "Approve command?",
            "resume_id": "pi-resume-99",
            "quota": {
                "provider": "anthropic",
                "five_h_pct": 37,
                "seven_d_pct": 14
            }
        }))?,
    )?;
    assert_eq!(res2["telemetry"]["agent"], json!("pi"));
    assert_eq!(res2["telemetry"]["model"], json!("claude-sonnet-4-6"));
    assert_eq!(res2["telemetry"]["ctx_pct"], json!(42));
    assert_eq!(res2["telemetry"]["attention_kind"], json!("permission"));
    assert_eq!(res2["telemetry"]["resume_id"], json!("pi-resume-99"));

    // Explicit telemetry wins in build_session_view even for GenericShellProfile (`/bin/sh`).
    let view = svc.session_view("shell-1")?;
    assert_eq!(view.ctx_pct, Some(42));
    assert_eq!(view.telemetry_source, Some(TelemetrySource::Explicit));
    assert_eq!(view.agent_profile, "pi");
    assert_eq!(
        view.telemetry.as_ref().and_then(|t| t.attention_kind),
        Some(OscProgramStatusKind::Permission)
    );

    // Invalid updates must fail closed with ZERO mutation to stored telemetry.
    let snapshot_before = svc.get_session_telemetry("shell-1");
    let invalid_patches = [
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            cost_usd: PatchField::Set(f64::NAN),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            cost_usd: PatchField::Set(f64::INFINITY),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            cost_usd: PatchField::Set(f64::NEG_INFINITY),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            cost_usd: PatchField::Set(-0.01),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            ctx_pct: PatchField::Set(101),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            resume_id: PatchField::Set("../evil;rm".into()),
            ..SessionTelemetryPatch::default()
        },
        SessionTelemetryPatch {
            session_id: "shell-1".into(),
            attention_message: PatchField::Set("bad\u{202E}bidi".into()),
            ..SessionTelemetryPatch::default()
        },
    ];
    for bad in invalid_patches {
        assert!(
            svc.update_session_telemetry(bad).is_err(),
            "expected invalid telemetry patch to fail closed"
        );
    }
    assert_eq!(
        svc.get_session_telemetry("shell-1"),
        snapshot_before,
        "rejected patches must not mutate telemetry"
    );

    // Empty no-op patch (`clear: false` with zero fields) fails closed.
    assert!(
        svc.dispatch_action("session_telemetry", to_map(json!({ "session_id": "shell-1" }))?)
            .is_err()
    );

    // Explicit `ctx_pct: null` combined with a `tokens` PATCH clears `effective_ctx_pct()`
    // and stays cleared across subsequent unrelated patches.
    let nulled = svc.dispatch_action(
        "session_telemetry",
        to_map(json!({
            "session_id": "shell-1",
            "ctx_pct": null,
            "tokens": { "output": 777 }
        }))?,
    )?;
    assert!(nulled["telemetry"].get("ctx_pct").is_none());
    let _ = svc.dispatch_action(
        "session_telemetry",
        to_map(json!({ "session_id": "shell-1", "cost_usd": 0.25 }))?,
    )?;
    assert_eq!(svc.session_view("shell-1")?.ctx_pct, None);
    let (_, usage_null) = svc.build_usage_projection()?;
    assert_eq!(usage_null.get("ctx_pct"), Some(&Value::Null));

    // `clear: true` removes session telemetry completely and clears `ptyd.usage`.
    let cleared = svc.dispatch_action(
        "session_telemetry",
        to_map(json!({ "session_id": "shell-1", "clear": true }))?,
    )?;
    assert_eq!(cleared["cleared"], json!(true));
    assert_eq!(cleared["telemetry"], Value::Null);
    assert!(svc.get_session_telemetry("shell-1").is_none());
    let view_after = svc.session_view("shell-1")?;
    assert_eq!(view_after.ctx_pct, None);
    assert_eq!(view_after.telemetry_source, None);
    let (_, usage_cleared) = svc.build_usage_projection()?;
    assert_eq!(usage_cleared.get("clear"), Some(&Value::Bool(true)));
    assert_eq!(usage_cleared.get("ctx_pct"), Some(&Value::Null));

    Ok(())
}

#[test]
fn session_telemetry_rate_limits_streaming_tokens_and_bypasses_on_status_change() -> TestResult {
    let scratch = ScratchDir::new("throttle")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("stream-1".into()),
        title: "Stream".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: false,
            ..Default::default()
        })?;

    let t0 = Instant::now();
    // 1. First streaming token update publishes on the leading edge.
    let _ = svc.update_session_telemetry_at(
        SessionTelemetryPatch {
            session_id: "stream-1".into(),
            tokens: PatchField::Set(TokenUsage {
                output: Some(10),
                ..TokenUsage::default()
            }),
            ..SessionTelemetryPatch::default()
        },
        t0,
    )?;
    assert!(svc.take_due_telemetry_publish(t0));

    // 2. Rapid subsequent token updates within 250ms are coalesced.
    for step in 1u64..=5 {
        let t = t0 + Duration::from_millis(step * 30);
        let _ = svc.update_session_telemetry_at(
            SessionTelemetryPatch {
                session_id: "stream-1".into(),
                tokens: PatchField::Set(TokenUsage {
                    output: Some(10 + step * 10),
                    ..TokenUsage::default()
                }),
                ..SessionTelemetryPatch::default()
            },
            t,
        )?;
        assert!(
            !svc.take_due_telemetry_publish(t),
            "token burst at +{ms}ms must coalesce",
            ms = step * 30
        );
    }

    // 3. Once the 250ms coalesce window elapses, the trailing publish fires once.
    let t_due = t0 + TELEMETRY_PUBLISH_COALESCE;
    assert!(svc.take_due_telemetry_publish(t_due));
    assert!(!svc.take_due_telemetry_publish(t_due + Duration::from_millis(10)));

    // 4. Status / attention change bypasses the 250ms window immediately.
    let t_status = t_due + Duration::from_millis(25);
    let _ = svc.update_session_telemetry_at(
        SessionTelemetryPatch {
            session_id: "stream-1".into(),
            status: PatchField::Set(OscProgramStatusState::Blocked),
            attention_kind: PatchField::Set(OscProgramStatusKind::Permission),
            ..SessionTelemetryPatch::default()
        },
        t_status,
    )?;
    assert!(
        svc.take_due_telemetry_publish(t_status),
        "status/attention change must publish immediately"
    );
    Ok(())
}

#[test]
fn state_projections_and_register_manifest_stay_within_hard_byte_budgets_under_50_sessions()
-> TestResult {
    let scratch = ScratchDir::new("budget50")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;

    for idx in 0..50usize {
        let sid = format!("sess-{idx:02}-telemetry-budget-test");
        let _ = svc.create_session(CreateSessionParams {
            session_id: Some(sid.clone()),
            title: format!("Agent Session #{idx:02} Running Tasks"),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            spawn_pty: false,
            ..Default::default()
        })?;
        let status = if idx == 49 {
            OscProgramStatusState::Blocked
        } else {
            OscProgramStatusState::Working
        };
        let attention_kind = if idx == 49 {
            PatchField::Set(OscProgramStatusKind::Permission)
        } else {
            PatchField::Unchanged
        };
        let _ = svc.update_session_telemetry(SessionTelemetryPatch {
            session_id: sid,
            agent: PatchField::Set("pi".into()),
            provider: PatchField::Set("anthropic".into()),
            model: PatchField::Set("claude-sonnet-4-6".into()),
            ctx_pct: PatchField::Set((idx % 100) as u8),
            tokens: PatchField::Set(TokenUsage {
                input: Some(12_345),
                output: Some(6_789),
                context_used: Some(50_000),
                context_window: Some(200_000),
                ..TokenUsage::default()
            }),
            cost_usd: PatchField::Set(0.25),
            status: PatchField::Set(status),
            attention_kind,
            attention_message: PatchField::Set("Waiting on approval for workspace task".into()),
            resume_id: PatchField::Set(format!("res-{idx:02}-abcdef123456")),
            quota: PatchField::Set(ProviderQuotaReading {
                provider: "anthropic".into(),
                five_h_pct: Some(41),
                seven_d_pct: Some(18),
                five_h_reset_label: Some("2h 15m".into()),
                seven_d_reset_label: Some("3d 4h".into()),
                pace_delta_pct: Some(5),
                five_h_resets_at_unix_ms: None,
                seven_d_resets_at_unix_ms: None,
                updated_unix_ms: 1_734_990_000_000,
            }),
            ..SessionTelemetryPatch::default()
        })?;
    }

    let (_, overview) = svc.build_state_projection()?;
    let overview_bytes = serde_json::to_vec(&overview)?.len();
    assert!(
        overview_bytes <= MAX_STATE_PAYLOAD_BYTES,
        "ptyd.overview ({overview_bytes} B) exceeded {MAX_STATE_PAYLOAD_BYTES} B"
    );

    let (_, telemetry) = svc.build_telemetry_projection()?;
    let telemetry_bytes = serde_json::to_vec(&telemetry)?.len();
    assert!(
        telemetry_bytes <= MAX_STATE_PAYLOAD_BYTES,
        "ptyd.telemetry ({telemetry_bytes} B) exceeded {MAX_STATE_PAYLOAD_BYTES} B"
    );
    assert_eq!(telemetry["session_count"], json!(50));
    assert_eq!(telemetry["truncated"], json!(true));
    // Blocked attention session must be prioritized inside the truncated map.
    assert!(
        telemetry["sessions"]
            .as_object()
            .is_some_and(|m| m.contains_key("sess-49-telemetry-budget-test")),
        "expected blocked session 49 prioritized in ptyd.telemetry"
    );

    let (_, usage) = svc.build_usage_projection()?;
    let usage_bytes = serde_json::to_vec(&usage)?.len();
    assert!(
        usage_bytes <= MAX_STATE_PAYLOAD_BYTES,
        "ptyd.usage ({usage_bytes} B) exceeded {MAX_STATE_PAYLOAD_BYTES} B"
    );

    // Full `service.register` wire frame (including Envelope + header) must stay strictly < 8 KiB.
    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };
    let reg_map = match serde_json::to_value(&reg)? {
        Value::Object(m) => m,
        _ => return Err("RegisterParams must serialize as object".into()),
    };
    let reg_env = Envelope::Req {
        id: 1,
        method: "service.register".to_owned(),
        params: reg_map,
    };
    let reg_frame_bytes = serde_json::to_vec(&reg_env)?.len() + FRAME_HEADER_LEN;
    assert!(
        reg_frame_bytes < 8_192,
        "full service.register wire frame ({reg_frame_bytes} B) must stay under 8 KiB"
    );
    Ok(())
}

#[test]
fn live_pty_osc_7501_7577_21337_v2_extracts_and_auto_clears_on_child_exit_and_close() -> TestResult {
    let scratch = ScratchDir::new("live-osc")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;

    // Child emits OSC 7501 + OSC 7577 + OSC 21337;v=2, then waits for a newline before exiting.
    let script = concat!(
        "printf '\\033]7501;state=blocked:kind=permission:app=pi:msg=QWxsb3cgdG9vbD8=\\007';",
        "printf '\\033]7577;app=pi:resume=pi_res_42\\033\\\\';",
        "printf '\\033]21337;v=2;agent=pi;provider=anthropic;model=claude-sonnet-4-6;used=7500;win=10000;cost=0.18\\007';",
        "echo OSC_SENT;",
        "read -r done_line"
    );
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("osc-live".into()),
        title: "Live OSC".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;

    wait_until(Duration::from_secs(5), || {
        let view = svc.session_view("osc-live")?;
        Ok(view.ctx_pct == Some(75)
            && view.telemetry.as_ref().and_then(|t| t.resume_id.as_deref()) == Some("pi_res_42"))
    })?;

    let view = svc.session_view("osc-live")?;
    assert_eq!(view.telemetry_source, Some(TelemetrySource::Explicit));
    assert_eq!(view.agent_profile, "pi");
    let t = view.telemetry.ok_or("missing explicit telemetry")?;
    assert_eq!(t.status, Some(OscProgramStatusState::Blocked));
    assert_eq!(t.attention_kind, Some(OscProgramStatusKind::Permission));
    assert_eq!(t.attention_message.as_deref(), Some("Allow tool?"));
    assert_eq!(t.provider.as_deref(), Some("anthropic"));
    assert_eq!(t.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(t.cost_usd, Some(0.18));

    let (_, overview) = svc.build_state_projection()?;
    let sess_obj = overview["sessions"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or("missing session in overview")?;
    assert_eq!(sess_obj["telemetry_source"], json!("explicit"));
    assert_eq!(sess_obj["agent"], json!("pi"));
    assert_eq!(sess_obj["ctx_pct"], json!(75));
    assert_eq!(sess_obj["attention_kind"], json!("permission"));

    // Release the child so it exits naturally -> telemetry must auto-clear.
    let _ = svc.send_input("osc-live", b"exit\n")?;
    wait_until(Duration::from_secs(5), || {
        Ok(svc.get_session_telemetry("osc-live").is_none())
    })?;
    let (_, usage_after_exit) = svc.build_usage_projection()?;
    assert_eq!(usage_after_exit.get("ctx_pct"), Some(&Value::Null));

    // Patching telemetry on an already-exited session must NOT be wiped by subsequent drains.
    let _ = svc.update_session_telemetry(SessionTelemetryPatch {
        session_id: "osc-live".into(),
        ctx_pct: PatchField::Set(33),
        ..SessionTelemetryPatch::default()
    })?;
    let _ = svc.drain_pty_telemetry();
    assert_eq!(
        svc.get_session_telemetry("osc-live").and_then(|t| t.ctx_pct),
        Some(33),
        "accepted RPC patch on exited session must survive subsequent drain"
    );
    assert!(svc.close_session("osc-live")?);

    // Also verify `session_close` auto-clears telemetry immediately on a running session,
    // and recreating with the same session_id ignores stale OSC/exit events from the old PID.
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("close-clear".into()),
        title: "Close Clear".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "while :; do read -r line; done".into()],
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;
    let _ = svc.update_session_telemetry(SessionTelemetryPatch {
        session_id: "close-clear".into(),
        ctx_pct: PatchField::Set(88),
        ..SessionTelemetryPatch::default()
    })?;
    assert_eq!(
        svc.get_session_telemetry("close-clear").and_then(|t| t.ctx_pct),
        Some(88)
    );
    assert!(svc.close_session("close-clear")?);
    assert!(svc.get_session_telemetry("close-clear").is_none());
    let (_, usage_after_close) = svc.build_usage_projection()?;
    assert_eq!(usage_after_close.get("ctx_pct"), Some(&Value::Null));
    Ok(())
}

#[test]
fn osc_21337_v2_preserves_explicit_ctx_clears_progress_and_prunes_empty_clear() -> TestResult {
    let scratch = ScratchDir::new("osc-v2-edge")?;
    let mut svc = PtydService::open(PtydConfig::in_dir(scratch.path()))?;

    // Sequence: used/win -> explicit ctx=65 + working + progress=50 -> cost-only -> done (progress clears).
    let script = concat!(
        "printf '\\033]21337;v=2;used=4000;win=10000;status=working;progress=50\\007';",
        "printf '\\033]21337;v=2;ctx=65\\007';",
        "printf '\\033]21337;v=2;cost=0.50\\007';",
        "printf '\\033]21337;v=2;status=done\\007';",
        "while :; do read -r line; done"
    );
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("v2-edge".into()),
        title: "v2 Edge".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        spawn_pty: true,
            ..Default::default()
        })?;

    wait_until(Duration::from_secs(5), || {
        let t = svc.get_session_telemetry("v2-edge");
        Ok(t.as_ref().and_then(|v| v.status) == Some(OscProgramStatusState::Done))
    })?;
    let t = svc
        .get_session_telemetry("v2-edge")
        .ok_or("missing telemetry")?;
    assert_eq!(
        t.ctx_pct,
        Some(65),
        "cost-only OSC 21337;v=2 must not revert explicit ctx_pct=65 back to 40"
    );
    assert_eq!(t.cost_usd, Some(0.50));
    assert_eq!(t.progress, None, "progress must clear on status=done");
    let _ = svc.close_session("v2-edge")?;
    Ok(())
}
