//! Session tile replay. Mux runs its normal bridge on all three paths so
//! the independent view must observe external writes without echoing them.
use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    FixtureTempDir, IsolatedHub, MuxControlFixture, Result, RpcClient,
};
use owo_ctl::InjectEvent;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn tap(count: u8) -> InjectEvent {
    InjectEvent::KeyTap {
        key: "n".into(),
        modifiers: vec!["cmd".into()],
        count,
    }
}
fn click(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.,
        y: 0.,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.to_owned()),
        meta: false,
    }
}

fn state(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    let params = serde_json::from_value(json!({"service_id":"ptyd","key":"overview"}))?;
    let reply = observer.call_raw("state.get", params)?;
    let payload = &reply["entries"][0]["payload"];
    Ok(json!([payload["session_count"], payload["live_pty_count"]]))
}

fn observed(fixture: &MuxControlFixture) -> Result<Value> {
    Ok(serde_json::to_value(
        fixture
            .controller()
            .lock()
            .map_err(|_| "mux lock")?
            .runtime()
            .shell()
            .custom_session_presets(),
    )?)
}

// First call resolves the seed session. The next real owner dispatch times
// out before committing. A retry would increment attempts again.
struct TimedOutWorkspace {
    root: std::path::PathBuf,
    attempts: std::sync::atomic::AtomicUsize,
}

impl owo_ptyd::WorkspaceResolver for TimedOutWorkspace {
    fn resolve_workspace_uri(
        &self,
        _: &owo_ptyd::WorkspaceUri,
    ) -> std::result::Result<std::path::PathBuf, owo_ptyd::PtydError> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(self.root.clone());
        }
        Err(owo_ptyd::PtydError::Ctl(owo_ctl::CtlError::Timeout(
            "workspace unavailable".into(),
        )))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Catalog,
    Close,
    Quick,
    Launch,
    Timeout,
}

fn edit(fixture: &MuxControlFixture, name: &str, command: &str, icon: &str) -> Result {
    let mut actions = if name == "Check" {
        vec![tap(2), click("session_picker_new_preset")]
    } else {
        vec![click("session_picker_edit_check")]
    };
    let select = InjectEvent::KeyTap {
        key: "a".into(),
        modifiers: vec!["cmd".into()],
        count: 1,
    };
    actions.extend([
        select.clone(),
        InjectEvent::Text { text: name.into() },
        click("session_picker_preset_cmd"),
        select,
        InjectEvent::Text {
            text: command.into(),
        },
        click(&format!("session_picker_preset_icon_{icon}")),
        click("session_picker_preset_save"),
    ]);
    let _ = fixture.inject_typed(&actions)?;
    Ok(())
}

