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

use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::agent_profile::{OscProgramStatusKind, TokenUsage};
use owo_ctl::{CaptureRequest, InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::left_rail::{SessionKind, SessionLinkState, SessionStatus};
use owo_mux::live_data::LiveDataUpdate;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{
    MetalOffscreenTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, Z_POPOVER,
};
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::terminal_pane::{
    ProgramStatusKind, ProgramStatusState, ProgressState, Vt100Screen,
};
use owo_mux::terminal_vt::{FeedMode, GhosttyVt, TerminalVt, VtEvent};
use owo_mux::{DisplayMode, MonitorOverlay};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const LIMIT: Duration = Duration::from_secs(5);

fn until(label: &str, mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + LIMIT;
    while !ready()? {
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for: {label}").into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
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
    // 1. Direct GhosttyVt & Vt100Screen verification: ProgramStatus, ProgressReport, SessionResume
    //    are NOT discarded by TerminalVt::feed_bytes and are exposed via last_*() accessors.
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

    let mut screen = Vt100Screen::new(80, 24)?;
    screen.feed_bytes(
        b"\x1b]7501;state=blocked:kind=permission:progress=40:app=pi:msg=QXBwbHk/\x07\
          \x1b]7577;app=pi:resume=res_1\x07\
          \x1b]9;4;1;80\x07",
    );
    assert_eq!(
        screen.last_program_status().map(|p| (p.state, p.kind, p.progress)),
        Some((ProgramStatusState::Blocked, ProgramStatusKind::Permission, Some(40)))
    );
    assert_eq!(
        screen.last_progress().and_then(|p| p.progress),
        Some(80)
    );
    assert_eq!(
        screen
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
        true,
    )?;
    rt.set_pty_prompt_settle_ms(5_000);
    let sid = rt.shell().left_rail().active_session_id().to_owned();
    let (host_stream, mut peer) = UnixStream::pair()?;
    rt.attach_live_pty(sid.clone(), host_stream)?;

    // Working + OSC 9;4 progress.
    peer.write_all(b"\x1b]7501;state=working:progress=45:app=pi\x07\x1b]7577;app=pi:resume=res_live\x07")?;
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
    assert_eq!(link_of(&rt, &sid), Some((SessionLinkState::Connected, false)));
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.attention_message.as_deref()),
        Some("Build failed")
    );

    // OSC 9;4 fallback progress works when OSC 7501 has no progress, and clears on `9;4;0`.
    peer.write_all(b"\x1b]9;4;1;72\x07")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        rt.shell()
            .session_vt_telemetry(&sid)
            .and_then(|v| v.progress),
        Some(72)
    );
    peer.write_all(b"\x1b]9;4;0\x07\x1b]7501;state=clear\x07\x1b]7577;clear=1\x07")?;
    let _ = rt.poll_active_terminal()?;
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
        true,
        Some(root.clone()),
    )?;
    rt.shell_mut().set_display_mode(DisplayMode::Boring);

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
    assert!((pi_tile.height - 62.0).abs() < 0.01, "expected 62px tile, got {}", pi_tile.height);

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
    assert!(tip_texts.contains("[permission] Run cargo test?"), "{tip_texts}");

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
    let _cap_live = capture_png(&mut rt, &root.join("monitor-live.png"))?;
    let (mon_live_scene, _) =
        rt.shell_mut()
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 25_200)?;
    assert!(
        mon_live_scene.quads.iter().any(|q| q.id == "monitor_pace_sec"),
        "Monitor must render monitor_pace_sec when explicit telemetry is active"
    );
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
    assert!(mon_texts.contains("[permission] Run cargo test?"), "{mon_texts}");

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

    let _cap_cleared = capture_png(&mut rt, &root.join("monitor-cleared.png"))?;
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

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ParityEntry {
    Cli,
    Mcp,
}

fn invoke_ptyd_telemetry(entry: ParityEntry, socket: &Path, input: Value) -> TestResult<Value> {
    match entry {
        ParityEntry::Cli => {
            let owo_cli::Route::ServiceCall {
                service,
                action,
                args,
            } = owo_cli::parse_route(&["ptyd", "session_telemetry", "--json", &input.to_string()])
            else {
                return Err("CLI no longer routes ptyd session_telemetry".into());
            };
            let args = parse_service_call_arguments(&service, &action, &args)?;
            let mut cli = RpcClient::connect(socket, LIMIT)?;
            Ok(Value::Object(
                cli.dispatch_dynamic(&service, &action, args, None)?,
            ))
        }
        ParityEntry::Mcp => {
            let request = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "owo_ptyd_session_telemetry",
                    "arguments": input
                }
            });
            let mut mcp = McpServer::new(RpcClient::connect(socket, LIMIT)?);
            let mut bytes = Vec::new();
            mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
            let lines = String::from_utf8(bytes)?;
            let resp: Value = lines
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v["id"] == 1)
                .ok_or("missing MCP response")?;
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .ok_or("missing MCP content text")?;
            Ok(serde_json::from_str(text)?)
        }
    }
}

