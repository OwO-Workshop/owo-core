use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::{
    audio_queue::MockAudioBackend,
    raster::SceneRasterTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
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

fn exercise(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(root.to_owned()),
    )?
    .with_owo_home(root.to_owned());
    let ids = ["a", "b", "c"];
    let list = json!({"sessions":ids.map(|id|json!({"session_id":id,"live":true}))});
    rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
    let mut peers = Vec::new();
    for id in ids {
        let (stream, peer) = UnixStream::pair()?;
        rt.attach_live_pty_for_session(id, id.into(), stream)?;
        peers.push(peer);
    }
    rt.shell_mut().require_selection_control();
    rt.inject(&batch(click("session_tile_b")))?;
    assert_eq!(rt.shell().terminal().session_id(), "a", "offline");
    let shared = Arc::new(Mutex::new(rt));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let p = socket.clone();
        let mux = shared.clone();
        let signal = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&p, mux, signal))
    };
    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            Ok(observer
                .service_discover(Some("mux"), true)?
                .products
                .iter()
                .any(|p| p.online))
        })?;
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
                let mut guard = shared.lock().map_err(|_| "runtime")?;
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
                    .shell()
                    .terminal()
                    .session_id(),
                id
            );
            observations.push(json!([action, id, i + 1]));
        }
        let before = status()?;
        if matches!(entry, Entry::Simulator) {
            shared.lock().map_err(|_| "runtime")?.inject_window_input(
                &batch(key("down", &["cmd"])),
                1440,
                900,
                true,
            )?;
            assert!(shared
                .lock()
                .map_err(|_| "runtime")?
                .inject(&batch(click("session_tile_missing")))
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
        // This separate caller cannot accidentally retry a timed-out relative action.
        let mut impatient = RpcClient::connect(&socket, LIMIT)?;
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
        Ok(json!(observations))
    })();
    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "mux thread")??;
    let mut guard = shared.lock().map_err(|_| "runtime")?;
    let prior = guard.shell().terminal().session_id().to_owned();
    guard.inject(&batch(click("keycap_nav")))?;
    assert_eq!(guard.shell().terminal().session_id(), prior, "disconnected");
    result
}
pub(super) fn replay() -> Result {
    let mut baseline = None;
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5sw-{}-{entry:?}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(entry, &root);
        fs::remove_dir_all(root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"entry":format!("{entry:?}"),"session_switch":trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(&trace, expected)
        } else {
            baseline = Some(trace.clone())
        }
        let mut duplicate = trace;
        duplicate[0][2] = json!(2);
        assert_ne!(Some(duplicate), baseline);
    }
    for route in ["mux.session_select", "mux.session_next", "mux.session_prev"] {
        println!(
            "{}",
            json!({"action":route,"case":"rail, keycap, keys, repeat, missing target, timeout and offline","status":"verified"})
        );
    }
    Ok(())
}