fn exercise(
    entry: Entry,
    root: &Path,
    scenario: Scenario,
    inject_duplicate_leaf: bool,
) -> Result<Value> {
    let close = scenario == Scenario::Close;
    let launch = !matches!(scenario, Scenario::Catalog | Scenario::Close);
    let quick = scenario == Scenario::Quick;
    let timeout = scenario == Scenario::Timeout;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let resolver = Arc::new(TimedOutWorkspace {
        root: root.to_owned(),
        attempts: 0.into(),
    });
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    let cwd = if timeout {
        service.set_workspace_resolver(resolver.clone());
        Path::new("local:timeout")
    } else {
        root
    };
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title":"Base","session_id":"local-1","program":"/bin/cat","cwd":cwd
        }))?,
        None,
    )?;
    until(|| Ok(state(&mut observer)? == json!([1, 1])))?;
    if close {
        observer.dispatch_dynamic("ptyd","session_create",serde_json::from_value(json!({
            "title":"To close","session_id":"local-2","program":"/bin/sh","cwd":cwd,
            "args":["-c","trap 'trap \"\" HUP TERM; echo closed >> marker; exit 0' HUP TERM; echo ready > ready; while :; do read -r line; done"]
        }))?,None)?;
        until(|| Ok(state(&mut observer)? == json!([2, 2]) && root.join("ready").exists()))?;
    }
    let mut preset = json!({"id":"check","name":"Check","agent_kind":"shell","workspace_mode":"current","command":"/bin/sh","args":["-c","printf '%s\\n' \"$1\" >> marker; exec /bin/cat","demo","two words"]});
    if launch && !quick {
        observer.dispatch_dynamic(
            "ptyd",
            "preset",
            serde_json::from_value(json!({"op":"upsert","preset":preset}))?,
            None,
        )?;
        until(|| Ok(state(&mut observer)? == json!([1, 1])))?;
    }

    let fixture = MuxControlFixture::builder(format!("t5p-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(cwd.to_owned())
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let result = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        observer.call_raw(
            "events.subscribe",
            serde_json::from_value(json!({"topics":["ptyd.session.changed"]}))?,
        )?;
        let frontend = |verb: &str, args: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", verb, args)?
                .ok_or_else(|| "missing frontend reply".into())
        };
        let mut outcomes = Vec::new();
        if close {
            until(|| {
                Ok(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .runtime()
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|row| row.id == "local-2"))
            })?;
            if matches!(entry, Entry::Simulator) {
                let _ = fixture.inject_typed(&[InjectEvent::PointerHold {
                    x: 0.,
                    y: 0.,
                    duration_ms: 1650,
                    button: Some("left".into()),
                    target_id: Some("session_close_local-2".into()),
                }])?;
            } else {
                let reply = frontend("session_close", json!({"session_id":"local-2"}))?;
                assert_eq!(reply["closed"], true, "{reply}");
            }
            until(|| Ok(state(&mut observer)? == json!([1, 1]) && root.join("marker").exists()))?;
        } else if quick {
            if matches!(entry, Entry::Simulator) {
                let _ = fixture.inject_typed(&[
                    tap(1),
                    InjectEvent::AdvanceMs {
                        ms: owo_mux::headless::DOUBLE_TAP_WINDOW_MS,
                    },
                ])?;
            } else {
                let reply = frontend(
                    "session_create",
                    json!({"title":"Terminal","cwd":cwd,"agent":"shell"}),
                )?;
                assert!(reply["session"].is_object(), "{reply}");
            }
            until(|| Ok(state(&mut observer)? == json!([2, 2])))?;
        } else if launch {
            until(|| Ok(observed(&fixture)? == json!([preset])))?;
            if matches!(entry, Entry::Simulator) {
                let _ = fixture.inject_typed(&[tap(2), click("session_picker_custom_check")])?;
            } else {
                let reply = frontend(
                    "session_create",
                    json!({"preset_id":"check","title":"Check","cwd":cwd}),
                )?;
                if timeout {
                    assert!(
                        reply.as_str().is_some_and(|s| s.contains("TIMEOUT")),
                        "{reply}"
                    );
                } else {
                    assert_eq!(reply["session"]["title"], "Check", "{reply}");
                }
            }
            if timeout {
                until(|| Ok(resolver.attempts.load(Ordering::SeqCst) >= 2))?;
            } else {
                until(|| {
                    Ok(state(&mut observer)? == json!([2, 2]) && root.join("marker").exists())
                })?;
            }
        } else {
            for (name, icon) in [("Check", "helper"), ("Renamed", "folder")] {
                preset["name"] = json!(name);
                preset["icon"] = json!(icon);
                preset["command"] = json!(if name == "Check" {
                    "/bin/sh"
                } else {
                    "/bin/zsh"
                });
                preset["args"] = json!(["-c", "echo two words", ""]);
                if matches!(entry, Entry::Simulator) {
                    edit(
                        &fixture,
                        name,
                        &format!(
                            "{} -c 'echo two words' ''",
                            preset["command"].as_str().ok_or("command")?
                        ),
                        icon,
                    )?;
                } else {
                    let saved = frontend("preset", json!({"op":"upsert","preset":preset}))?;
                    assert_eq!(saved["presets"], json!([preset]), "{saved}");
                }
                until(|| {
                    let listed = observer.dispatch_dynamic(
                        "ptyd",
                        "preset",
                        serde_json::from_value(json!({"op":"list"}))?,
                        None,
                    )?;
                    Ok(
                        listed["presets"] == json!([preset])
                            && observed(&fixture)? == listed["presets"],
                    )
                })?;
                let items = observed(&fixture)?;
                if !matches!(entry, Entry::Simulator) {
                    assert_eq!(frontend("preset", json!({"op":"list"}))?["presets"], items);
                    assert_eq!(
                        frontend("preset", json!({"op":"get","id":"check"}))?["preset"],
                        items[0]
                    );
                }
                outcomes.push(items);
            }
            let mut bad = preset.clone();
            bad["command"] = json!("");
            let mut bad_icon = preset.clone();
            bad_icon["icon"] = json!("not-allowlisted");
            if matches!(entry, Entry::Simulator) {
                assert!(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .runtime_mut()
                    .shell_mut()
                    .upsert_custom_session_preset(serde_json::from_value(bad)?, false, 1001)
                    .is_err());
                assert!(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .runtime_mut()
                    .shell_mut()
                    .upsert_custom_session_preset(serde_json::from_value(bad_icon)?, false, 1002)
                    .is_err());
            } else {
                let rejected = frontend("preset", json!({"op":"upsert","preset":bad}))?;
                assert!(
                    rejected
                        .as_str()
                        .is_some_and(|s| s.contains("command must")),
                    "{rejected}"
                );
                let rejected_icon = frontend("preset", json!({"op":"upsert","preset":bad_icon}))?;
                assert!(
                    rejected_icon
                        .as_str()
                        .is_some_and(|s| s.contains("unsupported preset icon")),
                    "{rejected_icon}"
                );
            }
            assert_eq!(observed(&fixture)?, json!([preset]));
            if matches!(entry, Entry::Simulator) {
                let _ = fixture.click_target("session_picker_custom_del_check")?;
            } else {
                assert_eq!(
                    frontend("preset", json!({"op":"remove","id":"check"}))?["presets"],
                    json!([])
                );
            }
            until(|| {
                Ok(observed(&fixture)? == json!([])
                    && fs::read_to_string(data.join("session-presets.json"))? == "[]")
            })?;
        }
        if inject_duplicate_leaf {
            // REAL fixture-level preset upsert + remove bounce through `owod`:
            // final catalog, state, and marker stay identical while `ptyd.session.changed`
            // `events` advances by +2.
            let bounce = json!({
                "id": "fault-bounce",
                "name": "Fault Bounce",
                "agent_kind": "shell",
                "workspace_mode": "current",
                "command": "/bin/sh",
                "args": []
            });
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "preset",
                json!({"op": "upsert", "preset": bounce}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "preset",
                json!({"op": "remove", "id": "fault-bounce"}),
            )?;
            until(|| {
                Ok(!observed(&fixture)?
                    .as_array()
                    .is_some_and(|a| a.iter().any(|p| p["id"] == "fault-bounce")))
            })?;
        }
        // Observe past the bridge's two-second bootstrap retry window after a timeout.
        thread::sleep(Duration::from_millis(if timeout { 2500 } else { 150 }));
        let counts = state(&mut observer)?;
        let events = observer
            .drain_notifications()
            .iter()
            .filter(|m| m.as_str() == "event.emit")
            .count();
        let marker = match fs::read_to_string(root.join("marker")) {
            Ok(value) => value,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        assert_eq!(
            resolver.attempts.load(Ordering::SeqCst),
            if timeout { 2 } else { 0 }
        );
        let launched = launch && !timeout;
        let expected_events = (if timeout {
            0
        } else if launch || close {
            1
        } else {
            3
        }) + if inject_duplicate_leaf { 2 } else { 0 };
        assert_eq!(events, expected_events);
        assert_eq!(
            marker,
            if close {
                "closed\n"
            } else if launched && !quick {
                "two words\n"
            } else {
                ""
            }
        );
        assert_eq!(
            counts,
            if launched {
                json!([2, 2])
            } else {
                json!([1, 1])
            }
        );
        Ok(json!({
            "timeout": timeout,
            "outcomes": outcomes,
            "state": counts,
            "events": events,
            "marker": marker,
            "catalog": observed(&fixture)?
        }))
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}

