use super::*;
use owo_cli::rpc_client::default_hello_params;
use owo_ctl::{CtlClient, InjectBatchParams, InjectEvent, PeerRole};
use owo_mux::external_view::{StageRect, WindowStageTelemetry};
use serde_json::Map;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

fn click(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.,
        y: 0.,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.into()),
        meta: false,
    }
}

fn key(name: &str, mods: &[&str]) -> InjectEvent {
    InjectEvent::KeyTap {
        key: name.into(),
        modifiers: mods.iter().map(|m| (*m).to_owned()).collect(),
        count: 1,
    }
}

fn batch(event: InjectEvent) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![event],
        extra: Default::default(),
    }
}

fn print_payload() -> Result<Map<String, Value>> {
    json!({
        "device_id": "h2c",
        "device_name": "Bambu H2C",
        "state": "printing"
    })
    .as_object()
    .cloned()
    .ok_or_else(|| "print payload".into())
}

fn osrs_payload() -> Result<Map<String, Value>> {
    json!({
        "session_id": "osrs:main",
        "service_id": "osrs",
        "title": "Old School RuneScape",
        "running": true,
        "state": "running",
        "world": 330,
        "pid": 4242,
        "docked": true
    })
    .as_object()
    .cloned()
    .ok_or_else(|| "osrs payload".into())
}

fn publish_product_state(
    socket: &Path,
    service: &str,
    key: &str,
    payload: Map<String, Value>,
) -> Result<CtlClient<UnixStream>> {
    let mut hello = default_hello_params();
    hello.role = PeerRole::Product;
    hello.client.service_id = Some(service.into());
    hello.client.instance_id = format!("{service}-mixed-{}", std::process::id());
    let mut owner = CtlClient::connect(socket, LIMIT)?;
    owner.handshake(&hello)?;
    owner.call(
        "service.register",
        serde_json::from_value(json!({
            "service_id": service,
            "version": "2.0.0",
            "pid": std::process::id(),
            "capabilities": ["state", "commands"],
            "abilities": {"commands": []}
        }))?,
    )?;
    owner.call(
        "state.publish",
        serde_json::from_value(json!({
            "service_id": service,
            "key": key,
            "payload": payload
        }))?,
    )?;
    Ok(owner)
}

