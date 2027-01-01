//! Tier 1/2/3/4/5 integration and parity tests for OwO-Workshop/owo-core#480:
//! - Full `OSC 7501` / `OSC 7577` / `OSC 9;4` exposure through `owo-ghostty-vt` -> `owo-mux`
//! - Immediate `OSC 7501` `idle`/`done` transitions without `prompt_settle_ms` lag
//! - `ProgramStatusState::Error` -> `SessionStatus::Error` (distinct from `NeedsAttention`)
//! - `ptyd.telemetry` & `ptyd.usage` `StateTable` deltas for local & remote `generic_shell`/`pi`
//! - Retention of explicit `ctx_pct`, `model`, `tokens`, `cost_usd`, and `"pi"` badge across
//!   repeated `LiveDataPoller` ticks
//! - Headless `mux.capture` proving Monitor (`⌘M`) renders live explicit telemetry and clears
//!   cleanly on `clear: true`, plus non-hit-blocking `Z_POPOVER` session hover tooltip preserving
//!   Variant `#16` left-rail visual lock
//! - Isolated `owod` + `owo-ptyd` + live `MuxRuntime` CLI + MCP + Mux parity.

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{invoke_cli_on_socket, invoke_mcp_on_socket, until_with, FixtureTempDir, IsolatedHub, MuxControlFixture};
use owo_ctl::agent_profile::{OscProgramStatusKind, SessionTelemetry, TokenUsage};
use owo_ctl::{CaptureRequest, InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::left_rail::{SessionItem, SessionKind, SessionLinkState, SessionStatus};
use owo_mux::live_data::LiveDataUpdate;
use owo_mux::monitor_wire::{format_cost_usd, sanitize_telemetry_display};
use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    MetalOffscreenTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, Z_POPOVER,
};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{format_session_telemetry_tooltip_lines, BoringShell, SessionVtTelemetry};
use owo_mux::terminal_vt::{FeedMode, GhosttyVt, VtEvent};
use owo_mux::terminal_workspace::{
    ProgramStatusKind, ProgramStatusState, ProgressState, TerminalSession,
};
use owo_mux::MonitorOverlay;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Map};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const LIMIT: Duration = Duration::from_secs(5);

fn until(label: &str, ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    until_with(LIMIT, ready).map_err(|_| format!("timed out waiting for: {label}").into())
}

fn status_of<T: owo_mux::render_target::MuxRenderTarget>(
    rt: &MuxRuntime<T, ManualClock, MockAudioBackend>,
    sid: &str,
) -> Option<SessionStatus> {
    rt.shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == sid)
        .map(|s| s.status)
}

fn link_of<T: owo_mux::render_target::MuxRenderTarget>(
    rt: &MuxRuntime<T, ManualClock, MockAudioBackend>,
    sid: &str,
) -> Option<(SessionLinkState, bool)> {
    rt.shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == sid)
        .map(|s| (s.link_state, s.is_disconnected()))
}

fn capture_png<T: owo_mux::render_target::MuxRenderTarget, C: owo_ctl::Clock>(
    rt: &mut MuxRuntime<T, C, MockAudioBackend>,
    path: &Path,
) -> TestResult<owo_ctl::CaptureResult> {
    let cap = rt.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(path.to_string_lossy().into_owned()),
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let bytes = fs::read(path)?;
    assert!(bytes.len() > 33, "PNG too small: {} bytes", bytes.len());
    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );
    Ok(cap)
}