#[test]
fn tier5_isolated_hub_cli_mcp_and_mux_telemetry_parity() -> TestResult {
    for (label, entry) in [("cli", ParityEntry::Cli), ("mcp", ParityEntry::Mcp)] {
        let root = std::env::temp_dir().join(format!(
            "owo-480-t5-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let socket = root.join("owod.sock");
        let hub_dir = root.join("hub");
        let ptyd_dir = root.join("ptyd");
        fs::create_dir_all(&hub_dir)?;
        fs::create_dir_all(&ptyd_dir)?;

        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
        let mut ptyd = PtydDaemon::start(
            socket.clone(),
            PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
        )?;
        until("ptyd connected", || Ok(ptyd.is_connected()))?;

        // Create a real generic `/bin/sh` PTY session (`GenericShellProfile`).
        let mut rpc = RpcClient::connect(&socket, LIMIT)?;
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

        // Start a live `MuxRuntime` connected to the isolated `owod.sock`!
        let runtime = Arc::new(Mutex::new(
            MuxRuntime::new_live(
                UptimeClock::new(),
                SceneRasterTarget::new()?,
                MockAudioBackend::new(),
                true,
                Some(root.clone()),
            )?
            .with_owo_home(root.clone()),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let mux_thread = {
            let sock = socket.clone();
            let rt = Arc::clone(&runtime);
            let stop_flag = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&sock, rt, stop_flag))
        };

        let outcome = (|| -> TestResult {
            // Wait for Mux to hydrate `t5-pi-mux` from `owo-ptyd`.
            until("mux hydrate t5-pi-mux", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                Ok(guard
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == "t5-pi-mux"))
            })?;

            // Patch explicit telemetry via CLI or MCP (`ptyd.session_telemetry`).
            let reply = invoke_ptyd_telemetry(
                entry,
                &socket,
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
            )?;
            assert_eq!(reply["cleared"], json!(false), "{reply}");

            // Wait for live MuxRuntime to receive `state.delta` (`ptyd.telemetry` / `ptyd.usage`).
            until("mux receive ptyd.telemetry ctx_pct=61", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                Ok(guard
                    .shell()
                    .session_telemetry("t5-pi-mux")
                    .and_then(|t| t.ctx_pct)
                    == Some(61))
            })?;

            // Repeated LiveDataPoller ticks must NOT clear ctx_pct or downgrade `"pi"`.
            {
                let mut guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                guard.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
                    session_id: "t5-pi-mux".into(),
                    agent_profile: "generic_shell".into(),
                    ctx_pct: None,
                    model: None,
                    quota: None,
                    live_cwd: None,
                });
                let _ = guard.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::KeyTap {
                        key: "m".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }],
                    extra: Map::new(),
                })?;
                assert_eq!(guard.shell().monitor_wire().mode(), MonitorOverlay::Monitor);
                let _ = capture_png(&mut guard, &root.join(format!("t5-{label}-live.png")))?;
                let (scene, _) = guard.shell_mut().build_scene(
                    DEFAULT_CAPTURE_WIDTH,
                    DEFAULT_CAPTURE_HEIGHT,
                    1.0,
                    31_000,
                )?;
                let texts: String = scene
                    .texts
                    .iter()
                    .filter(|t| {
                        t.id.starts_with("monitor_pace_") || t.id.starts_with("monitor_tele_detail_")
                    })
                    .map(|t| t.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(texts.contains("61%"), "{label}: {texts}");
                assert!(texts.contains("claude-sonnet-4-6"), "{label}: {texts}");
                assert!(texts.contains("$0.19"), "{label}: {texts}");
                assert!(texts.contains("1.2k tok"), "{label}: {texts}");
                assert!(texts.contains("[question] Deploy canary?"), "{label}: {texts}");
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

            // Clear via CLI or MCP (`clear: true`) and confirm live Mux Monitor clears cleanly.
            let cleared = invoke_ptyd_telemetry(
                entry,
                &socket,
                json!({ "session_id": "t5-pi-mux", "clear": true }),
            )?;
            assert_eq!(cleared["cleared"], json!(true), "{cleared}");

            until("mux clear explicit telemetry", || {
                let guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                Ok(!guard.shell().has_explicit_session_telemetry("t5-pi-mux"))
            })?;

            {
                let mut guard = runtime.lock().map_err(|_| "runtime poisoned")?;
                let _ = capture_png(&mut guard, &root.join(format!("t5-{label}-cleared.png")))?;
                let (scene, _) = guard.shell_mut().build_scene(
                    DEFAULT_CAPTURE_WIDTH,
                    DEFAULT_CAPTURE_HEIGHT,
                    1.0,
                    32_000,
                )?;
                assert!(!guard.shell().monitor_wire().snapshot().has_agent_telemetry);
                assert!(
                    !scene.quads.iter().any(|q| q.id == "monitor_pace_sec"),
                    "{label}: Monitor must clear monitor_pace_sec on clear: true"
                );
            }

            Ok(())
        })();

        stop.store(true, Ordering::SeqCst);
        let _ = mux_thread.join();
        ptyd.stop();
        let _ = fs::remove_dir_all(&root);
        outcome?;
    }
    Ok(())
}