fn replay(case: Scenario) -> Result {
    let launch = case != Scenario::Catalog;
    let timeout = case == Scenario::Timeout;
    let action = if case == Scenario::Close {
        "ptyd.session_close"
    } else if launch {
        "ptyd.session_create"
    } else {
        "ptyd.preset"
    };
    let scenario = if case == Scenario::Close {
        "close"
    } else if case == Scenario::Quick {
        "quick"
    } else if timeout {
        "timeout"
    } else if launch {
        "launch"
    } else {
        "catalog"
    };
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("t5p-{scenario}-{label}"))?;
        let trace = exercise(entry, root.path(), case, false)?;
        println!("{}", json!({"action":action,"entry":label,"trace":trace}));
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, action)?;
    let fault_root = FixtureTempDir::new(&format!("t5p-{scenario}-fault"))?;
    let fault = exercise(Entry::Mcp, fault_root.path(), case, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["timeout", "outcomes", "state", "marker", "catalog"],
        action,
    )?;
    println!(
        "{}",
        json!({"action":action,"case":if case==Scenario::Close{"hold to close"}else if case==Scenario::Quick{"single tap terminal"}else if timeout{"workspace timeout"}else if launch{"saved tile launch"}else{"save, inspect, edit, reject and delete"},"duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

pub(super) fn catalog() -> Result {
    replay(Scenario::Catalog)
}
pub(super) fn launch() -> Result {
    replay(Scenario::Quick)?;
    replay(Scenario::Launch)?;
    replay(Scenario::Timeout)
}
pub(super) fn close() -> Result {
    replay(Scenario::Close)
}

fn exercise_agent(entry: Entry, root: &Path, inject_duplicate_leaf: bool) -> Result<Value> {
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let mut daemon = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&data))?,
    )?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title": "Base",
            "session_id": "local-1",
            "program": "/bin/cat",
            "cwd": root
        }))?,
        None,
    )?;
    until(|| Ok(state(&mut observer)? == json!([1, 1])))?;

    let fixture = MuxControlFixture::builder(format!("t5-agent-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.to_owned())
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let result = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        observer.call_raw(
            "events.subscribe",
            serde_json::from_value(json!({"topics":["ptyd.session.changed"]}))?,
        )?;
        let frontend = |verb: &str, args: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", verb, args)?
                .ok_or_else(|| "missing frontend reply".into())
        };

        let pi = json!({
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "/bin/sh",
            "args": ["-c", "echo PI_READY > marker; exec /bin/cat"],
            "process_aliases": ["pi", "pi-coding-agent"],
            "icon": "helper",
            "show_in_picker": true
        });
        if matches!(entry, Entry::Simulator) {
            let upserted = observer.dispatch_dynamic(
                "ptyd",
                "agent",
                serde_json::from_value(json!({"op": "upsert", "agent": pi}))?,
                None,
            )?;
            assert_eq!(upserted["agent"]["id"], json!("pi"));
        } else {
            let upserted = frontend("agent", json!({"op": "upsert", "agent": pi}))?;
            assert_eq!(upserted["agent"]["id"], json!("pi"));
            assert_eq!(upserted["agents"].as_array().map(Vec::len), Some(10));

            let listed = frontend("agent", json!({"op": "list"}))?;
            assert_eq!(listed["agents"].as_array().map(Vec::len), Some(10));
            let got = frontend("agent", json!({"op": "get", "id": "pi"}))?;
            assert_eq!(got["agent"]["monogram"], json!("PI"));

            // Reserved ID override fails closed without mutating disk.
            let rejected = frontend(
                "agent",
                json!({"op": "upsert", "agent": {"schema_version": 1, "id": "shell", "name": "Bad"}}),
            )?;
            assert!(rejected
                .as_str()
                .is_some_and(|s| s.contains("reserved agent id")));
        }

        // Live Mux bridge observes the upserted `pi` manifest via `ptyd.agent --op list` sync.
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .agent_registry()
                .get("pi")
                .is_some())
        })?;

        // Preset creation parity referencing the `pi` manifest command.
        let pi_preset = json!({
            "id": "pi-preset",
            "name": "Pi Preset",
            "agent_kind": "pi",
            "icon": "helper",
            "workspace_mode": "current",
            "command": "pi",
            "args": ["--continue"]
        });
        if matches!(entry, Entry::Simulator) {
            let select = InjectEvent::KeyTap {
                key: "a".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            };
            let _ = fixture.inject_typed(&[
                tap(2),
                click("session_picker_new_preset"),
                select.clone(),
                InjectEvent::Text {
                    text: "Pi Preset".into(),
                },
                click("session_picker_preset_cmd"),
                select,
                InjectEvent::Text {
                    text: "pi --continue".into(),
                },
                click("session_picker_preset_icon_helper"),
                click("session_picker_preset_save"),
                InjectEvent::KeyTap {
                    key: "Escape".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ])?;
        } else {
            let saved = frontend("preset", json!({"op": "upsert", "preset": pi_preset}))?;
            assert_eq!(saved["presets"], json!([pi_preset]));
        }
        until(|| {
            let listed = observer.dispatch_dynamic(
                "ptyd",
                "preset",
                serde_json::from_value(json!({"op": "list"}))?,
                None,
            )?;
            Ok(listed["presets"] == json!([pi_preset]) && observed(&fixture)? == json!([pi_preset]))
        })?;

        // Launch the `pi` manifest session across Mux UI (`⌘N×2` -> `session_picker_agent_pi`),
        // CLI (`ptyd.session_create preset_id=pi`), and MCP (`ptyd.session_create preset_id=pi`).
        if matches!(entry, Entry::Simulator) {
            let _ = fixture.inject_typed(&[tap(2)])?;
            {
                let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                let (_scene, hits) = ctrl.runtime_mut().build_scene(1024, 768, 1.0)?;
                assert!(
                    hits.iter().any(|r| r.id == "session_picker_agent_pi"),
                    "live Mux Session Picker must expose Pi manifest card"
                );
            }
            let _ = fixture.click_target("session_picker_agent_pi")?;
        } else {
            let unknown = frontend(
                "session_create",
                json!({"title": "Missing", "preset_id": "nonexistent-preset", "cwd": root}),
            )?;
            assert!(
                unknown.as_str().is_some_and(|s| s.to_lowercase().contains("preset")),
                "unknown preset_id must fail closed: {unknown}"
            );
            let created = frontend(
                "session_create",
                json!({"session_id": "pi-t5", "title": "Pi", "preset_id": "pi", "cwd": root}),
            )?;
            assert_eq!(created["agent_profile"], json!("pi"));
        }
        until(|| {
            Ok(state(&mut observer)? == json!([2, 2])
                && fs::read_to_string(root.join("marker"))
                    .is_ok_and(|s| s.trim() == "PI_READY"))
        })?;

        // Wait for live Mux left rail to reflect the `pi` session with `"PI"` monogram in Boring mode.
        until(|| {
            let ctrl = mux.lock().map_err(|_| "mux lock")?;
            let rt = ctrl.runtime();
            let reg = rt.shell().agent_registry();
            Ok(rt.shell().left_rail().sessions().iter().any(|s| {
                s.kind == owo_mux::left_rail::SessionKind::agent("pi")
                    && s.monogram_with_registry(reg) == "PI"
            }))
        })?;

        let sessions_reply = observer.dispatch_dynamic(
            "ptyd",
            "session_list",
            serde_json::from_value(json!({}))?,
            None,
        )?;
        let pi_profile = sessions_reply["sessions"]
            .as_array()
            .and_then(|arr| {
                arr.iter().find_map(|s| {
                    let prof = s.get("agent_profile").and_then(Value::as_str)?;
                    (prof == "pi").then_some(prof.to_owned())
                })
            })
            .ok_or("missing live pi session in ptyd.session_list")?;

        // Remove `pi` manifest and verify live Mux drops it from its synced AgentRegistry.
        let removed: Value = if matches!(entry, Entry::Simulator) {
            Value::Object(observer.dispatch_dynamic(
                "ptyd",
                "agent",
                serde_json::from_value(json!({"op": "remove", "id": "pi"}))?,
                None,
            )?)
        } else {
            frontend("agent", json!({"op": "remove", "id": "pi"}))?
        };
        assert_eq!(removed["removed"], json!("pi"));
        assert_eq!(removed["agents"].as_array().map(Vec::len), Some(9));
        assert!(!data.join("agents/pi.json").exists());
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .agent_registry()
                .get("pi")
                .is_none())
        })?;

        if inject_duplicate_leaf {
            // REAL fixture-level agent upsert + remove bounce through `owod`:
            // final agent count, marker, and preset stay identical while `events` bumps 4 -> 6.
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "agent",
                json!({"op": "upsert", "agent": pi}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "agent",
                json!({"op": "remove", "id": "pi"}),
            )?;
            until(|| {
                Ok(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .runtime()
                    .shell()
                    .agent_registry()
                    .get("pi")
                    .is_none())
            })?;
        }

        thread::sleep(Duration::from_millis(100));
        let counts = state(&mut observer)?;
        let events = observer
            .drain_notifications()
            .iter()
            .filter(|m| m.as_str() == "event.emit")
            .count();
        // 1 agent upsert + 1 preset upsert + 1 session_create + 1 agent remove = 4 events (+2 on fault).
        assert_eq!(events, if inject_duplicate_leaf { 6 } else { 4 });
        Ok(json!({
            "agent_profile": pi_profile,
            "preset_agent_kind": observed(&fixture)?[0]["agent_kind"],
            "state": counts,
            "events": events,
            "marker": fs::read_to_string(root.join("marker"))?,
            "final_agent_count": removed["agents"].as_array().map(Vec::len),
        }))
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}

pub(super) fn agent() -> Result {
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("t5-agent-{label}"))?;
        let trace = exercise_agent(entry, root.path(), false)?;
        println!("{}", json!({"action":"ptyd.agent","entry":label,"trace":trace}));
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "ptyd.agent")?;
    let fault_root = FixtureTempDir::new("t5-agent-fault")?;
    let fault = exercise_agent(Entry::Mcp, fault_root.path(), true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &[
            "agent_profile",
            "preset_agent_kind",
            "state",
            "marker",
            "final_agent_count",
        ],
        "ptyd.agent",
    )?;
    println!(
        "{}",
        json!({"action":"ptyd.agent","case":"pi manifest, preset, launch, monogram and remove parity across Mux, CLI and MCP","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}
