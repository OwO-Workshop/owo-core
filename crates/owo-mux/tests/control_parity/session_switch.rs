use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent};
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
fn key(key: &str, mods: &[&str]) -> InjectEvent {
    InjectEvent::KeyTap {
        key: key.into(),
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

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let peers: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
    let peers_setup = Arc::clone(&peers);
    let fixture = MuxControlFixture::builder(format!("t5sw-{entry:?}"))
        .with_runtime_setup(move |rt| {
            let ids = ["a", "b", "c"];
            let list = json!({"sessions":ids.map(|id|json!({"session_id":id,"live":true}))});
            rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
            let mut guard = peers_setup.lock().map_err(|_| "peers lock")?;
            for id in ids {
                let (stream, peer) = UnixStream::pair()?;
                rt.attach_live_pty_for_session(id, id.into(), stream)?;
                guard.push(peer);
            }
            rt.shell_mut().require_selection_control();
            rt.inject(&batch(click("session_tile_b")))?;
            assert_eq!(rt.shell().terminal().session_id(), "a", "offline");
            Ok(())
        })
        .spawn()?;
    let socket = fixture.socket().to_path_buf();
    let shared = Arc::clone(fixture.controller());
    let result = (|| -> Result<Value> {
        let mut observer = fixture.hub().connect_client()?;
        let mut status = || -> Result<_> {
            Ok(observer.dispatch_dynamic("mux", "status", Default::default(), None)?)
        };
        assert_eq!(status()?["selection_revision"], 0);
        let mut observations = Vec::new();
        for (i, (action, id, event)) in [
            ("session_select", "c", click("session_tile_c")),
            ("session_next", "a", click("keycap_nav")),
            ("session_prev", "c", key("up", &["cmd"])),
            ("session_next", "a", key("down", &[])),
            ("session_select", "b", click("session_tile_b")),
            ("session_next", "c", key("down", &["cmd"])),
            ("session_prev", "b", key("up", &[])),
            ("session_next", "c", key("tab", &[])),
            ("session_prev", "b", key("tab", &["shift"])),
        ]
        .into_iter()
        .enumerate()
        {
            let args = if action == "session_select" {
                json!({"session_id":id})
            } else {
                json!({})
            };
            if matches!(entry, Entry::Simulator) {
                let mut ctrl = shared.lock().map_err(|_| "runtime")?;
                let guard = ctrl.runtime_mut();
                let before = guard.shell().terminal().session_id().to_owned();
                guard.inject_window_input(&batch(event), 1440, 900, false)?;
                assert_eq!(
                    guard.shell().terminal().session_id(),
                    before,
                    "must await owner"
                );
            } else {
                let reply = invoke_frontend(entry, &socket, "mux", action, args)?.ok_or("reply")?;
                assert_eq!(reply["active_session_id"], id, "{reply}");
            }
            until(|| Ok(status()?["selection_revision"] == i + 1))?;
            let after = status()?;
            assert_eq!(after["active_session_id"], id);
            assert_eq!(after["pty_session_id"], id);
            assert_eq!(after["last_selection_action"], action);
            assert_eq!(
                shared
                    .lock()
                    .map_err(|_| "runtime")?
                    .runtime()
                    .shell()
                    .terminal()
                    .session_id(),
                id
            );
            observations.push(json!([action, id, i + 1]));
        }
        let before = status()?;
        if matches!(entry, Entry::Simulator) {
            shared
                .lock()
                .map_err(|_| "runtime")?
                .runtime_mut()
                .inject_window_input(&batch(key("down", &["cmd"])), 1440, 900, true)?;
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
        // Simulate a slow frame with the owner busy until the hub times out.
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
            // REAL fixture-level duplicate next+prev bounce through `owod`: final active session
            // returns to `"b"` identically while `selection_revision` advances by 2.
            let _ = invoke_frontend(Entry::Cli, &socket, "mux", "session_next", json!({}))?;
            let _ = invoke_frontend(Entry::Cli, &socket, "mux", "session_prev", json!({}))?;
        }

        let final_st = status()?;
        Ok(json!({
            "observations": observations,
            "final_session": final_st["active_session_id"],
            "final_revision": final_st["selection_revision"],
        }))
    })();
    fixture.shutdown()?;
    let mut ctrl = shared.lock().map_err(|_| "runtime")?;
    let prior = ctrl.runtime().shell().terminal().session_id().to_owned();
    ctrl.handle_inject(&batch(click("keycap_nav")))?;
    assert_eq!(
        ctrl.runtime().shell().terminal().session_id(),
        prior,
        "disconnected"
    );
    result
}
pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let trace = exercise(entry, false)?;
        println!(
            "{}",
            json!({"entry":format!("{entry:?}"),"session_switch":trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "mux.session_select")?;
    let fault = exercise(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["observations", "final_session"],
        "mux.session_select",
    )?;
    for route in ["mux.session_select", "mux.session_next", "mux.session_prev"] {
        println!(
            "{}",
            json!({"action":route,"case":"rail, keycap, keys, repeat, missing target, timeout and offline","status":"verified"})
        );
    }
    Ok(())
}