fn spawn_mixed_fixture(
    name: String,
    with_stage_telemetry: bool,
) -> Result<(MuxControlFixture, Arc<Mutex<Vec<UnixStream>>>)> {
    let peers: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
    let peers_setup = Arc::clone(&peers);
    let fixture = MuxControlFixture::builder(name)
        .with_runtime_setup(move |rt| {
            let ids = ["a", "b"];
            let list = json!({"sessions": ids.map(|id| json!({"session_id": id, "live": true}))});
            rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
            let mut guard = peers_setup.lock().map_err(|_| "peers lock")?;
            for id in ids {
                let (stream, peer) = UnixStream::pair()?;
                rt.attach_live_pty_for_session(id, id.into(), stream)?;
                guard.push(peer);
            }
            if with_stage_telemetry {
                rt.update_window_stage_telemetry(WindowStageTelemetry {
                    stage_rect: StageRect::default(),
                    content_screen_origin: Some((100.0, 60.0)),
                    view_size: Some((1440, 900)),
                    view_height: 900.0,
                    mux_visible: true,
                    window_is_key: false,
                    frontmost_pid: Some(4242),
                    native_fullscreen: false,
                    backing_scale: 2.0,
                    primary_screen_height: 982,
                });
            }
            rt.shell_mut().require_selection_control();
            Ok(())
        })
        .spawn()?;
    Ok((fixture, peers))
}

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (fixture, _peers) = spawn_mixed_fixture(format!("t5ms-{entry:?}"), true)?;
    let socket = fixture.socket().to_path_buf();
    let shared = Arc::clone(fixture.controller());
    let result = (|| -> Result<Value> {
        let mut observer = fixture.hub().connect_client()?;
        let _print = publish_product_state(&socket, "print", "print.status.h2c", print_payload()?)?;
        let _osrs = publish_product_state(&socket, "osrs", "osrs.session", osrs_payload()?)?;
        until(|| {
            let ctrl = shared.lock().map_err(|_| "runtime")?;
            let ids: Vec<&str> = ctrl
                .runtime()
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .map(|s| s.id.as_str())
                .collect();
            Ok(ids.contains(&"print:h2c") && ids.contains(&"osrs:main"))
        })?;
        let mut status = || -> Result<_> {
            Ok(observer.dispatch_dynamic("mux", "status", Default::default(), None)?)
        };
        let mut observations = Vec::new();
        for (i, (action, id, event)) in [
            (
                "session_select",
                "print:h2c",
                click("session_tile_print:h2c"),
            ),
            ("session_next", "", click("keycap_nav")),
            ("session_prev", "", key("up", &["cmd"])),
            (
                "session_select",
                "osrs:main",
                click("session_tile_osrs:main"),
            ),
            ("session_select", "a", click("session_tile_a")),
            ("session_select", "b", click("session_tile_b")),
        ]
        .into_iter()
        .enumerate()
        {
            let args = if action == "session_select" {
                json!({"session_id": id})
            } else {
                json!({})
            };
            if matches!(entry, Entry::Simulator) {
                shared
                    .lock()
                    .map_err(|_| "runtime")?
                    .runtime_mut()
                    .inject_window_input(&batch(event), 1440, 900, false)?;
            } else {
                let reply = invoke_frontend(entry, &socket, "mux", action, args)?.ok_or("reply")?;
                if action == "session_select" {
                    assert_eq!(reply["active_session_id"], id, "{reply}");
                }
            }
            until(|| Ok(status()?["selection_revision"] == (i as u64) + 1))?;
            let after = status()?;
            let active = after["active_session_id"].as_str().unwrap_or("").to_owned();
            if action == "session_select" {
                assert_eq!(active, id);
            }
            let stage = shared
                .lock()
                .map_err(|_| "runtime")?
                .runtime()
                .current_mux_stage_snapshot(1)
                .ok_or("mux.stage")?;
            assert_eq!(stage.active_session_id, active);
            if active == "osrs:main" {
                assert_eq!(stage.active_service_id.as_deref(), Some("osrs"));
            }
            if active == "print:h2c" || active == "osrs:main" {
                assert_ne!(
                    after.get("pty_session_id").and_then(Value::as_str),
                    Some(active.as_str())
                );
            }
            observations.push(json!([
                action,
                active,
                after["selection_revision"],
                stage.active_service_id
            ]));
        }
        let before = status()?;
        if matches!(entry, Entry::Simulator) {
            assert!(shared
                .lock()
                .map_err(|_| "runtime")?
                .handle_inject(&batch(click("session_tile_missing")))
                .is_err());
        } else {
            let reply = invoke_frontend(
                entry,
                &socket,
                "mux",
                "session_select",
                json!({"session_id":"missing"}),
            )?
            .ok_or("reply")?;
            assert!(
                reply
                    .as_str()
                    .is_some_and(|s| s.contains("Unknown Mux session")),
                "{reply}"
            );
        }
        let mut impatient = fixture.hub().connect_client()?;
        let blocked = shared.lock().map_err(|_| "runtime")?;
        let rejected =
            impatient.dispatch_dynamic("mux", "session_next", Default::default(), Some(100));
        assert!(
            matches!(&rejected, Err(owo_cli::rpc_client::RpcError::Ctl(owo_ctl::CtlError::Remote(err))) if err.code == owo_ctl::ErrorCode::Timeout),
            "{rejected:?}"
        );
        drop(blocked);
        thread::sleep(Duration::from_millis(550));
        assert_eq!(
            status()?["selection_revision"],
            before["selection_revision"]
        );
        assert_eq!(status()?["active_session_id"], before["active_session_id"]);

        if inject_duplicate_leaf {
            // REAL fixture-level duplicate select bounce through `owod`: final active session
            // remains `"b"` while real `selection_revision` advances by 2.
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "a"}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "b"}),
            )?;
        }

        let final_st = status()?;
        Ok(json!({
            "observations": observations,
            "final_session": final_st["active_session_id"],
            "final_revision": final_st["selection_revision"],
        }))
    })();
    fixture.shutdown()?;
    result
}

pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise(entry, false)?;
        println!(
            "{}",
            json!({"entry": format!("{entry:?}"), "mixed_surfaces": trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "mixed_surfaces")?;
    let fault = exercise(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["observations", "final_session"],
        "mixed_surfaces",
    )?;
    for route in [
        "mux.session_select",
        "mux.session_next",
        "mux.session_prev",
        "mux.status",
    ] {
        println!(
            "{}",
            json!({"action": route, "case": "mixed PTY + print + osrs session surfaces", "status": "verified"})
        );
    }
    Ok(())
}

fn hold_close(id: &str) -> InjectEvent {
    InjectEvent::PointerHold {
        x: 0.,
        y: 0.,
        duration_ms: owo_mux::shell::HOLD_DELETE_DURATION_MS,
        button: Some("left".into()),
        target_id: Some(format!("session_close_{id}")),
    }
}

fn publish_print_delta(
    stream: &mut UnixStream,
    next_id: &mut u64,
    key: &str,
    payload: Value,
) -> Result {
    let id = *next_id;
    *next_id = next_id.saturating_add(2);
    owo_ctl::write_frame(
        stream,
        &owo_ctl::Envelope::Req {
            id,
            method: "state.publish".into(),
            params: serde_json::from_value(json!({
                "service_id": "print",
                "key": key,
                "payload": payload
            }))?,
        },
        owo_ctl::MAX_FRAME_BYTES,
    )?;
    loop {
        match owo_ctl::read_frame(stream, owo_ctl::MAX_FRAME_BYTES)? {
            owo_ctl::Envelope::ResOk { id: res_id, .. } if res_id == id => return Ok(()),
            owo_ctl::Envelope::ResErr { id: res_id, error } if res_id == id => {
                return Err(owo_ctl::CtlError::Remote(error).into());
            }
            owo_ctl::Envelope::Ping { ts_ms } => {
                owo_ctl::write_frame(
                    stream,
                    &owo_ctl::Envelope::Pong { ts_ms },
                    owo_ctl::MAX_FRAME_BYTES,
                )?;
            }
            owo_ctl::Envelope::Notify { method, params, .. } if method == "stream.open" => {
                // Drain the paired 4-byte SCM_RIGHTS tag+FD pushed by owod when Mux focuses
                // print:h2c (reconcile_print_shm) so subsequent frames stay aligned.
                if let Some(fd_kind) = params
                    .get("fd_kind")
                    .and_then(|v| serde_json::from_value::<owo_ctl::StreamFdKind>(v.clone()).ok())
                {
                    let mut tag = [0u8; 4];
                    let _ = owo_ctl::recv_stream_fd(stream.as_raw_fd(), &mut tag, fd_kind)?;
                }
            }
            owo_ctl::Envelope::Notify { .. } => {}
            other => return Err(format!("unexpected print owner frame: {other:?}").into()),
        }
    }
}

fn exercise_print_dismiss_and_reopen(
    entry: Entry,
    inject_duplicate_leaf: bool,
) -> Result<Value> {
    let (fixture, _peers) = spawn_mixed_fixture(format!("t5pr-{entry:?}"), false)?;
    let socket = fixture.socket().to_path_buf();
    let shared = Arc::clone(fixture.controller());
    let result = (|| -> Result<Value> {
        let mut observer = fixture.hub().connect_client()?;
        let mut print_stream =
            publish_product_state(&socket, "print", "print.status.h2c", print_payload()?)?
                .into_inner();
        let mut next_print_id = 101u64;
        publish_print_delta(
            &mut print_stream,
            &mut next_print_id,
            "print.status.a1-mini",
            json!({
                "device_id": "a1-mini",
                "device_name": "Bambu A1 Mini",
                "state": "idle",
                "progress_pct": 0
            }),
        )?;
        until(|| {
            let ctrl = shared.lock().map_err(|_| "runtime")?;
            let ids: Vec<&str> = ctrl
                .runtime()
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .map(|s| s.id.as_str())
                .collect();
            Ok(ids.contains(&"print:h2c") && ids.contains(&"print:a1-mini"))
        })?;

        // 1. Hold-close print:h2c via production UI gesture; verify persistence to owod.
        shared
            .lock()
            .map_err(|_| "runtime")?
            .runtime_mut()
            .inject_window_input(&batch(hold_close("print:h2c")), 1440, 900, false)?;
        until(|| {
            let cfg = fixture.hub().config_get()?;
            Ok(cfg["config"]["mux.workspace"]["dismissed_print_devices"] == json!(["h2c"]))
        })?;

        // 2. Publish fresh periodic state.delta for both printers; dismissed h2c must NOT
        //    resurrect on left_rail while background print_views and sibling a1-mini update.
        publish_print_delta(
            &mut print_stream,
            &mut next_print_id,
            "print.status.h2c",
            json!({
                "device_id": "h2c",
                "device_name": "Bambu H2C",
                "state": "printing",
                "progress_pct": 77
            }),
        )?;
        publish_print_delta(
            &mut print_stream,
            &mut next_print_id,
            "print.status.a1-mini",
            json!({
                "device_id": "a1-mini",
                "device_name": "Bambu A1 Mini",
                "state": "heating",
                "progress_pct": 12
            }),
        )?;
        until(|| {
            let ctrl = shared.lock().map_err(|_| "runtime")?;
            let shell = ctrl.runtime().shell();
            let h2c_bg = shell
                .surfaces()
                .print_view("h2c")
                .and_then(|v| v.progress_pct);
            let a1_state = shell
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "print:a1-mini")
                .map(|s| s.workspace.as_str());
            Ok(h2c_bg == Some(77) && a1_state == Some("heating"))
        })?;
        {
            let ctrl = shared.lock().map_err(|_| "runtime")?;
            assert!(
                !ctrl
                    .runtime()
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == "print:h2c"),
                "dismissed print:h2c must not resurrect after periodic print state.delta"
            );
        }

        // 3. Reopen print:h2c via Simulator (Cmd+P picker), CLI, or MCP through the same owner.
        let mut status = || -> Result<_> {
            Ok(observer.dispatch_dynamic("mux", "status", Default::default(), None)?)
        };
        if matches!(entry, Entry::Simulator) {
            shared
                .lock()
                .map_err(|_| "runtime")?
                .runtime_mut()
                .inject_window_input(&batch(key("p", &["cmd"])), 1440, 900, false)?;
            shared
                .lock()
                .map_err(|_| "runtime")?
                .runtime_mut()
                .inject_window_input(
                    &batch(click("session_picker_core_live-print-h2c")),
                    1440,
                    900,
                    false,
                )?;
        } else {
            let reply = invoke_frontend(
                entry,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "print:h2c"}),
            )?
            .ok_or("reply")?;
            assert_eq!(reply["active_session_id"], "print:h2c", "{reply}");
        }
        until(|| {
            let st = status()?;
            let cfg = fixture.hub().config_get()?;
            let dismissed = cfg["config"]["mux.workspace"].get("dismissed_print_devices");
            Ok(st["active_session_id"] == "print:h2c"
                && st["selection_revision"] == 1
                && (dismissed.is_none() || dismissed == Some(&json!([]))))
        })?;

        // 3b. Verify live periodic state.delta resumes updating the reopened print:h2c tile.
        publish_print_delta(
            &mut print_stream,
            &mut next_print_id,
            "print.status.h2c",
            json!({
                "device_id": "h2c",
                "device_name": "Bambu H2C",
                "state": "paused",
                "progress_pct": 80
            }),
        )?;
        until(|| {
            let ctrl = shared.lock().map_err(|_| "runtime")?;
            let state = ctrl
                .runtime()
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "print:h2c")
                .map(|s| s.workspace.as_str());
            Ok(state == Some("paused"))
        })?;

        // 4. Unknown print:<missing> fails closed with zero state or revision change.
        let before_missing = status()?;
        if matches!(entry, Entry::Simulator) {
            assert!(shared
                .lock()
                .map_err(|_| "runtime")?
                .handle_inject(&batch(click("session_tile_print:missing")))
                .is_err());
        } else {
            let reply = invoke_frontend(
                entry,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "print:missing"}),
            )?
            .ok_or("reply")?;
            assert!(
                reply
                    .as_str()
                    .is_some_and(|s| s.contains("Unknown Mux session")),
                "{reply}"
            );
        }
        assert_eq!(
            status()?["selection_revision"],
            before_missing["selection_revision"]
        );

        if inject_duplicate_leaf {
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "a"}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "mux",
                "session_select",
                json!({"session_id": "print:h2c"}),
            )?;
        }

        let final_st = status()?;
        let final_cfg = fixture.hub().config_get()?;
        let tile_present = shared
            .lock()
            .map_err(|_| "runtime")?
            .runtime()
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:h2c");
        Ok(json!({
            "active_session": final_st["active_session_id"],
            "selection_revision": final_st["selection_revision"],
            "tile_present": tile_present,
            "dismissed_after_reopen": final_cfg["config"]["mux.workspace"]
                .get("dismissed_print_devices")
                .cloned()
                .unwrap_or_else(|| json!([])),
        }))
    })();
    fixture.shutdown()?;
    result
}

pub(super) fn print_dismiss_and_reopen_replay() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise_print_dismiss_and_reopen(entry, false)?;
        println!(
            "{}",
            json!({"entry": format!("{entry:?}"), "print_dismiss_reopen": trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "print_dismiss_reopen")?;
    let fault = exercise_print_dismiss_and_reopen(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["active_session", "tile_present", "dismissed_after_reopen"],
        "print_dismiss_reopen",
    )?;
    println!(
        "{}",
        json!({"action": "mux.session_select", "case": "dismissed print tile suppression and explicit reopen", "status": "verified"})
    );
    Ok(())
}
