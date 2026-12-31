//! Regression and integration tests for OwO-Workshop/owo-core#399:
//! - Persistent `start_session_client` + 2000ms budget + `Select` coalescing
//! - `run_owod_mux_loop` multi-frame drain and non-blocking config/preset sync
//! - `shell.rs`: `session_reconnect_<sid>` and inactive `session_avatar_<sid>` selection
//! - `sync_live_session_statuses` O(1) `generation()` + 250ms throttle + immediate bell/OSC/switch
//! - `host_wake.is_some()` skips `poll_active_terminal_from_bridge()`
//! - `sync_skin_from_shell()` dirty guard

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::{until_with, MuxControlFixture};
use owo_ctl::{
    ClientIdentity, CtlClient, HelloParams, InjectBatchParams, InjectEvent, PeerAuthPolicy,
    PeerRole, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{BoringShell, PtyShellAction};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn click_target(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.into()),
        meta: false,
    }
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn connect_client(
    socket: &std::path::Path,
    instance_id: &str,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(socket, Duration::from_secs(3), &PeerAuthPolicy::default())?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id().max(1),
            instance_id: instance_id.to_owned(),
        },
        capabilities: vec![
            "config.set".into(),
            "service.call".into(),
            "service.discover".into(),
            "events.emit".into(),
        ],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    until_with(timeout, || Ok(pred())).is_ok()
}

#[test]
fn shell_reconnect_selects_and_avatar_selects_inactive_before_buddy_picker() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::with_v16_demo_workspace();
    common::load_shipped_packs_into_shell(&mut shell);
    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/biomes/ancient-temple"),
        shell.palette_registry_mut(),
    );
    let _ = shell.select_biome("ancient-temple");

    assert_eq!(shell.left_rail().active_session_id(), "mux-dev");

    // 1. Clicking an INACTIVE session's avatar in Fun mode selects it and does NOT open Buddy Picker.
    let res = shell.inject_batch(
        &batch(vec![click_target("session_avatar_prod-api")]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().active_session_id(),
        "prod-api",
        "clicking inactive session_avatar_<sid> in Fun mode must select sid"
    );
    assert!(
        !res.buddy_picker_open && !shell.buddy_picker_open(),
        "clicking inactive session_avatar_<sid> must NOT open Buddy Picker"
    );

    // 2. Clicking the ALREADY-ACTIVE session's avatar opens Buddy Picker for that session.
    let res2 = shell.inject_batch(
        &batch(vec![click_target("session_avatar_prod-api")]),
        &clock,
    )?;
    assert!(
        res2.buddy_picker_open && shell.buddy_picker_open(),
        "clicking already-active session_avatar_<sid> must open Buddy Picker"
    );
    let _ = shell.inject_batch(&batch(vec![click_target("buddy_picker_close")]), &clock)?;
    assert!(!shell.buddy_picker_open());

    // 3. Switch back to mux-dev, then click session_reconnect_prod-api -> reconnects AND selects prod-api.
    let _ = shell.inject_batch(&batch(vec![click_target("session_tile_mux-dev")]), &clock)?;
    assert_eq!(shell.left_rail().active_session_id(), "mux-dev");
    let _ = shell.take_pty_actions();

    let _ = shell.inject_batch(
        &batch(vec![click_target("session_reconnect_prod-api")]),
        &clock,
    )?;
    assert_eq!(
        shell.left_rail().active_session_id(),
        "prod-api",
        "clicking session_reconnect_<sid> must also select sid"
    );
    let prod = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "prod-api")
        .ok_or("missing prod-api")?;
    assert!(!prod.is_disconnected());
    let actions = shell.take_pty_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, PtyShellAction::ReconnectActive { session_id } if session_id == "prod-api")),
        "session_reconnect_<sid> must queue PtyShellAction::ReconnectActive"
    );

    Ok(())
}

