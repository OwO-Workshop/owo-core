use super::*;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::mux_controller::{HostEffect, RecordingHostEffectExecutor};

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let effects = Arc::new(Mutex::new(Vec::<String>::new()));
    let fixture = MuxControlFixture::builder(format!("t5l-{entry:?}")).spawn()?;
    let root = fixture.root().to_path_buf();
    let socket = fixture.socket().to_path_buf();
    {
        let captured = effects.clone();
        let mut ctrl = fixture.controller().lock().map_err(|_| "runtime")?;
        ctrl.runtime_mut().set_link_opener(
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
    }
    fs::write(root.join("my file.rs"), "hello")?;
    fs::create_dir(root.join("src"))?;
    let mux = Arc::clone(fixture.controller());
    let result = (|| -> Result<Value> {
        let mut observer = fixture.hub().connect_client()?;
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
        for (idx, (text, want)) in [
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
        ]
        .into_iter()
        .enumerate()
        {
            let (x, y) = {
                let mut ctrl = mux.lock().map_err(|_| "runtime")?;
                let shell = ctrl.runtime_mut().shell_mut();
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
                        let mut ctrl = mux.lock().map_err(|_| "runtime")?;
                        let rt = ctrl.runtime_mut();
                        rt.inject_in_viewport(
                            &InjectBatchParams {
                                events: vec![InjectEvent::PointerMove { x, y }],
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                        )?;
                        let (hover_scene, _) = rt.build_scene(1440, 900, 1.)?;
                        assert!(
                            hover_scene
                                .quads
                                .iter()
                                .any(|q| q.id.starts_with("term_link_hover_")),
                            "hovering link {text} must emit underline preview quad"
                        );
                        let mut sink = RecordingHostEffectExecutor::new();
                        let plain_outcome = ctrl.handle_input(
                            &InjectBatchParams {
                                events: plain_events,
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                            false,
                            &mut sink,
                        );
                        let _ = plain_outcome.result?;
                        assert!(
                            !sink
                                .executed
                                .iter()
                                .any(|effect| matches!(effect, HostEffect::HyperlinkOpen { .. })),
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
                        let mut ctrl = mux.lock().map_err(|_| "runtime")?;
                        let mut sink = RecordingHostEffectExecutor::new();
                        let outcome = ctrl.handle_input(
                            &InjectBatchParams {
                                events,
                                surface: Some("mux".into()),
                                extra: Default::default(),
                            },
                            1440,
                            900,
                            false,
                            &mut sink,
                        );
                        let _ = outcome.result?;
                        let link = sink.executed.into_iter().find_map(|effect| match effect {
                            HostEffect::HyperlinkOpen {
                                url,
                                row,
                                column,
                                session,
                            } => Some((row, column, session, url)),
                            _ => None,
                        });
                        let (row, column, session, url) =
                            link.ok_or_else(|| format!("missing UI request for {text}"))?;
                        let request = ctrl
                            .link_request_for_open(row, column, session, url)
                            .ok_or_else(|| format!("missing link request for {text}"))?;
                        assert!(ctrl.collect_host_effects().host.is_empty());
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
            if inject_duplicate_leaf && idx == 0 {
                // REAL fixture-level duplicate `mux.open_link` invocation through `owod`: final
                // UI state matches identically while real opener effects count becomes 2.
                let _ = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "mux",
                    "open_link",
                    json!({"row":0,"column":2}),
                )?;
            }
            thread::sleep(Duration::from_millis(30));
            let delta = count()? - n;
            if !inject_duplicate_leaf || idx != 0 {
                assert_eq!(
                    delta,
                    usize::from(want.is_some()),
                    "{entry:?} {text} {result}"
                );
            }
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
        Ok(json!({
            "state": state()?,
            "traces": traces,
        }))
    })();
    fixture.shutdown()?;
    result
}

pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Simulator, Entry::Cli, Entry::Mcp] {
        traces.push(exercise(entry, false)?);
    }
    assert_parity_traces_match(&traces, "mux.open_link")?;
    let fault = exercise(Entry::Mcp, true)?;
    assert_real_fault_rejected(&traces[0], &fault, &["state"], "mux.open_link")?;
    println!(
        "{}",
        json!({"action":"mux.open_link","case":"terminal URL, OSC 8, local file, directory and rejection with injected opener","status":"verified"})
    );
    Ok(())
}