#[test]
fn vt_osc_7501_7577_9_4_exposure_immediate_idle_done_and_error_vs_attention() -> TestResult {
    // 1. Direct GhosttyVt & TerminalSession verification: ProgramStatus, ProgressReport, SessionResume
    //    are NOT discarded by GhosttyVt::feed_bytes and are exposed via last_*() accessors.
    let mut vt = GhosttyVt::new(80, 24)?;
    let mut events = Vec::new();
    vt.feed_bytes(
        b"\x1b]7501;state=blocked:kind=auth:progress=35:app=pi:msg=TG9naW4gUmVxdWlyZWQ=\x07\
          \x1b]7577;app=pi:session_id=s-480:resume=tok_xyz\x07\
          \x1b]9;4;1;65\x07",
        FeedMode::Live,
        &mut events,
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgramStatus(p) if p.state == ProgramStatusState::Blocked && p.kind == ProgramStatusKind::Auth)));
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::SessionResume(r) if r.resume.as_deref() == Some("tok_xyz"))));
    assert!(events
        .iter()
        .any(|e| matches!(e, VtEvent::ProgressReport(p) if p.state == ProgressState::Set && p.progress == Some(65))));

    let mut screen = TerminalSession::new_empty("vt", 80, 24)?;
    screen.feed_bytes(
        b"\x1b]7501;state=blocked:kind=permission:progress=40:app=pi:msg=QXBwbHk/\x07\
          \x1b]7577;app=pi:resume=res_1\x07\
          \x1b]9;4;1;80\x07",
    );
    assert_eq!(
        screen
            .surface()
            .last_program_status()
            .map(|p| (p.state, p.kind, p.progress)),
        Some((
            ProgramStatusState::Blocked,
            ProgramStatusKind::Permission,
            Some(40)
        ))
    );
    assert_eq!(
        screen
            .with_vt(|vt| vt.last_progress())
            .and_then(|p| p.progress),
        Some(80)
    );
    assert_eq!(
        screen
            .surface()
            .last_session_resume()
            .and_then(|r| r.resume.as_deref()),
        Some("res_1")
    );

    // 2. Runtime propagation: immediate OSC 7501 idle/done (zero prompt_settle_ms lag),
    //    ProgramStatusState::Error -> SessionStatus::Error (distinct from NeedsAttention),
    //    and attention_kind / attention_message / progress / resume_id sync.
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?;
    rt.set_pty_prompt_settle_ms(5_000);
    let sid = rt.shell().left_rail().active_session_id().to_owned();
    let (host_stream, mut peer) = UnixStream::pair()?;
    rt.attach_live_pty(sid.clone(), host_stream)?;

    // Working + OSC 9;4 progress.
    peer.write_all(
        b"\x1b]7501;state=working:progress=45:app=pi\x07\x1b]7577;app=pi:resume=res_live\x07",
    )?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &sid), Some(SessionStatus::Running));
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.progress),
        Some(45)
    );
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.resume_id.as_deref()),
        Some("res_live")
    );

    // Explicit OSC 7501 `done` transitions IMMEDIATELY to Idle with quiet_ms == 0 (< 5000ms settle!).
    peer.write_all(b"\x1b]7501;state=done:app=pi\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &sid),
        Some(SessionStatus::Idle),
        "explicit OSC 7501 done must transition immediately without prompt_settle_ms lag"
    );

    // Working -> explicit OSC 7501 `idle` ALSO transitions immediately without prompt_settle_ms lag.
    peer.write_all(b"\x1b]7501;state=working:app=pi\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &sid), Some(SessionStatus::Running));
    peer.write_all(b"\x1b]7501;state=idle:app=pi\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &sid),
        Some(SessionStatus::Idle),
        "explicit OSC 7501 idle must transition immediately without prompt_settle_ms lag"
    );

    // Blocked with permission / question / auth propagates attention_kind + attention_message.
    for (kind_str, expected_kind) in [
        ("permission", OscProgramStatusKind::Permission),
        ("question", OscProgramStatusKind::Question),
        ("auth", OscProgramStatusKind::Auth),
    ] {
        let seq = format!("\x1b]7501;state=blocked:kind={kind_str}:msg=QXBwbHk/\x07");
        peer.write_all(seq.as_bytes())?;
        let _ = rt.poll_active_terminal()?;
        assert_eq!(status_of(&rt, &sid), Some(SessionStatus::NeedsAttention));
        let vt_meta = rt
            .shell()
            .session_vt_telemetry(&sid)
            .ok_or("expected session_vt_telemetry")?;
        assert_eq!(vt_meta.attention_kind, Some(expected_kind));
        assert_eq!(vt_meta.attention_message.as_deref(), Some("Apply?"));
    }

    // ProgramStatusState::Error -> SessionStatus::Error (distinct from NeedsAttention, stays Connected).
    peer.write_all(b"\x1b]7501;state=error:msg=QnVpbGQgZmFpbGVk\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &sid), Some(SessionStatus::Error));
    assert_eq!(
        link_of(&rt, &sid),
        Some((SessionLinkState::Connected, false))
    );
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.attention_message.as_deref()),
        Some("Build failed")
    );

    // OSC 9;4 fallback progress works when OSC 7501 has no progress, clears on `done` and `9;4;0`,
    // and OSC 7501 `clear` refreshes activity_signal even on `polled_bytes == 0` (`poll_live_data`).
    peer.write_all(b"\x1b]9;4;1;72\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.progress),
        Some(72)
    );
    peer.write_all(b"\x1b]7501;state=done\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.progress),
        None,
        "stale OSC 9;4 progress must not linger after OSC 7501 done"
    );
    peer.write_all(b"\x1b]7501;state=blocked:kind=permission\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &sid), Some(SessionStatus::NeedsAttention));
    rt.shell_mut()
        .terminal_mut()
        .feed_bytes(b"\x1b]7501;state=clear\x07\x1b]9;4;0\x07\x1b]7577;clear=1\x07");
    let _ = rt.poll_live_data();
    assert_ne!(
        status_of(&rt, &sid),
        Some(SessionStatus::NeedsAttention),
        "OSC 7501 clear must leave NeedsAttention even on polled_bytes == 0 sync"
    );
    assert!(rt.shell().session_vt_telemetry(&sid).is_none());

    Ok(())
}