#[test]
fn session_select_survives_600ms_stall_coalesces_rapid_clicks_and_drains_frame_burst() -> TestResult
{
    let mut _peers = Vec::new();
    let pairs: Vec<(UnixStream, UnixStream)> = (0..4)
        .map(|_| UnixStream::pair())
        .collect::<std::io::Result<_>>()?;
    let mut client_streams = Vec::new();
    for (s, p) in pairs {
        client_streams.push(s);
        _peers.push(p);
    }

    let fixture = MuxControlFixture::builder("owo-399-click")
        .with_runtime_setup(move |rt| {
            let ids = ["s1", "s2", "s3", "s4"];
            let list = json!({"sessions": ids.map(|id| json!({"session_id": id, "live": true}))});
            rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
            for (id, stream) in ids.into_iter().zip(client_streams) {
                rt.attach_live_pty_for_session(id, id.into(), stream)?;
            }
            rt.shell_mut().require_selection_control();
            Ok(())
        })
        .spawn()?;
    let socket = fixture.socket().to_path_buf();
    let shared = Arc::clone(fixture.controller());

    let result = (|| -> TestResult {
        // Wait for mux service registration and connected session control.
        assert!(
            wait_until(Duration::from_secs(3), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().is_session_control_connected())
            }),
            "mux did not connect session control"
        );

        // Part A: 650ms runtime lock stall must NOT drop a session_select click (2000ms budget vs old 500ms).
        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s2")]),
                1440,
                900,
                false,
            )?;
            assert_eq!(
                guard.shell().left_rail().active_session_id(),
                "s1",
                "live connected click must route through owod owner, never bypass locally"
            );
            thread::sleep(Duration::from_millis(650));
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().shell().left_rail().active_session_id() == "s2")
            }),
            "session_select must survive a 650ms lock stall under the 2000ms budget"
        );

        // Part B: Rapid clicks while lock is held coalesce superseded Select intents.
        let rev_before = shared
            .lock()
            .map_err(|_| "rt lock")?
            .status()
            .get("selection_revision")
            .and_then(Value::as_u64)
            .ok_or("missing selection_revision")?;
        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s3")]),
                1440,
                900,
                false,
            )?;
            // Give the worker thread a moment to pull s3 and block on owod -> mux lock.
            thread::sleep(Duration::from_millis(30));
            // Queue three rapid subsequent Select clicks while worker is busy on s3.
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s4")]),
                1440,
                900,
                false,
            )?;
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s1")]),
                1440,
                900,
                false,
            )?;
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s4")]),
                1440,
                900,
                false,
            )?;
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().shell().left_rail().active_session_id() == "s4")
            }),
            "rapid clicks must settle on final target s4"
        );
        // Allow any trailing uncoalesced switches to show up if coalescing failed.
        thread::sleep(Duration::from_millis(80));
        let (final_sid, rev_after) = {
            let guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime();
            let sid = guard.shell().left_rail().active_session_id().to_owned();
            let rev = guard
                .status()
                .get("selection_revision")
                .and_then(Value::as_u64)
                .ok_or("missing selection_revision")?;
            (sid, rev)
        };
        assert_eq!(final_sid, "s4");
        let delta = rev_after.saturating_sub(rev_before);
        assert!(
            delta <= 2,
            "superseded SessionIntent::Select clicks must coalesce (expected <= 2 revisions, got {delta})"
        );

        // Part C: Burst of 24 config.changed frames before session_select must drain in one wakeup, not 24 * 25ms.
        let mut emitter = connect_client(&socket, "burst-emitter-399")?;
        for i in 0..24u32 {
            let params = Map::from_iter([
                (
                    "entries".into(),
                    json!([{"key": "display.reduce_motion", "value": i % 2 == 0}]),
                ),
                ("client_id".into(), json!("burst-emitter-399")),
            ]);
            let _ = emitter.call("config.set", params)?;
        }
        let burst_start = Instant::now();
        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            guard.inject_window_input(
                &batch(vec![click_target("session_tile_s1")]),
                1440,
                900,
                false,
            )?;
        }
        assert!(
            wait_until(Duration::from_millis(400), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().shell().left_rail().active_session_id() == "s1")
            }),
            "session_select after 24-frame burst must complete well under 400ms (elapsed {:?})",
            burst_start.elapsed()
        );

        // Part D (Tier 5 live owod parity): inactive session_avatar_<sid> in Fun mode and
        // session_reconnect_<sid> route strictly through owod mux.session_select, never locally.
        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            common::load_shipped_packs_into_shell(guard.shell_mut());
            let _ = owo_mux::pack_loader::load_biome_pack_dir(
                &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../spec/packs/biomes/ancient-temple"),
                guard.shell_mut().palette_registry_mut(),
            );
            let _ = guard.shell_mut().select_biome("ancient-temple");
            let _ = guard.build_scene(1440, 900, 1.0)?;
            guard.inject_window_input(
                &batch(vec![click_target("session_avatar_s3")]),
                1440,
                900,
                false,
            )?;
            assert_eq!(
                guard.shell().left_rail().active_session_id(),
                "s1",
                "live connected inactive session_avatar_<sid> must await owod mux.session_select"
            );
            assert!(!guard.shell().buddy_picker_open());
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().shell().left_rail().active_session_id() == "s3")
            }),
            "inactive session_avatar_s3 click must select s3 via owod"
        );

        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            let disc_overview = json!({
                "service_id": "ptyd",
                "sessions": [{ "id": "s2", "live": true, "link_state": "disconnected" }]
            });
            guard.apply_state_delta(Some("ptyd"), "overview", false, disc_overview.as_object());
            let _ = guard.build_scene(1440, 900, 1.0)?;
            guard.inject_window_input(
                &batch(vec![click_target("session_reconnect_s2")]),
                1440,
                900,
                false,
            )?;
            assert_eq!(
                guard.shell().left_rail().active_session_id(),
                "s3",
                "live connected session_reconnect_<sid> must await owod mux.session_select"
            );
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.runtime().shell().left_rail().active_session_id() == "s2")
            }),
            "session_reconnect_s2 click must select s2 via owod"
        );
        Ok(())
    })();

    fixture.shutdown()?;
    result
}

