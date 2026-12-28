use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};

fn exercise(entry: Entry, root: &Path) -> Result<Vec<Value>> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(root.to_owned()),
    )?
    .with_owo_home(root.to_owned());
    let effects = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = effects.clone();
    rt.set_link_opener(
        socket.clone(),
        Arc::new(move |target| {
            captured
                .lock()
                .map_err(|_| std::io::Error::other("capture lock"))?
                .push(target.into());
            if target.ends_with("/slow") {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "native handler timed out",
                ));
            }
            Ok(())
        }),
    );
    fs::write(root.join("my file.rs"), "hello")?;
    fs::create_dir(root.join("src"))?;
    let mux = Arc::new(Mutex::new(rt));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let path = socket.clone();
        let rt = mux.clone();
        let signal = stop.clone();
        thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
    };
    let result = (|| -> Result<Vec<Value>> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            Ok(observer
                .service_discover(Some("mux"), true)?
                .products
                .iter()
                .any(|p| p.online))
        })?;
        let mut state = || -> Result<_> {
            let s = observer.dispatch_dynamic("mux", "status", Default::default(), None)?;
            Ok(json!([
                s["biome"],
                s["chrome_style"],
                s["skin"],
                s["pty_attached"]
            ]))
        };
        let before = state()?;
        let mut traces = Vec::new();
        for (text, want) in [
            (
                "(https://example.org/docs).",
                Some("https://example.org/docs"),
            ),
            (
                "\x1b]8;;https://example.org/explicit\x07label\x1b]8;;\x07",
                Some("https://example.org/explicit"),
            ),
            ("'my file.rs:12:3'", Some("my file.rs")),
            ("./src", Some("src")),
            ("https://example.org/slow", Some("https://example.org/slow")),
            ("./missing.rs", None),
            ("file://remote/dir", None),
        ] {
            let (x, y) = {
                let mut rt = mux.lock().map_err(|_| "runtime")?;
                let shell = rt.shell_mut();
                shell
                    .terminal_mut()
                    .feed_bytes(format!("\x1b[2J\x1b[H{text}").as_bytes());
                let (_, rects) = shell.build_scene(1440, 900, 1., 0)?;
                let vp = rects
                    .iter()
                    .find(|r| r.id == "terminal_viewport")
                    .ok_or("missing viewport")?;
                (vp.x + 30., vp.y + 12.)
            };
            let count =
                || -> Result<usize> { Ok(effects.lock().map_err(|_| "effect lock")?.len()) };
            let n = count()?;
            let result = match entry {
                Entry::Simulator => {
                    // Hovering over the link emits a visible underline preview without launching,
                    // and plain left-click without Command must NOT open the link.
                    let plain_events = vec![
                        InjectEvent::PointerMove { x, y },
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
                            count: 1,
                            target_id: None,
                            meta: false,
                        },
                        InjectEvent::PointerUp { x, y, button: None },
                    ];
                    {
                        let mut rt = mux.lock().map_err(|_| "runtime")?;
                        rt.inject_in_viewport(
                            &InjectBatchParams {
                                events: vec![InjectEvent::PointerMove { x, y }],
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                        )?;
                        let (hover_scene, _) = rt.shell_mut().build_scene(1440, 900, 1., 0)?;
                        assert!(
                            hover_scene
                                .quads
                                .iter()
                                .any(|q| q.id.starts_with("term_link_hover_")),
                            "hovering link {text} must emit underline preview quad"
                        );
                        rt.inject_in_viewport(
                            &InjectBatchParams {
                                events: plain_events,
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                        )?;
                        assert!(
                            rt.take_link_request().is_none(),
                            "plain left-click without Command must not launch {text}"
                        );
                    }
                    let events = vec![
                        InjectEvent::KeyDown {
                            key: "cmd".into(),
                            modifiers: vec!["cmd".into()],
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
                            count: 1,
                            target_id: None,
                            meta: false,
                        },
                        InjectEvent::PointerUp { x, y, button: None },
                        InjectEvent::KeyUp {
                            key: "cmd".into(),
                            modifiers: Vec::new(),
                        },
                    ];
                    let request = {
                        let mut rt = mux.lock().map_err(|_| "runtime")?;
                        rt.inject_in_viewport(
                            &InjectBatchParams {
                                events,
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                        )?;
                        let request = rt
                            .take_link_request()
                            .ok_or_else(|| format!("missing UI request for {text}"))?;
                        assert!(rt.take_link_request().is_none());
                        request
                    };
                    match request() {
                        Ok(reply) => Value::Object(reply),
                        Err(err) => Value::String(err.to_string()),
                    }
                }
                _ => invoke_frontend(
                    entry,
                    &socket,
                    "mux",
                    "open_link",
                    json!({"row":0,"column":2}),
                )?
                .ok_or("missing reply")?,
            };
            thread::sleep(Duration::from_millis(30));
            let delta = count()? - n;
            assert_eq!(
                delta,
                usize::from(want.is_some()),
                "{entry:?} {text} {result}"
            );
            if let Some(target) = want {
                if target.ends_with("/slow") {
                    assert!(
                        result
                            .as_str()
                            .is_some_and(|s| s.contains("native handler timed out")),
                        "{result}"
                    );
                } else {
                    assert_eq!(result["opened"], true, "{result}");
                }
                let expected = if target.starts_with("https:") {
                    target.to_owned()
                } else {
                    root.join(target).canonicalize()?.display().to_string()
                };
                assert_eq!(
                    effects.lock().map_err(|_| "effect lock")?.last(),
                    Some(&expected)
                );
            } else {
                assert!(
                    result
                        .as_str()
                        .is_some_and(|s| s.contains("local target unavailable")),
                    "{result}"
                );
            }
            let after = state()?;
            assert_eq!(before, after);
            let trace = json!({"target":want,"effects":delta,"state":after,"result":if text.ends_with("/slow"){"timeout"}else if want.is_some(){"opened"}else{"unavailable"}});
            println!(
                "{}",
                json!({"action":"mux.open_link","entry":format!("{entry:?}"),"trace":trace})
            );
            traces.push(trace);
        }
        Ok(traces)
    })();
    stop.store(true, Ordering::SeqCst);
    worker.join().map_err(|_| "Mux loop panic")??;
    result
}

pub(super) fn replay() -> Result {
    let mut baseline = None;
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5l-{}-{entry:?}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(entry, &root);
        fs::remove_dir_all(&root)?;
        let mut trace = result?;
        if let Some(expected) = &baseline {
            assert_eq!(&trace, expected)
        } else {
            baseline = Some(trace.clone())
        }
        trace[0]["effects"] = json!(2);
        assert_ne!(Some(trace), baseline);
    }
    println!(
        "{}",
        json!({"action":"mux.open_link","case":"terminal URL, OSC 8, local file, directory and rejection with injected opener","status":"verified"})
    );
    Ok(())
}
