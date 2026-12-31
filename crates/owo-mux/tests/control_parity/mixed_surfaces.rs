use super::*;
use owo_cli::rpc_client::default_hello_params;
use owo_ctl::{CtlClient, InjectBatchParams, InjectEvent, PeerRole};
use owo_mux::external_view::{StageRect, WindowStageTelemetry};
use serde_json::Map;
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

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let peers: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
    let peers_setup = Arc::clone(&peers);
    let fixture = MuxControlFixture::builder(format!("t5ms-{entry:?}"))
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
            rt.shell_mut().require_selection_control();
            Ok(())
        })
        .spawn()?;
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