#[test]
fn host_wake_skips_visible_bridge_poll_and_resumes_when_occluded() -> TestResult {
    let (stream, mut peer) = UnixStream::pair()?;
    let fixture = MuxControlFixture::builder("owo-399-wake")
        .with_runtime_setup(move |rt| {
            let sid = rt.shell().left_rail().active_session_id().to_owned();
            rt.attach_live_pty_for_session(&sid, sid.clone(), stream)?;
            // Simulate live window host startup tick owning PTY polling (as AppKit + kqueue PtyFdWakeup does).
            let _ = rt.poll_active_terminal()?;
            Ok(())
        })
        .spawn()?;
    let shared = Arc::clone(fixture.controller());

    let result = (|| -> TestResult {
        assert!(wait_until(Duration::from_secs(3), || {
            shared
                .lock()
                .ok()
                .is_some_and(|g| g.runtime().is_session_control_connected())
        }));

        peer.write_all(b"kqueue-owned-bytes\r\n")?;
        peer.flush()?;
        // Sleep across several 25ms hub poll intervals.
        thread::sleep(Duration::from_millis(120));

        {
            let mut guard = shared.lock().map_err(|_| "rt lock")?;
            let guard = guard.runtime_mut();
            let visible_before = guard
                .shell()
                .terminal()
                .with_vt(|vt| vt.visible_lines())
                .join("\n");
            assert!(
                !visible_before.contains("kqueue-owned-bytes"),
                "run_owod_mux_loop must skip active PTY drain while host_wake && host_polls_pty && !occluded"
            );
            let polled = guard.poll_active_terminal()?;
            assert!(
                polled >= b"kqueue-owned-bytes\r\n".len(),
                "active PTY bytes must remain unread until main host polls (polled={polled})"
            );
            let visible_after = guard
                .shell()
                .terminal()
                .with_vt(|vt| vt.visible_lines())
                .join("\n");
            assert!(visible_after.contains("kqueue-owned-bytes"));

            // Now occlude the window (AppKit pauses PtyFdWakeup): hub loop MUST resume draining PTYs
            // so owo-ptyd never hits its 2s write timeout, while suppressing host_wake (0 fps).
            guard.pacer_mut().set_occluded(true);
        }
        let wakes_before_occluded = fixture.host_wake_count();
        peer.write_all(b"occluded-bridge-drain\r\n")?;
        peer.flush()?;
        assert!(
            wait_until(Duration::from_secs(1), || {
                shared.lock().ok().is_some_and(|g| {
                    g.runtime()
                        .shell()
                        .terminal()
                        .with_vt(|vt| vt.visible_lines())
                        .join("\n")
                        .contains("occluded-bridge-drain")
                })
            }),
            "run_owod_mux_loop must resume draining PTYs while window is occluded"
        );
        assert_eq!(
            fixture.host_wake_count(),
            wakes_before_occluded,
            "occluded bridge PTY drain must not wake AppKit host loop"
        );
        Ok(())
    })();

    fixture.shutdown()?;
    result
}