#[test]
fn explicit_telemetry_retains_pi_across_poller_ticks_renders_monitor_tooltip_and_clears(
) -> TestResult {
    let root = std::env::temp_dir().join(format!("owo-480-monitor-cap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;

    let clock = ManualClock::new(20_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(root.clone()),
    )?
    .with_owo_home(root.clone());

    // Hydrate one local `generic_shell` (running `pi`) and one remote `generic_shell`.
    let ptyd_sessions = json!({
        "sessions": [
            {
                "session_id": "s-pi-local",
                "title": "pi-work",
                "host": "local",
                "workspace": "owo-core",
                "cwd": "/tmp",
                "live": true,
                "disconnected": false,
                "child_pid": 4242,
                "command": "/bin/zsh",
                "agent_profile": "generic_shell"
            },
            {
                "session_id": "s-remote-gen",
                "title": "ssh-pi",
                "host": "devbox",
                "workspace": "remote-repo",
                "cwd": "/srv/repo",
                "live": true,
                "disconnected": false,
                "child_pid": 9999,
                "command": "/bin/bash",
                "agent_profile": "generic_shell"
            }
        ]
    });
    assert!(rt.apply_live_ptyd_sessions(ptyd_sessions.as_object().ok_or("sessions map")?));

    // Apply `ptyd.telemetry` StateTable delta for BOTH local and remote sessions (even though
    // both started as `generic_shell`!).
    let telemetry_delta = json!({
        "service_id": "ptyd",
        "session_count": 2,
        "truncated": false,
        "sessions": {
            "s-pi-local": {
                "source": "explicit",
                "agent": "pi",
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "tokens": {
                    "input": 1200,
                    "output": 300,
                    "cache_read": 500,
                    "context_used": 6800,
                    "context_window": 10000
                },
                "cost_usd": 0.14,
                "status": "blocked",
                "attention_kind": "permission",
                "attention_message": "Run cargo test?",
                "progress": 55,
                "resume_id": "pi_res_480",
                "quota": {
                    "provider": "anthropic",
                    "five_h_pct": 28,
                    "seven_d_pct": 11
                },
                "updated_unix_ms": 1_800_000_000_100u64
            },
            "s-remote-gen": {
                "source": "explicit",
                "provider": "openai",
                "model": "gpt-5.4",
                "ctx_pct": 33,
                "cost_usd": 0.05,
                "status": "error",
                "attention_message": "Remote timeout",
                "updated_unix_ms": 1_800_000_000_100u64
            }
        }
    });
    rt.apply_state_delta(
        Some("ptyd"),
        "telemetry",
        false,
        telemetry_delta.as_object(),
    );

    // Invalid telemetry delta must fail closed and leave valid explicit state untouched.
    let bad_usage = json!({
        "service_id": "ptyd",
        "session_id": "s-pi-local",
        "ctx_pct": 101,
        "cost_usd": -2.0,
        "updated_unix_ms": 1_800_000_000_999u64
    });
    rt.apply_state_delta(Some("ptyd"), "usage", false, bad_usage.as_object());

    // Repeated LiveDataPoller ticks returning generic_shell + ctx_pct: None must NOT wipe
    // explicit ctx_pct, model, tokens, cost_usd, or downgrade `"pi"` -> `"generic_shell"`.
    for _ in 0..5 {
        clock.advance_ms(2_000);
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "s-pi-local".into(),
            agent_profile: "generic_shell".into(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: None,
        });
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "s-remote-gen".into(),
            agent_profile: "generic_shell".into(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: None,
        });
    }

    let pi_sess = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-pi-local")
        .ok_or("missing s-pi-local")?;
    assert_eq!(pi_sess.kind, SessionKind::agent("pi"));
    assert_eq!(pi_sess.ctx_pct, Some(68));
    assert_eq!(pi_sess.status, SessionStatus::NeedsAttention);

    let remote_sess = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-remote-gen")
        .ok_or("missing s-remote-gen")?;
    assert_eq!(remote_sess.ctx_pct, Some(33));
    assert_eq!(remote_sess.status, SessionStatus::Error);

    let pi_tele = rt
        .shell()
        .session_telemetry("s-pi-local")
        .ok_or("missing explicit telemetry")?;
    assert_eq!(pi_tele.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(pi_tele.cost_usd, Some(0.14));
    assert_eq!(
        pi_tele.tokens,
        Some(TokenUsage {
            input: Some(1200),
            output: Some(300),
            cache_read: Some(500),
            cache_write: None,
            context_used: Some(6800),
            context_window: Some(10000),
        })
    );

    // Variant #16 resting left-rail visual lock: unhovered scene has ZERO tooltip quads
    // and exact 62px session tile height.
    let (resting_scene, resting_rects) =
        rt.shell_mut()
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 25_000)?;
    assert!(
        !resting_scene
            .quads
            .iter()
            .any(|q| q.id == "session_telemetry_tooltip"),
        "resting unhovered left-rail must emit zero tooltip quads"
    );
    let pi_tile = resting_rects
        .iter()
        .find(|r| r.id == "session_tile_s-pi-local")
        .ok_or("missing session_tile_s-pi-local rect")?;
    assert!(
        (pi_tile.height - 62.0).abs() < 0.01,
        "expected 62px tile, got {}",
        pi_tile.height
    );

    // Hovering `session_tile_s-pi-local` renders non-hit-blocking Z_POPOVER tooltip with
    // model, CTX, cost_usd, token breakdown, progress, and attention message.
    let hover_x = pi_tile.x + pi_tile.width * 0.5;
    let hover_y = pi_tile.y + pi_tile.height * 0.5;
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove {
            x: hover_x,
            y: hover_y,
        }],
        extra: Map::new(),
    })?;
    let (hover_scene, hover_rects) =
        rt.shell_mut()
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 25_100)?;
    let tip_quad = hover_scene
        .quads
        .iter()
        .find(|q| q.id == "session_telemetry_tooltip")
        .ok_or("expected session_telemetry_tooltip on hover")?;
    assert_eq!(tip_quad.z_layer, Z_POPOVER);
    assert!(
        tip_quad.x >= pi_tile.x + pi_tile.width,
        "tooltip must sit to the right of session_tile without overlapping it"
    );
    assert!(
        tip_quad.x + tip_quad.width <= f64::from(DEFAULT_CAPTURE_WIDTH)
            && tip_quad.y + tip_quad.height <= f64::from(DEFAULT_CAPTURE_HEIGHT),
        "tooltip must stay within viewport bounds"
    );
    for t in hover_scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("session_tooltip_line_"))
    {
        assert!(
            t.x >= tip_quad.x
                && t.x + t.width <= tip_quad.x + tip_quad.width
                && t.y >= tip_quad.y
                && t.y + t.height <= tip_quad.y + tip_quad.height,
            "tooltip text {} must fit within tooltip quad",
            t.id
        );
    }
    assert!(
        !hover_rects
            .iter()
            .any(|r| r.id == "session_telemetry_tooltip"),
        "session tooltip must be non-hit-blocking"
    );
    let tip_texts: String = hover_scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("session_tooltip_line_"))
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tip_texts.contains("claude-sonnet-4-6"), "{tip_texts}");
    assert!(tip_texts.contains("CTX 68%"), "{tip_texts}");
    assert!(tip_texts.contains("$0.14"), "{tip_texts}");
    assert!(tip_texts.contains("2k tok"), "{tip_texts}");
    assert!(
        tip_texts.contains("[permission] Run cargo test?"),
        "{tip_texts}"
    );

    // Open Monitor (`⌘M`) via real shortcut injection and prove headless `mux.capture` renders live explicit telemetry.
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "m".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Map::new(),
    })?;
    assert_eq!(rt.shell().monitor_wire().mode(), MonitorOverlay::Monitor);
    let live_png_path = root.join("monitor-live.png");
    let _cap_live = capture_png(&mut rt, &live_png_path)?;
    let (mon_live_scene, _) =
        rt.shell_mut()
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 25_200)?;
    let pace_quad = mon_live_scene
        .quads
        .iter()
        .find(|q| q.id == "monitor_pace_sec")
        .ok_or("Monitor must render monitor_pace_sec when explicit telemetry is active")?;
    for dt in mon_live_scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("monitor_tele_detail_"))
    {
        assert!(
            dt.x >= pace_quad.x
                && dt.y >= pace_quad.y
                && dt.y + dt.height <= pace_quad.y + pace_quad.height,
            "monitor detail text {} must fit inside monitor_pace_sec",
            dt.id
        );
    }
    let mon_texts: String = mon_live_scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("monitor_pace_") || t.id.starts_with("monitor_tele_detail_"))
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(mon_texts.contains("68%"), "{mon_texts}");
    assert!(mon_texts.contains("claude-sonnet-4-6"), "{mon_texts}");
    assert!(mon_texts.contains("$0.14"), "{mon_texts}");
    assert!(mon_texts.contains("2k tok"), "{mon_texts}");
    assert!(mon_texts.contains("progress 55%"), "{mon_texts}");
    assert!(
        mon_texts.contains("[permission] Run cargo test?"),
        "{mon_texts}"
    );

    // Send explicit clear (`ptyd.telemetry` empty + `ptyd.usage` `clear: true`) and prove
    // Monitor (`⌘M`) clears cleanly in headless `mux.capture`!
    let clear_telemetry = json!({
        "service_id": "ptyd",
        "session_count": 0,
        "truncated": false,
        "sessions": {}
    });
    let clear_usage = json!({
        "service_id": "ptyd",
        "source": "explicit",
        "clear": true,
        "session_id": null,
        "ctx_pct": null,
        "updated_unix_ms": 1_800_000_000_500u64
    });
    rt.apply_state_delta(
        Some("ptyd"),
        "telemetry",
        false,
        clear_telemetry.as_object(),
    );
    rt.apply_state_delta(Some("ptyd"), "usage", false, clear_usage.as_object());

    let cleared_png_path = root.join("monitor-cleared.png");
    let _cap_cleared = capture_png(&mut rt, &cleared_png_path)?;
    assert_ne!(
        fs::read(&live_png_path)?,
        fs::read(&cleared_png_path)?,
        "headless mux.capture PNG must visually change when explicit telemetry clears"
    );
    let (mon_cleared_scene, _) =
        rt.shell_mut()
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 25_300)?;
    assert!(!rt.shell().has_explicit_session_telemetry("s-pi-local"));
    assert!(!rt.shell().monitor_wire().snapshot().has_agent_telemetry);
    assert!(
        !mon_cleared_scene
            .quads
            .iter()
            .any(|q| q.id == "monitor_pace_sec"),
        "Monitor must omit monitor_pace_sec after explicit clear: true"
    );

    // After clear: true, legacy Layer B fallback resumes cleanly for the session.
    rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
        session_id: "s-pi-local".into(),
        agent_profile: "claude".into(),
        ctx_pct: Some(42),
        model: None,
        quota: None,
        live_cwd: None,
    });
    assert_eq!(
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-pi-local")
            .and_then(|s| s.ctx_pct),
        Some(42),
        "legacy Layer B fallback must resume after explicit clear: true"
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn ptyd_usage_truncation_validation_session_switch_lifecycle_and_sanitization_edge_cases(
) -> TestResult {
    // 1. Sanitization & cost formatting invariants.
    assert_eq!(sanitize_telemetry_display("abcde f", 5).chars().count(), 5);
    assert_eq!(sanitize_telemetry_display("abcde f", 5), "abcd…");
    assert_eq!(sanitize_telemetry_display("abcd ", 5), "abcd");
    assert_eq!(sanitize_telemetry_display("a b", 1).chars().count(), 1);
    assert_eq!(
        sanitize_telemetry_display("Allow\nrm -rf /", 64),
        "Allow rm -rf /"
    );
    assert_eq!(sanitize_telemetry_display("hi\u{202E}\x07ok", 64), "hiok");
    assert_eq!(format_cost_usd(-0.0), Some("$0.00".to_owned()));
    assert_eq!(format_cost_usd(f64::NAN), None);
    assert_eq!(format_cost_usd(-1.0), None);

    // 2. Model-only tooltip must not be suppressed.
    let sample_sess = SessionItem {
        id: "s-model".into(),
        name: "work".into(),
        folder: String::new(),
        host: "local".into(),
        workspace: "repo".into(),
        agent_type: "pi".into(),
        kind: SessionKind::agent("pi"),
        status: SessionStatus::Idle,
        link_state: SessionLinkState::Connected,
        disconnected: false,
        ctx_pct: None,
        buddy_id: "owo_bot".into(),
        hat: BuddyHat::None,
        accessory: BuddyAccessory::None,
        dynamic_title: None,
        title_pinned: false,
    };
    let model_only = SessionTelemetry {
        agent: Some("pi".into()),
        model: Some("claude-sonnet-4-6".into()),
        ..SessionTelemetry::default()
    };
    let lines = format_session_telemetry_tooltip_lines(&sample_sess, Some(&model_only), None);
    assert_eq!(lines, vec!["PI · claude-sonnet-4-6".to_owned()]);

    // 3. Runtime edge cases: standalone ptyd.usage, ctx_pct: null without token resurrection,
    //    multi-session clear: true, truncated: true, invalid preservation, stats.* non-overwrite,
    //    and session switching (explicit -> plain shell -> remote explicit).
    let root = std::env::temp_dir().join(format!("owo-480-edge-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;

    let clock = ManualClock::new(40_000);
    let mut rt = MuxRuntime::new_live(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(root.clone()),
    )?;
    let ptyd_sessions = json!({
        "sessions": [
            { "session_id": "s1", "title": "s1", "host": "local", "workspace": "w1", "cwd": "/tmp", "live": true, "disconnected": false, "agent_profile": "generic_shell" },
            { "session_id": "s2", "title": "s2", "host": "devbox", "workspace": "w2", "cwd": "/srv", "live": true, "disconnected": false, "agent_profile": "generic_shell" },
            { "session_id": "s-plain", "title": "plain", "host": "local", "workspace": "w3", "cwd": "/tmp", "live": true, "disconnected": false, "agent_profile": "generic_shell" }
        ]
    });
    assert!(rt.apply_live_ptyd_sessions(ptyd_sessions.as_object().ok_or("sessions")?));

    // Standalone ptyd.usage happy path sets ctx_pct, model, cost_usd, tokens, quota.
    let usage1 = json!({
        "service_id": "ptyd",
        "source": "explicit",
        "session_id": "s1",
        "agent": "pi",
        "provider": "anthropic",
        "model": "claude-sonnet-4-6",
        "ctx_pct": 42,
        "tokens": { "input": 1000, "output": 200, "context_used": 4200, "context_window": 10000 },
        "cost_usd": 0.12,
        "window_5h_pct": 25,
        "window_7d_pct": 10,
        "status": "working",
        "updated_unix_ms": 1000
    });
    rt.apply_state_delta(Some("ptyd"), "usage", false, usage1.as_object());
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(42)
    );
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.cost_usd),
        Some(0.12)
    );

    // Negative trust-boundary payloads fail closed without mutating valid state.
    for bad in [
        json!({ "session_id": "s1", "window_5h_pct": 300, "updated_unix_ms": 2000 }),
        json!({ "session_id": "s1", "status": "bogus", "updated_unix_ms": 2000 }),
        json!({ "session_id": "s1", "updated_unix_ms": "bad", "ctx_pct": 10 }),
    ] {
        rt.apply_state_delta(Some("ptyd"), "usage", false, bad.as_object());
    }
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(42)
    );

    // `ptyd.usage` `{ ctx_pct: null }` clears `ctx_pct` without stale tokens resurrecting it!
    let usage_null_ctx = json!({
        "service_id": "ptyd",
        "source": "explicit",
        "session_id": "s1",
        "agent": "pi",
        "model": "claude-sonnet-4-6",
        "ctx_pct": null,
        "updated_unix_ms": 2000
    });
    rt.apply_state_delta(Some("ptyd"), "usage", false, usage_null_ctx.as_object());
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        None,
        "ctx_pct: null must not be resurrected by stale tokens"
    );

    // `stats.*` delta must not overwrite or resurrect explicit session ctx_pct.
    let stats_delta = json!({ "session_id": "s1", "ctx_pct": 88 });
    rt.apply_state_delta(Some("stats"), "stats.card", false, stats_delta.as_object());
    assert_eq!(rt.shell().telemetry().ctx_pct, None);

    // Populate both s1 and s2 via ptyd.telemetry; truncated: true preserves omitted sessions,
    // and malformed entry / missing sessions fails closed without wiping valid state.
    let tele_both = json!({
        "service_id": "ptyd",
        "session_count": 2,
        "truncated": false,
        "sessions": {
            "s1": { "source": "explicit", "agent": "pi", "ctx_pct": 55, "updated_unix_ms": 3000 },
            "s2": { "source": "explicit", "agent": "pi", "model": "gpt-5.4", "ctx_pct": 33, "updated_unix_ms": 3000 }
        }
    });
    rt.apply_state_delta(Some("ptyd"), "telemetry", false, tele_both.as_object());
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(55)
    );
    assert_eq!(
        rt.shell().session_telemetry("s2").and_then(|t| t.ctx_pct),
        Some(33)
    );

    let tele_truncated = json!({
        "service_id": "ptyd",
        "session_count": 2,
        "truncated": true,
        "sessions": {
            "s1": { "source": "explicit", "agent": "pi", "ctx_pct": 56, "updated_unix_ms": 3500 }
        }
    });
    rt.apply_state_delta(Some("ptyd"), "telemetry", false, tele_truncated.as_object());
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(56)
    );
    assert_eq!(
        rt.shell().session_telemetry("s2").and_then(|t| t.ctx_pct),
        Some(33)
    );

    let tele_bad_entry = json!({
        "service_id": "ptyd",
        "session_count": 2,
        "truncated": false,
        "sessions": {
            "s1": { "source": "explicit", "ctx_pct": 150, "updated_unix_ms": 4000 },
            "s2": { "source": "explicit", "agent": "pi", "model": "gpt-5.4", "ctx_pct": 33, "updated_unix_ms": 3000 }
        }
    });
    rt.apply_state_delta(Some("ptyd"), "telemetry", false, tele_bad_entry.as_object());
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(56),
        "invalid telemetry entry must preserve prior valid telemetry"
    );
    let tele_missing_sessions = json!({ "service_id": "ptyd", "truncated": false });
    rt.apply_state_delta(
        Some("ptyd"),
        "telemetry",
        false,
        tele_missing_sessions.as_object(),
    );
    assert_eq!(
        rt.shell().session_telemetry("s1").and_then(|t| t.ctx_pct),
        Some(56)
    );

    // Session switch: s1 (explicit) -> s-plain (clears Monitor + plain-shell hover emits 0 tooltip) -> s2 (remote explicit).
    assert!(rt.shell_mut().left_rail_mut().select_session("s-plain"));
    rt.shell_mut().sync_active_agent_telemetry();
    assert!(!rt.shell().monitor_wire().snapshot().has_agent_telemetry);
    assert!(rt.shell_mut().left_rail_mut().select_session("s2"));
    rt.shell_mut().sync_active_agent_telemetry();
    assert_eq!(rt.shell().monitor_wire().snapshot().ctx_pct, Some(33));
    assert_eq!(
        rt.shell().monitor_wire().snapshot().model.as_deref(),
        Some("gpt-5.4")
    );

    // Multi-session `ptyd.usage { clear: true, session_id: null }` clears ALL explicit sessions.
    let clear_all_usage =
        json!({ "service_id": "ptyd", "clear": true, "session_id": null, "ctx_pct": null });
    rt.apply_state_delta(Some("ptyd"), "usage", false, clear_all_usage.as_object());
    assert!(!rt.shell().has_explicit_session_telemetry("s1"));
    assert!(!rt.shell().has_explicit_session_telemetry("s2"));

    // Lifecycle: rekey_session_id migrates both maps; non-live shell clears Monitor detail fields.
    let mut non_live = BoringShell::new();
    let sid0 = non_live.left_rail().active_session_id().to_owned();
    non_live.set_session_explicit_telemetry(&sid0, model_only);
    non_live.set_session_vt_telemetry(
        &sid0,
        SessionVtTelemetry {
            progress: Some(70),
            ..SessionVtTelemetry::default()
        },
    );
    assert!(non_live.rekey_session_id(&sid0, "s-rekeyed"));
    assert!(!non_live.has_explicit_session_telemetry(&sid0));
    assert!(non_live.has_explicit_session_telemetry("s-rekeyed"));
    assert_eq!(
        non_live
            .session_vt_telemetry("s-rekeyed")
            .and_then(|v| v.progress),
        Some(70)
    );
    assert!(non_live.clear_session_explicit_telemetry("s-rekeyed"));
    assert!(non_live.set_session_vt_telemetry("s-rekeyed", SessionVtTelemetry::default()));
    assert_eq!(non_live.monitor_wire().snapshot().model, None);
    assert_eq!(non_live.monitor_wire().snapshot().progress, None);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ParityEntry {
    Cli,
    Mcp,
}

