//! Use an isolated raw PTY as the effect counter. No native pasteboard is touched.
use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::{
    audio_queue::MockAudioBackend,
    raster::SceneRasterTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};

fn exercise(entry: Entry, root: &Path, paste: bool) -> Result<Value> {
    let sock = root.join("owod.sock");
    let _hub = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let data = root.join("owner");
    fs::create_dir(&data)?;
    let mut daemon =
        PtydDaemon::start(sock.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
    until(|| Ok(daemon.is_connected()))?;
    let mut observer = RpcClient::connect(&sock, LIMIT)?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
           "title":"Clipboard","session_id":"local-1","program":"/bin/sh","cwd":root,
           "args":["-c","stty raw -echo && exec /bin/cat > observed"]
        }))?,
        None,
    )?;
    let observed = root.join("observed");
    until(|| Ok(observed.is_file()))?;
    let rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(root.to_owned()),
    )?
    .with_owo_home(root.to_owned());
    let mux = Arc::new(Mutex::new(rt));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let rt = mux.clone();
        let signal = stop.clone();
        let path = sock.clone();
        thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
    };
    let outcome = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .shell()
                .terminal()
                .is_attached())
        })?;
        let events = {
            let mut rt = mux.lock().map_err(|_| "mux lock")?;
            let shell = rt.shell_mut();
            shell
                .terminal_mut()
                .screen_mut()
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
            json!({"text":mux.lock().map_err(|_|"mux lock")?.shell().copy_selection()})
        } else {
            invoke("selection", json!({"session":"local-1"}))?
        };
        assert_eq!(selection, json!({"text":"hello漢"}));
        let mut expected = String::new();
        let mut replies = vec![];
        if paste {
            for text in ["hello漢\nworld", "draft\nline", "!"] {
                if !expected.is_empty() {
                    mux.lock()
                        .map_err(|_| "mux lock")?
                        .shell_mut()
                        .terminal_mut()
                        .screen_mut()
                        .feed_bytes(b"\x1b[?2004l");
                }
                let reply = if human {
                    json!({"action":mux.lock().map_err(|_|"mux lock")?.shell_mut().paste_clipboard(text)?})
                } else {
                    invoke("paste", json!({"session":"local-1","text":text}))?
                };
                if expected.is_empty() {
                    assert_eq!(reply["action"], "paste:pty_stream", "{reply}");
                    expected = format!("\x1b[200~{text}\x1b[201~");
                    until(|| Ok(fs::metadata(&observed)?.len() >= expected.len() as u64))?;
                } else {
                    assert_eq!(reply["action"], "paste:composer", "{reply}");
                }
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
        thread::sleep(Duration::from_millis(150));
        let bytes = fs::read_to_string(&observed)?;
        assert_eq!(bytes, expected);
        let rt = mux.lock().map_err(|_| "mux lock")?;
        let draft = rt.shell().terminal().composer_draft();
        assert_eq!(draft, if paste { "draft\nline!" } else { "" });
        Ok(
            json!({"selection":selection,"replies":replies,"wire":bytes,"draft":draft,"session":rt.shell().terminal().session_id()}),
        )
    })();
    stop.store(true, Ordering::SeqCst);
    worker.join().map_err(|_| "mux loop panic")??;
    daemon.stop();
    outcome
}
fn replay(paste: bool) -> Result {
    let route = if paste { "mux.paste" } else { "mux.selection" };
    let mut baseline = None;
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root =
            std::env::temp_dir().join(format!("clip-{}-{paste}-{entry:?}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(entry, &root, paste);
        fs::remove_dir_all(root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"action":route,"entry":format!("{entry:?}"),"trace":trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace)
        } else {
            baseline = Some(trace.clone())
        }
        let mut duplicate = trace;
        duplicate["wire"] = json!("duplicate");
        assert_ne!(baseline.as_ref(), Some(&duplicate));
    }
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