#[test]
fn sync_live_session_statuses_throttles_bursts_and_bypasses_on_bell_osc_and_switch() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;

    let s1 = rt.shell().left_rail().active_session_id().to_owned();
    let _ = rt.shell_mut().set_session_agent_profile(&s1, "agy");
    let s2 = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "worker",
        "mbp",
        "worker-ws",
    );
    let _ = rt.shell_mut().set_session_agent_profile(&s2, "agy");
    assert!(rt.shell_mut().left_rail_mut().select_session(&s1));

    let (client_1, mut peer_1) = UnixStream::pair()?;
    let (client_2, mut peer_2) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&s1, "pty-1".into(), client_1)?;
    rt.attach_live_pty_for_session(&s2, "pty-2".into(), client_2)?;

    let ctx_of = |rt: &MuxRuntime<_, _, _>, id: &str| {
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.ctx_pct)
    };

    // 1. First post-attach output scans immediately.
    peer_1.write_all(b"ctx: 15%\r\n")?;
    peer_1.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(ctx_of(&rt, &s1), Some(15));

    // 2. Output within < 250ms throttle window skips expensive telemetry scan.
    clock.advance_ms(50);
    peer_1.write_all(b"\x1b[2J\x1b[Hctx: 42%\r\n")?;
    peer_1.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        ctx_of(&rt, &s1),
        Some(15),
        "telemetry scan must be throttled within 250ms of previous scan"
    );

    // 3. Once 250ms elapses, deferred dirty scan runs even on a 0-byte tick.
    clock.advance_ms(210);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        ctx_of(&rt, &s1),
        Some(42),
        "deferred telemetry scan must flush once 250ms window elapses"
    );

    // 4. BEL bypasses the 250ms throttle immediately.
    clock.advance_ms(40);
    peer_1.write_all(b"\x1b[2J\x1b[Hctx: 55%\x07\r\n")?;
    peer_1.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        ctx_of(&rt, &s1),
        Some(55),
        "BEL must bypass the 250ms telemetry throttle immediately"
    );

    // 5. OSC agent signal change bypasses the 250ms throttle immediately.
    clock.advance_ms(20);
    peer_1.write_all(b"\x1b]21337;status=busy\x07\x1b[2J\x1b[Hctx: 61%\r\n")?;
    peer_1.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        ctx_of(&rt, &s1),
        Some(61),
        "OSC agent signal change must bypass the 250ms telemetry throttle immediately"
    );

    // 6. Session switch bypasses the 250ms throttle for the newly active session and preserves #391 isolation.
    peer_2.write_all(b"ctx: 20%\r\n")?;
    peer_2.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(ctx_of(&rt, &s2), Some(20));

    clock.advance_ms(30);
    peer_2.write_all(b"\x1b[2J\x1b[Hctx: 77%\r\n")?;
    peer_2.flush()?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        ctx_of(&rt, &s2),
        Some(20),
        "s2 should be throttled at +30ms"
    );

    // Switching to s2 triggers immediate telemetry scan for s2 without bleeding into s1.
    let _ = rt.inject(&batch(vec![click_target(&format!("session_tile_{s2}"))]))?;
    assert_eq!(rt.shell().left_rail().active_session_id(), s2);
    assert_eq!(
        ctx_of(&rt, &s2),
        Some(77),
        "switching to s2 must bypass 250ms throttle immediately"
    );
    assert_eq!(
        ctx_of(&rt, &s1),
        Some(61),
        "#391 per-session ctx isolation must stay intact across switch"
    );

    Ok(())
}
