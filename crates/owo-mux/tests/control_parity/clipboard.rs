//! Use an isolated raw PTY as the effect counter. No native pasteboard is touched.
use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};

fn exercise(entry: Entry, paste: bool, inject_duplicate_leaf: bool) -> Result<Value> {
    let hub = IsolatedHub::start(&format!("clip-{paste}-{entry:?}"))?;
    let root = hub.root().to_path_buf();
    let sock = hub.socket().to_path_buf();
    let data = root.join("owner");
    fs::create_dir(&data)?;
    let mut daemon =
        PtydDaemon::start(sock.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
    until(|| Ok(daemon.is_connected()))?;
    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
           "title":"Clipboard","session_id":"local-1","program":"/bin/sh","cwd":&root,
           "args":["-c","stty raw -echo && exec /bin/cat > observed"]
        }))?,
        None,
    )?;
    let observed = root.join("observed");
    until(|| Ok(observed.is_file()))?;
    let fixture = MuxControlFixture::builder("clip-mux")
        .attach_to_hub(&hub)
        .spawn()?;
    let mux = Arc::clone(fixture.controller());
    let outcome = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        let events = {
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let shell = ctrl.runtime_mut().shell_mut();
            shell
                .terminal_mut()
                .feed_bytes("\x1b[2J\x1b[H\x1b[?1000h\x1b[?1006h\x1b[?2004hhello漢".as_bytes());
            let (scene, _) = shell.build_scene(1440, 900, 1., 0)?;
            let row = scene
                .texts
                .iter()
                .find(|t| t.id == "term_run_0_0")
                .ok_or("row")?;
            let (x, y) = (row.x + 3., row.y + 10.);
            let end = x + 8.06 * 6.;
            InjectBatchParams {
                surface: Some("mux".into()),
                extra: Default::default(),
                events: vec![
                    InjectEvent::KeyDown {
                        key: "shift".into(),
                        modifiers: vec![],
                    },
                    InjectEvent::PointerDown {
                        x,
                        y,
                        button: None,
                        target_id: None,
                    },
                    InjectEvent::PointerClick {
                        x,
                        y,
                        button: None,
                        target_id: None,
                        count: 1,
                        meta: false,
                    },
                    InjectEvent::PointerMove { x: end, y },
                    InjectEvent::KeyUp {
                        key: "shift".into(),
                        modifiers: vec![],
                    },
                    InjectEvent::PointerUp {
                        x: end,
                        y,
                        button: None,
                    },
                ],
            }
        };
        let human = matches!(entry, Entry::Keyboard);
        if human {
            mux.lock()
                .map_err(|_| "mux lock")?
                .runtime_mut()
                .inject_in_viewport(&events, 1440, 900)?;
        } else {
            let reply = invoke_frontend(
                entry,
                &sock,
                "mux",
                "inject",
                serde_json::to_value(&events)?,
            )?
            .ok_or("missing selection gesture reply")?;
            assert_eq!(reply["dispatched_count"], 6, "{reply}");
        }
        let invoke = |verb: &str, args: Value| -> Result<Value> {
            invoke_frontend(entry, &sock, "mux", verb, args)?.ok_or_else(|| "no response".into())
        };
        let selection = if human {
            json!({"text":mux.lock().map_err(|_|"mux lock")?.copy_selection()})
        } else {
            invoke("selection", json!({"session":"local-1"}))?
        };
        assert_eq!(selection, json!({"text":"hello漢"}));

        // Verify Option+Drag rectangular block selection matches identically across UI, CLI, and MCP.
        let block_events = {
            let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
            let shell = ctrl.runtime_mut().shell_mut();
            shell
                .terminal_mut()
                .feed_bytes(b"\x1b[2J\x1b[H\x1b[?1000l\x1b[?1006laa bb cc\r\n11 22 33");
            let (scene, _) = shell.build_scene(1440, 900, 1., 0)?;
            let r0 = scene
                .texts
                .iter()
                .find(|t| t.id == "term_run_0_0")
                .ok_or("row0")?;
            let r1 = scene
                .texts
                .iter()
                .find(|t| t.id == "term_run_1_0")
                .ok_or("row1")?;
            let x0 = r0.x + 8.06 * 3.5;
            let y0 = r0.y + 10.0;
            let x1 = r1.x + 8.06 * 4.5;
            let y1 = r1.y + 10.0;
            InjectBatchParams {
                surface: Some("mux".into()),
                extra: Default::default(),
                events: vec![
                    InjectEvent::KeyDown {
                        key: "alt".into(),
                        modifiers: vec![],
                    },
                    InjectEvent::PointerDown {
                        x: x0,
                        y: y0,
                        button: None,
                        target_id: None,
                    },
                    InjectEvent::PointerMove { x: x1, y: y1 },
                    InjectEvent::PointerUp {
                        x: x1,
                        y: y1,
                        button: None,
                    },
                    InjectEvent::KeyUp {
                        key: "alt".into(),
                        modifiers: vec![],
                    },
                ],
            }
        };
        if human {
            mux.lock()
                .map_err(|_| "mux lock")?
                .runtime_mut()
                .inject_in_viewport(&block_events, 1440, 900)?;
        } else {
            let reply = invoke_frontend(
                entry,
                &sock,
                "mux",
                "inject",
                serde_json::to_value(&block_events)?,
            )?
            .ok_or("missing block selection gesture reply")?;
            assert_eq!(reply["dispatched_count"], 5, "{reply}");
        }
        let block_selection = if human {
            json!({"text":mux.lock().map_err(|_|"mux lock")?.copy_selection()})
        } else {
            invoke("selection", json!({"session":"local-1"}))?
        };
        assert_eq!(block_selection, json!({"text":"bb\n22"}));
        let mut expected = String::new();
        let mut replies = vec![];
        if paste {
            for (idx, text) in ["hello漢\nworld", "draft\nline", "!"]
                .into_iter()
                .enumerate()
            {
                if idx == 1 {
                    mux.lock()
                        .map_err(|_| "mux lock")?
                        .runtime_mut()
                        .shell_mut()
                        .terminal_mut()
                        .feed_bytes(b"\x1b[?2004l");
                }
                let reply = if human {
                    json!({"action":mux.lock().map_err(|_|"mux lock")?.paste_clipboard(text)?})
                } else {
                    invoke("paste", json!({"session":"local-1","text":text}))?
                };
                assert_eq!(reply["action"], "paste:pty_stream", "{reply}");
                if idx == 0 {
                    expected.push_str(&format!("\x1b[200~{text}\x1b[201~"));
                } else {
                    expected.push_str(text);
                }
                until(|| Ok(fs::metadata(&observed)?.len() >= expected.len() as u64))?;
                replies.push(reply);
            }
        }
        if !human {
            let rejected = if paste {
                invoke("paste", json!({"session":"stale","text":"not sent"}))?
            } else {
                invoke("selection", json!({"session":"stale"}))?
            };
            assert!(
                rejected
                    .as_str()
                    .is_some_and(|s| s.contains("terminal focus changed")),
                "{rejected}"
            );
        }
        if inject_duplicate_leaf {
            // REAL fixture-level duplicate paste delivery to the raw PTY: final session &
            // selections match identically while real PTY wire bytes receive the extra payload.
            let _ = invoke("paste", json!({"session":"local-1","text":"!"}))?;
            until(|| Ok(fs::metadata(&observed)?.len() > expected.len() as u64))?;
        }
        thread::sleep(Duration::from_millis(80));
        let bytes = fs::read_to_string(&observed)?;
        if !inject_duplicate_leaf {
            assert_eq!(bytes, expected);
        }
        let rt = mux.lock().map_err(|_| "mux lock")?;
        Ok(
            json!({"selection":selection,"block_selection":block_selection,"replies":replies,"wire":bytes,"session":rt.runtime().shell().terminal().session_id()}),
        )
    })();
    fixture.shutdown()?;
    daemon.stop();
    outcome
}
fn replay(paste: bool) -> Result {
    let route = if paste { "mux.paste" } else { "mux.selection" };
    let mut traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let trace = exercise(entry, paste, false)?;
        println!(
            "{}",
            json!({"action":route,"entry":format!("{entry:?}"),"trace":trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, route)?;
    let fault = exercise(Entry::Mcp, paste, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["selection", "block_selection", "session"],
        route,
    )?;
    println!(
        "{}",
        json!({"action":route,"case":"Shift-drag and explicit text on isolated raw PTY","status":"verified"})
    );
    Ok(())
}
pub(super) fn selection() -> Result {
    replay(false)
}
pub(super) fn paste() -> Result {
    replay(true)
}
