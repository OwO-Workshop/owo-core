//! Tier 5 Control parity replays for `mux.prompt_jump` and `mux.select_output`
//! (`OwO-Workshop/owo-core#353`).
//!
//! Exercises UI gestures (`Shift+Cmd+Up/Down`, `Shift+Cmd+A`, `Shift+Cmd+Click` routed through
//! `SessionControl::Connected` -> `owod`), `owo` CLI, and `owo mcp` against identical isolated
//! `owod` hubs, including window-resize reflow survival and fail-closed rejection with zero state
//! mutation. Never touches the macOS pasteboard.

use std::os::unix::net::UnixStream;

use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::{
    audio_queue::MockAudioBackend,
    raster::SceneRasterTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};

fn osc133_fixture_bytes() -> Vec<u8> {
    let mut out = String::new();
    for i in 1..=4 {
        out.push_str("\x1b]133;A\x07");
        out.push_str(&format!("$ \x1b]133;B\x07run-{i}\r\n"));
        out.push_str("\x1b]133;C\x07");
        out.push_str(&format!(
            "block-{i}-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789\r\n"
        ));
        out.push_str(&format!("block-{i}-tail\r\n"));
        out.push_str("\x1b]133;D;0\x07");
    }
    out.push_str("\x1b]133;A\x07$ \x1b]133;B\x07");
    out.into_bytes()
}

fn key_tap(key: &str, mods: &[&str]) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: key.into(),
            modifiers: mods.iter().map(|m| (*m).to_owned()).collect(),
            count: 1,
        }],
        extra: Default::default(),
    }
}

fn setup_runtime(
    root: &Path,
    cols: u16,
    rows: u16,
    feed: &[u8],
) -> Result<Arc<Mutex<MuxRuntime<SceneRasterTarget, UptimeClock, MockAudioBackend>>>> {
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(root.to_owned()),
    )?
    .with_owo_home(root.to_owned());
    let list = json!({"sessions":[
        {"session_id":"local-1","live":true},
        {"session_id":"local-2","live":true}
    ]});
    rt.apply_live_ptyd_sessions(list.as_object().ok_or("sessions")?);
    {
        let screen = rt.shell_mut().terminal_mut().screen_mut();
        screen.resize(cols, rows)?;
        screen.feed_bytes(feed);
    }
    Ok(Arc::new(Mutex::new(rt)))
}

fn wait_mux_online(observer: &mut RpcClient<UnixStream>) -> Result {
    until(|| {
        Ok(observer
            .service_discover(Some("mux"), true)?
            .products
            .iter()
            .any(|p| p.online))
    })
}

fn read_status(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    Ok(Value::Object(observer.dispatch_dynamic(
        "mux",
        "status",
        Default::default(),
        None,
    )?))
}

fn read_scroll(observer: &mut RpcClient<UnixStream>) -> Result<u64> {
    read_status(observer)?["terminal_scroll_offset"]
        .as_u64()
        .ok_or_else(|| "missing terminal_scroll_offset".into())
}