#[test]
fn tier5_isolated_hub_cli_mcp_and_mux_telemetry_parity() -> TestResult {
    for (label, entry) in [("cli", ParityEntry::Cli), ("mcp", ParityEntry::Mcp)] {
        let root_guard = FixtureTempDir::new(&format!("owo-480-t5-{label}"))?;
        let root = root_guard.path().to_path_buf();
        let hub_dir = root.join("hub");
        let ptyd_dir = root.join("ptyd");
        fs::create_dir_all(&hub_dir)?;
        fs::create_dir_all(&ptyd_dir)?;

        let hub = IsolatedHub::start_in_dir(&hub_dir)?;
        let socket = hub.socket().to_path_buf();
        let mut ptyd = PtydDaemon::start(
            socket.clone(),
            PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
        )?;
        until("ptyd connected", || Ok(ptyd.is_connected()))?;

        // Create a real generic `/bin/sh` PTY session (`GenericShellProfile`).
        let mut rpc = hub.connect_client()?;
        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_create",
            serde_json::from_value(json!({
                "session_id": "t5-pi-mux",
                "title": "Pi Parity",
                "program": "/bin/sh",
                "spawn_pty": true
            }))?,
            None,
        )?;

        // Start a live `MuxControlFixture` connected to the isolated `owod.sock`!
        let fixture = MuxControlFixture::builder(format!("owo-480-t5-{label}-mux"))
            .attach_to_hub(&hub)
            .use_live_host_probe()
            .initial_cwd(root.clone())
            .spawn()?;
        let runtime = Arc::clone(fixture.controller());

        let outcome = (|| -> TestResult {
            // Wait for Mux to hydrate `t5-pi-mux` from `owo-ptyd`.
            until("mux hydrate t5-pi-mux", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime();
                Ok(guard
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == "t5-pi-mux"))
            })?;

            // Patch explicit telemetry via CLI or MCP (`ptyd.session_telemetry`).
            let reply = match entry {
                ParityEntry::Cli => invoke_cli_on_socket(
                    &socket,
                    "ptyd",
                    "session_telemetry",
                    json!({
                        "session_id": "t5-pi-mux",
                        "agent": "pi",
                        "provider": "anthropic",
                        "model": "claude-sonnet-4-6",
                        "tokens": { "input": 1000, "output": 250, "context_used": 6100, "context_window": 10000 },
                        "cost_usd": 0.19,
                        "status": "blocked",
                        "attention_kind": "question",
                        "attention_message": "Deploy canary?",
                        "progress": 61,
                        "quota": { "provider": "anthropic", "five_h_pct": 24, "seven_d_pct": 14 }
                    }),
                )?,
                ParityEntry::Mcp => invoke_mcp_on_socket(
                    &socket,
                    "ptyd",
                    "session_telemetry",
                    json!({
                        "session_id": "t5-pi-mux",
                        "agent": "pi",
                        "provider": "anthropic",
                        "model": "claude-sonnet-4-6",
                        "tokens": { "input": 1000, "output": 250, "context_used": 6100, "context_window": 10000 },
                        "cost_usd": 0.19,
                        "status": "blocked",
                        "attention_kind": "question",
                        "attention_message": "Deploy canary?",
                        "progress": 61,
                        "quota": { "provider": "anthropic", "five_h_pct": 24, "seven_d_pct": 14 }
                    }),
                )?,
            };
            assert_eq!(reply["cleared"], json!(false), "{reply}");

            // Wait for live MuxRuntime to receive `state.delta` (`ptyd.telemetry` / `ptyd.usage`).
            until("mux receive ptyd.telemetry ctx_pct=61", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime();
                Ok(guard
                    .shell()
                    .session_telemetry("t5-pi-mux")
                    .and_then(|t| t.ctx_pct)
                    == Some(61))
            })?;

            // Repeated LiveDataPoller ticks must NOT clear ctx_pct or downgrade `"pi"`.
            // Also inject live host CPU (P/E clusters), RAM, and SSD metrics to prove host
            // telemetry renders in Cmd+M System Monitor while remaining absent from bottom bar.
            {
                let mut guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime_mut();
                guard.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
                    session_id: "t5-pi-mux".into(),
                    agent_profile: "generic_shell".into(),
                    ctx_pct: None,
                    model: None,
                    quota: None,
                    live_cwd: None,
                });
                guard.apply_live_data_update(LiveDataUpdate::SystemMetrics {
                    cpu: Some(owo_mux::live_data::CpuSample {
                        overall_pct: 33,
                        per_core: vec![64, 64, 64, 64, 12, 12, 12, 12, 12, 12, 12, 12],
                        p_core_count: 8,
                        e_core_count: 4,
                        p_core_pct: Some(12),
                        e_core_pct: Some(64),
                    }),
                    memory: Some(owo_mux::live_data::MemorySample {
                        used_pct: 52,
                        active_gb: 12.0,
                        wired_gb: 3.0,
                        cached_gb: 1.6,
                        total_gb: 32.0,
                    }),
                    volumes: Some(owo_mux::live_data::VolumesSample {
                        sys_ssd_used_gb: 410.0,
                        sys_ssd_total_gb: 1_000.0,
                        ssd_used_pct: 41,
                        ext_ssd_name: None,
                        ext_ssd_used_gb: 0.0,
                        ext_ssd_total_tb: 0.0,
                    }),
                });
            }
            let assert_live_host_monitor = |scene: &owo_mux::render_target::RenderScene,
                                            stage: &str| {
                assert!(
                    scene
                        .texts
                        .iter()
                        .any(|t| t.text == "P:12% E:64% | 12 CORES"),
                    "{label} ({stage}): Monitor must render live P/E cluster CPU header"
                );
                assert_eq!(
                    scene
                        .quads
                        .iter()
                        .filter(|q| q.id.starts_with("monitor_modal_core_fill_"))
                        .count(),
                    12,
                    "{label} ({stage}): Monitor must render all 12 per-core CPU bars"
                );
                assert!(
                    scene
                        .texts
                        .iter()
                        .any(|t| t.id == "monitor_ram_val" && t.text == "16.6 / 32 GB"),
                    "{label} ({stage}): Monitor must render live RAM value 16.6 / 32 GB"
                );
                for qid in [
                    "monitor_modal_ram_active",
                    "monitor_modal_ram_wired",
                    "monitor_modal_ram_cached",
                ] {
                    assert!(
                        scene.quads.iter().any(|q| q.id == qid),
                        "{label} ({stage}): Monitor must render stacked RAM quad {qid}"
                    );
                }
                assert!(
                    scene
                        .texts
                        .iter()
                        .any(|t| t.id == "monitor_ssd_lbl_1" && t.text == "System SSD")
                        && scene
                            .texts
                            .iter()
                            .any(|t| t.id == "monitor_ssd_val_1" && t.text == "410 / 1000 GB")
                        && scene.quads.iter().any(|q| q.id == "monitor_ssd_fill_1"),
                    "{label} ({stage}): Monitor must render live System SSD value and fill"
                );
            };
            {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                assert_eq!(
                    guard.runtime().shell().monitor_wire().mode(),
                    MonitorOverlay::Closed,
                    "{label}: Monitor must start Closed before clicking telemetry_bar"
                );
            }
            // Open Monitor by clicking `telemetry_bar` through `mux.inject` (CLI/MCP parity),
            // proving the 30px bottom context bar hit rect stays intact and opens Cmd+M.
            let click_bar = json!({
                "surface": "mux",
                "events": [serde_json::to_value(InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("telemetry_bar".into()),
                    meta: false,
                })?]
            });
            let _ = match entry {
                ParityEntry::Cli => invoke_cli_on_socket(&socket, "mux", "inject", click_bar.clone())?,
                ParityEntry::Mcp => invoke_mcp_on_socket(&socket, "mux", "inject", click_bar.clone())?,
            };
            let cap_live = fixture.capture(Some(&root.join(format!("t5-{label}-live.png"))), true)?;
            let cap_rects = cap_live["layout_rects"]
                .as_array()
                .ok_or("expected layout_rects in mux.capture")?;
            assert!(
                cap_rects.iter().any(|r| r["id"] == json!("telemetry_bar")),
                "{label}: mux.capture must expose telemetry_bar hit rect"
            );
            {
                let mut guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime_mut();
                assert_eq!(guard.shell().monitor_wire().mode(), MonitorOverlay::Monitor);
                let (scene, _) = guard.build_scene(
                    DEFAULT_CAPTURE_WIDTH,
                    DEFAULT_CAPTURE_HEIGHT,
                    1.0,
                )?;
                let bottom_bar_labels: Vec<&str> = scene
                    .texts
                    .iter()
                    .filter(|t| t.id.starts_with("telemetry_label_"))
                    .map(|t| t.text.as_str())
                    .collect();
                assert_eq!(
                    bottom_bar_labels,
                    vec!["CTX", "5H", "7D"],
                    "{label}: bottom bar on active agent session must emit only CTX/5H/7D (zero CPU/RAM/SSD)"
                );
                assert_live_host_monitor(&scene, "agent click telemetry_bar");
                let texts: String = scene
                    .texts
                    .iter()
                    .filter(|t| {
                        t.id.starts_with("monitor_pace_")
                            || t.id.starts_with("monitor_tele_detail_")
                    })
                    .map(|t| t.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(texts.contains("61%"), "{label}: {texts}");
                assert!(texts.contains("claude-sonnet-4-6"), "{label}: {texts}");
                assert!(texts.contains("$0.19"), "{label}: {texts}");
                assert!(texts.contains("1.2k tok"), "{label}: {texts}");
                assert!(
                    texts.contains("[question] Deploy canary?"),
                    "{label}: {texts}"
                );
                let sess = guard
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .find(|s| s.id == "t5-pi-mux")
                    .ok_or("missing session")?;
                assert_eq!(sess.kind, SessionKind::agent("pi"));
                assert_eq!(sess.status, SessionStatus::NeedsAttention);
            }

            // Clear via CLI or MCP (`clear: true`), close Monitor, and re-click the 0-gauge
            // `telemetry_bar` via CLI/MCP `mux.inject` to prove the clean shell bottom bar still
            // opens `⌘M` System Monitor with live CPU/RAM/SSD while omitting agent gauges.
            let cleared = match entry {
                ParityEntry::Cli => invoke_cli_on_socket(
                    &socket,
                    "ptyd",
                    "session_telemetry",
                    json!({ "session_id": "t5-pi-mux", "clear": true }),
                )?,
                ParityEntry::Mcp => invoke_mcp_on_socket(
                    &socket,
                    "ptyd",
                    "session_telemetry",
                    json!({ "session_id": "t5-pi-mux", "clear": true }),
                )?,
            };
            assert_eq!(cleared["cleared"], json!(true), "{cleared}");

            until("mux clear explicit telemetry", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime();
                Ok(!guard.shell().has_explicit_session_telemetry("t5-pi-mux"))
            })?;

            // Close Monitor via Esc, verify Closed, then re-open by clicking the 0-gauge bar.
            let press_esc = json!({
                "surface": "mux",
                "events": [serde_json::to_value(InjectEvent::KeyTap {
                    key: "Escape".into(),
                    modifiers: Vec::new(),
                    count: 1,
                })?]
            });
            let _ = match entry {
                ParityEntry::Cli => invoke_cli_on_socket(&socket, "mux", "inject", press_esc)?,
                ParityEntry::Mcp => invoke_mcp_on_socket(&socket, "mux", "inject", press_esc)?,
            };
            {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                assert_eq!(
                    guard.runtime().shell().monitor_wire().mode(),
                    MonitorOverlay::Closed,
                    "{label}: Esc must close Monitor before testing 0-gauge telemetry_bar click"
                );
            }
            let _ = match entry {
                ParityEntry::Cli => invoke_cli_on_socket(&socket, "mux", "inject", click_bar)?,
                ParityEntry::Mcp => invoke_mcp_on_socket(&socket, "mux", "inject", click_bar)?,
            };

            let _ = fixture.capture(Some(&root.join(format!("t5-{label}-cleared.png"))), true)?;
            {
                let mut guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let guard = guard.runtime_mut();
                assert_eq!(
                    guard.shell().monitor_wire().mode(),
                    MonitorOverlay::Monitor,
                    "{label}: clicking 0-gauge telemetry_bar must reopen Cmd+M System Monitor"
                );
                let (scene, rects) = guard.build_scene(
                    DEFAULT_CAPTURE_WIDTH,
                    DEFAULT_CAPTURE_HEIGHT,
                    1.0,
                )?;
                assert!(!guard.shell().monitor_wire().snapshot().has_agent_telemetry);
                assert!(
                    !scene.quads.iter().any(|q| q.id == "monitor_pace_sec"),
                    "{label}: Monitor must clear monitor_pace_sec on clear: true"
                );
                let cleared_bar_labels: Vec<&str> = scene
                    .texts
                    .iter()
                    .filter(|t| t.id.starts_with("telemetry_label_"))
                    .map(|t| t.text.as_str())
                    .collect();
                assert!(
                    cleared_bar_labels.is_empty(),
                    "{label}: bottom bar after clear must emit 0 gauges (no CPU/RAM/SSD), got {cleared_bar_labels:?}"
                );
                assert!(
                    scene.quads.iter().any(|q| q.id == "telemetry_bar")
                        && rects.iter().any(|r| r.id == "telemetry_bar"),
                    "{label}: bottom bar after clear must keep telemetry_bar frame + hit rect"
                );
                assert_live_host_monitor(&scene, "0-gauge bar click telemetry_bar");
            }

            Ok(())
        })();

        let shutdown_res = fixture.shutdown();
        ptyd.stop();
        shutdown_res?;
        outcome?;
    }
    Ok(())
}