fn read_selection(observer: &mut RpcClient<UnixStream>) -> Result<Option<String>> {
    let res = observer.dispatch_dynamic(
        "mux",
        "selection",
        serde_json::from_value(json!({"session": "local-1"}))?,
        None,
    )?;
    Ok(res
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn exercise_prompt_jump(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let mux = setup_runtime(root, 60, 6, &osc133_fixture_bytes())?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let path = socket.clone();
        let rt = mux.clone();
        let signal = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
    };

    let outcome = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        wait_mux_online(&mut observer)?;
        assert_eq!(read_scroll(&mut observer)?, 0);

        let invoke_jump = |observer: &mut RpcClient<UnixStream>,
                           dir: &str,
                           expect_change: bool|
         -> Result<(u64, Option<Value>)> {
            let before = read_scroll(observer)?;
            let reply = if matches!(entry, Entry::Simulator) {
                let key = if dir == "prev" { "up" } else { "down" };
                let batch = key_tap(key, &["shift", "cmd"]);
                let mut rt = mux.lock().map_err(|_| "mux lock")?;
                rt.inject_window_input(&batch, 1440, 900, false)?;
                None
            } else {
                let r = invoke_frontend(
                    entry,
                    &socket,
                    "mux",
                    "prompt_jump",
                    json!({"direction": dir, "session": "local-1"}),
                )?
                .ok_or("missing prompt_jump reply")?;
                Some(r)
            };
            if expect_change {
                until(|| Ok(read_scroll(observer)? != before))?;
            } else {
                thread::sleep(Duration::from_millis(80));
            }
            Ok((read_scroll(observer)?, reply))
        };

        let (off1, r1) = invoke_jump(&mut observer, "prev", true)?;
        let (off2, r2) = invoke_jump(&mut observer, "prev", true)?;
        let (off3, r3) = invoke_jump(&mut observer, "next", true)?;
        assert!(off1 > 0 && off2 > off1 && off3 < off2);

        if let (Some(r1), Some(r2), Some(r3)) = (&r1, &r2, &r3) {
            assert_eq!(r1["jumped"], true, "{r1}");
            assert_eq!(r1["scroll_offset"], off1, "{r1}");
            assert!(r1["prompt_row"].is_u64(), "{r1}");
            assert_eq!(r2["jumped"], true, "{r2}");
            assert_eq!(r2["scroll_offset"], off2, "{r2}");
            assert_eq!(r3["jumped"], true, "{r3}");
            assert_eq!(r3["scroll_offset"], off3, "{r3}");
        }

        // Verify session did NOT switch during Shift+Cmd+Up/Down.
        let status_mid = read_status(&mut observer)?;
        assert_eq!(status_mid["active_session_id"], "local-1");
        assert_eq!(status_mid["selection_revision"], 0);

        // Resize narrow (28x6) to trigger reflow, scroll to bottom, then jump prev again.
        {
            let mut rt = mux.lock().map_err(|_| "mux lock")?;
            let screen = rt.shell_mut().terminal_mut().screen_mut();
            screen.scroll_to_bottom();
            screen.resize(28, 6)?;
        }
        assert_eq!(read_scroll(&mut observer)?, 0);
        let (reflow_off, r_reflow) = invoke_jump(&mut observer, "prev", true)?;
        assert!(reflow_off > 0);
        if let Some(ref r) = r_reflow {
            assert_eq!(r["jumped"], true, "{r}");
            assert_eq!(r["scroll_offset"], reflow_off, "{r}");
            assert!(r["prompt_row"].is_u64(), "{r}");
        }

        // Fail-closed invalid params & stale session on CLI/MCP must leave scroll_offset unchanged.
        if !matches!(entry, Entry::Simulator) {
            let before_err = read_scroll(&mut observer)?;
            for bad_args in [
                json!({"direction": "sideways"}),
                json!({"direction": "prev", "extra": 1}),
                json!({"direction": "prev", "session": "stale-session"}),
            ] {
                let err = invoke_frontend(entry, &socket, "mux", "prompt_jump", bad_args)?
                    .ok_or("missing error reply")?;
                assert!(err.is_string(), "expected error string, got {err}");
            }
            assert_eq!(
                read_scroll(&mut observer)?,
                before_err,
                "rejected calls must not mutate scroll"
            );
        }

        // Plain non-OSC-133 screen must fail closed (jumped: false, zero scroll mutation).
        {
            let mut rt = mux.lock().map_err(|_| "mux lock")?;
            let screen = rt.shell_mut().terminal_mut().screen_mut();
            screen.clear_scrollback();
            screen.feed_bytes(
                b"plain-0\r\nplain-1\r\nplain-2\r\nplain-3\r\nplain-4\r\nplain-5\r\nplain-6\r\nplain-7\r\n",
            );
        }
        let (no_prompt_off, r_none) = invoke_jump(&mut observer, "prev", false)?;
        assert_eq!(no_prompt_off, 0);
        if let Some(ref r) = r_none {
            assert_eq!(r["jumped"], false, "{r}");
            assert_eq!(r["scroll_offset"], 0, "{r}");
            assert!(r.get("prompt_row").is_none(), "{r}");
        }

        let final_status = read_status(&mut observer)?;
        Ok(json!({
            "offsets": [off1, off2, off3],
            "reflow_offset": reflow_off,
            "no_prompt_offset": no_prompt_off,
            "active_session_id": final_status["active_session_id"],
            "selection_revision": final_status["selection_revision"],
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    worker.join().map_err(|_| "mux loop panic")??;
    outcome
}

fn exercise_select_output(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let mux = setup_runtime(root, 60, 6, &osc133_fixture_bytes())?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let path = socket.clone();
        let rt = mux.clone();
        let signal = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
    };

    let outcome = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        wait_mux_online(&mut observer)?;
        assert_eq!(read_selection(&mut observer)?, None);

        // 1. Latest command output: Shift+Cmd+A vs CLI/MCP `select_output {}`.
        if matches!(entry, Entry::Simulator) {
            let batch = key_tap("a", &["shift", "cmd"]);
            mux.lock()
                .map_err(|_| "mux lock")?
                .inject_window_input(&batch, 1440, 900, false)?;
            until(|| Ok(read_selection(&mut observer)?.is_some()))?;
        } else {
            let reply = invoke_frontend(
                entry,
                &socket,
                "mux",
                "select_output",
                json!({"session": "local-1"}),
            )?
            .ok_or("missing select_output reply")?;
            assert_eq!(reply["selected"], true, "{reply}");
            assert_eq!(
                reply["text"].as_str(),
                read_selection(&mut observer)?.as_deref(),
                "reply text must match mux.selection"
            );
        }
        let latest_text = read_selection(&mut observer)?.ok_or("expected latest output selection")?;
        assert!(
            latest_text.contains("block-4-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789")
                && latest_text.contains("block-4-tail"),
            "unexpected latest selection: {latest_text:?}"
        );
        assert!(!latest_text.contains("run-4"));

        // 2. Narrow reflow (28x6) + jump to previous prompt, then row-targeted single-click
        //    (`Shift+Cmd+Click` on visible row 1) vs CLI/MCP `select_output {"row": 1}`.
        {
            let mut rt = mux.lock().map_err(|_| "mux lock")?;
            let shell = rt.shell_mut();
            shell.terminal_mut().screen_mut().resize(28, 6)?;
            shell.terminal_mut().clear_selection();
        }
        let jump_reply = observer.dispatch_dynamic(
            "mux",
            "prompt_jump",
            serde_json::from_value(json!({"direction": "prev", "session": "local-1"}))?,
            None,
        )?;
        assert_eq!(jump_reply.get("jumped"), Some(&Value::Bool(true)));
        assert_eq!(read_selection(&mut observer)?, None);

        if matches!(entry, Entry::Simulator) {
            let (x, y) = {
                let mut rt = mux.lock().map_err(|_| "mux lock")?;
                let shell = rt.shell_mut();
                let (scene, _) = shell.build_scene(1440, 900, 1.0, 0)?;
                let row1 = scene
                    .texts
                    .iter()
                    .find(|t| t.id == "term_run_1_0")
                    .ok_or("missing term_run_1_0")?;
                (row1.x + 12.0, row1.y + 10.0)
            };
            let click_batch = InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::KeyDown {
                        key: "cmd".into(),
                        modifiers: vec![],
                    },
                    InjectEvent::KeyDown {
                        key: "shift".into(),
                        modifiers: vec!["cmd".into()],
                    },
                    InjectEvent::PointerDown {
                        x,
                        y,
                        button: Some("left".into()),
                        target_id: None,
                    },
                    InjectEvent::PointerClick {
                        x,
                        y,
                        button: Some("left".into()),
                        count: 1,
                        target_id: None,
                    },
                    InjectEvent::PointerUp {
                        x,
                        y,
                        button: Some("left".into()),
                    },
                    InjectEvent::KeyUp {
                        key: "shift".into(),
                        modifiers: vec!["cmd".into()],
                    },
                    InjectEvent::KeyUp {
                        key: "cmd".into(),
                        modifiers: vec![],
                    },
                ],
                extra: Default::default(),
            };
            mux.lock()
                .map_err(|_| "mux lock")?
                .inject_window_input(&click_batch, 1440, 900, false)?;
            until(|| Ok(read_selection(&mut observer)?.is_some()))?;
        } else {
            let reply = invoke_frontend(
                entry,
                &socket,
                "mux",
                "select_output",
                json!({"row": 1, "session": "local-1"}),
            )?
            .ok_or("missing row select_output reply")?;
            assert_eq!(reply["selected"], true, "{reply}");
            assert_eq!(reply["text"].as_str(), read_selection(&mut observer)?.as_deref());
        }
        let reflowed_row_text = read_selection(&mut observer)?.ok_or("expected reflowed row output")?;
        assert!(
            reflowed_row_text.contains("-reflow-payload-abcdefghijklmnopqrstuvwxyz-0123456789")
                && reflowed_row_text.contains("-tail"),
            "unexpected reflowed row output: {reflowed_row_text:?}"
        );

        // 3. Prompt row (row 0) is NOT command output -> selected: false, existing selection preserved!
        if !matches!(entry, Entry::Simulator) {
            let non_output = invoke_frontend(
                entry,
                &socket,
                "mux",
                "select_output",
                json!({"row": 0, "session": "local-1"}),
            )?
            .ok_or("missing prompt-row reply")?;
            assert_eq!(non_output["selected"], false, "{non_output}");
            assert!(non_output.get("text").is_none(), "{non_output}");
            assert_eq!(
                read_selection(&mut observer)?.as_deref(),
                Some(reflowed_row_text.as_str()),
                "non-output row must preserve existing selection"
            );

            // Fail-closed invalid params / out-of-range row / stale session -> zero state mutation.
            for bad_args in [
                json!({"row": 99, "session": "local-1"}),
                json!({"session": "stale-session"}),
                json!({"row": 1, "unknown": true}),
            ] {
                let err = invoke_frontend(entry, &socket, "mux", "select_output", bad_args)?
                    .ok_or("missing error reply")?;
                assert!(err.is_string(), "expected error string, got {err}");
            }
            assert_eq!(
                read_selection(&mut observer)?.as_deref(),
                Some(reflowed_row_text.as_str()),
                "rejected calls must preserve existing selection"
            );
        }

        Ok(json!({
            "latest_text": latest_text,
            "reflowed_row_text": reflowed_row_text,
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    worker.join().map_err(|_| "mux loop panic")??;
    outcome
}

pub(super) fn prompt_jump() -> Result {
    let mut baseline = None;
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!(
            "t5-osc133-jump-{}-{entry:?}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise_prompt_jump(entry, &root);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"action": "mux.prompt_jump", "entry": format!("{entry:?}"), "trace": trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace);
        } else {
            baseline = Some(trace.clone());
        }
        let mut diverged = trace;
        diverged["reflow_offset"] = json!(999_999);
        assert_ne!(baseline.as_ref(), Some(&diverged));
    }
    println!(
        "{}",
        json!({
            "action": "mux.prompt_jump",
            "case": "Shift+Cmd+Up/Down prev/next, narrow reflow survival, and fail-closed rejection",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

pub(super) fn select_output() -> Result {
    let mut baseline = None;
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!(
            "t5-osc133-select-{}-{entry:?}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise_select_output(entry, &root);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"action": "mux.select_output", "entry": format!("{entry:?}"), "trace": trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace);
        } else {
            baseline = Some(trace.clone());
        }
        let mut diverged = trace;
        diverged["reflowed_row_text"] = json!("diverged");
        assert_ne!(baseline.as_ref(), Some(&diverged));
    }
    println!(
        "{}",
        json!({
            "action": "mux.select_output",
            "case": "Shift+Cmd+A latest output, Shift+Cmd+Click row output after reflow, and fail-closed rejection",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
