//! Real PTY owner with a counted external viewer. No desktop applications are launched.
use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    FixtureTempDir, IsolatedHub, MuxControlFixture, Result, RpcClient,
};
use owo_ptyd::{CommandOutput, CommandRunner, MultiBoxError, PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Map, Value};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn state(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    let params = serde_json::from_value(json!({"service_id":"ptyd","key":"overview"}))?;
    let reply = observer.call_raw("state.get", params)?;
    let payload = &reply["entries"][0]["payload"];
    Ok(json!([payload["session_count"], payload["live_pty_count"]]))
}

#[derive(Default)]
struct Viewer {
    attempts: AtomicUsize,
    opened: AtomicUsize,
}
impl CommandRunner for Viewer {
    fn run(
        &self,
        program: &str,
        args: &[String],
    ) -> std::result::Result<CommandOutput, MultiBoxError> {
        assert!(matches!(program, "/usr/bin/open" | "xdg-open"));
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let arg = args
            .last()
            .ok_or_else(|| MultiBoxError::InvalidInput("missing file".into()))?;
        if arg.ends_with("slow.pdf") {
            return Err(MultiBoxError::Io {
                context: "test viewer".into(),
                source: std::io::ErrorKind::TimedOut.into(),
            });
        }
        assert!(arg.ends_with("report.html"));
        self.opened.fetch_add(1, Ordering::SeqCst);
        Ok(CommandOutput {
            status_code: 0,
            stdout: vec![],
            stderr: vec![],
        })
    }
}

fn rows(fixture: &MuxControlFixture) -> Result<Vec<owo_ctl::artifacts::ArtifactEntry>> {
    Ok(fixture
        .controller()
        .lock()
        .map_err(|_| "Mux lock")?
        .runtime()
        .shell()
        .right_panel()
        .artifacts
        .clone())
}

fn exercise(
    entry: Entry,
    root: &Path,
    open: bool,
    inject_duplicate_leaf: bool,
) -> Result<Value> {
    let data = root.join("ptyd");
    let files = data.join("artifacts/local-1");
    let sibling_session = data.join("artifacts/local-2");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&sibling_session)?;
    fs::write(sibling_session.join("other-session.md"), "not in session")?;
    let global_file = data.join("artifacts/global.md");
    fs::write(&global_file, "global artifact")?;
    fs::File::open(&global_file)?
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_050))?;
    for (index, name) in [
        "plan.md",
        "report.html",
        "gone.html",
        "slow.pdf",
        "offline.png",
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(files.join(name), "test preview")?;
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_100 - index as u64);
        fs::File::open(files.join(name))?.set_modified(modified)?;
    }

    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let viewer = Arc::new(Viewer::default());
    let mut config = PtydConfig::in_dir(&data);
    config.command_runner = viewer.clone();
    let service = PtydService::open(config)?;
    let cwd = root;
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

    let fixture = MuxControlFixture::builder(format!("art-{open}-{entry:?}"))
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

        // A fresh MCP client cannot discover a disconnected owner; CLI reports it as offline.
        let unavailable = |text: &str, verb: &str| {
            text.contains("UNAVAILABLE")
                || text.contains("offline")
                || text == format!("unknown or disabled MCP tool 'owo_ptyd_{verb}'")
        };
        let human = matches!(entry, Entry::Simulator);
        if human {
            let wakes_before = fixture.host_wake_count();
            let _ = fixture.click_target("right_tab_files")?;
            until(|| Ok(rows(&fixture)?.len() == 6))?;
            assert!(
                fixture.host_wake_count() > wakes_before,
                "ArtifactList reply must wake the host loop"
            );
        }
        let front = |action: &str, input: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", action, input)?
                .ok_or_else(|| "missing reply".into())
        };
        let entries: Vec<owo_ctl::artifacts::ArtifactEntry> = if human {
            rows(&fixture)?
        } else {
            let reply = front("artifact_list", json!({"session_id":"local-1"}))?;
            assert_eq!(reply["session_id"], "local-1", "{reply}");
            serde_json::from_value(reply["files"].clone())?
        };
        let names = entries
            .iter()
            .map(|item| item.title.clone())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            [
                "plan.md",
                "report.html",
                "gone.html",
                "slow.pdf",
                "offline.png",
                "global.md"
            ]
        );
        assert_eq!(viewer.attempts.load(Ordering::SeqCst), 0);
        let before = state(&mut observer)?;
        let mut outcomes = Vec::new();
        if open {
            fs::remove_file(files.join("gone.html"))?;
            for (name, expected) in [
                ("plan.md", "test preview"),
                ("report.html", "opened"),
                ("gone.html", "INVALID_PARAMS"),
                ("slow.pdf", "TIMEOUT"),
                ("offline.png", "UNAVAILABLE"),
            ] {
                if name == "offline.png" {
                    if inject_duplicate_leaf {
                        // REAL fixture-level duplicate `ptyd.artifact_open` on `report.html`
                        // before ptyd stops: outcomes/names stay identical while viewer opens bump 1 -> 2.
                        let _ = invoke_frontend(
                            Entry::Cli,
                            &socket,
                            "ptyd",
                            "artifact_open",
                            json!({"path": files.join("report.html")}),
                        )?;
                    }
                    daemon.stop();
                    thread::sleep(Duration::from_millis(100));
                }
                let path = files.join(name);
                if human {
                    let idx = rows(&fixture)?
                        .iter()
                        .position(|e| e.title == name)
                        .ok_or("row missing")?;
                    let _ = fixture.click_target(&format!("right_artifact_{idx}"))?;
                    if expected == "opened" {
                        until(|| Ok(viewer.opened.load(Ordering::SeqCst) == 1))?;
                    } else {
                        until(|| {
                            Ok(rows(&fixture)?
                                .iter()
                                .any(|e| e.title == name && e.preview.contains(expected)))
                        })?;
                    }
                } else {
                    let reply = front("artifact_open", json!({"path":path}))?;
                    match expected {
                        "opened" => assert_eq!(reply, json!({"opened":true,"path":path})),
                        "test preview" => assert_eq!(
                            reply,
                            json!({"opened":false,"path":path,"preview":expected})
                        ),
                        _ => assert!(
                            reply.as_str().is_some_and(|s| s.contains(expected)
                                || expected == "UNAVAILABLE" && unavailable(s, "artifact_open")),
                            "{reply}"
                        ),
                    }
                }
                outcomes.push(expected);
                if name == "slow.pdf" {
                    assert_eq!(state(&mut observer)?, before);
                }
            }
        } else {
            fs::write(files.join("fresh.txt"), "created after the first request")?;
            if human {
                // Closing and reopening Right Panel via Cmd+B through `mux.inject` must re-fetch
                // the Files tab without manual ⌘R or internal `.shell_mut()` poking.
                fixture.press_key("b", true, false)?;
                until(|| {
                    Ok(!mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .runtime()
                        .shell()
                        .right_panel()
                        .is_open)
                })?;
                fixture.press_key("b", true, false)?;
                until(|| Ok(rows(&fixture)?.first().is_some_and(|e| e.title == "fresh.txt")))?;
            } else {
                let reply = front("artifact_list", json!({"session_id":"local-1"}))?;
                assert_eq!(reply["files"][0]["title"], "fresh.txt");
            }
            outcomes.push("fresh.txt");
            assert_eq!(state(&mut observer)?, before);
            if inject_duplicate_leaf {
                // REAL fixture-level extraneous `ptyd.artifact_open` during read-only list:
                // outcomes/names stay identical while viewer opens bump 0 -> 1.
                let _ = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "ptyd",
                    "artifact_open",
                    json!({"path": files.join("report.html")}),
                )?;
            }
            daemon.stop();
            thread::sleep(Duration::from_millis(100));
            if human {
                mux.lock()
                    .map_err(|_| "mux lock")?
                    .runtime_mut()
                    .trigger_live_refresh();
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .runtime()
                        .shell()
                        .right_panel()
                        .artifact_list_error
                        .as_deref()
                        .is_some_and(|text| unavailable(text, "artifact_list")))
                })?;
            } else {
                let error = front("artifact_list", json!({"session_id":"local-1"}))?;
                assert!(
                    error
                        .as_str()
                        .is_some_and(|s| unavailable(s, "artifact_list")),
                    "{error}"
                );
            }
            outcomes.push("UNAVAILABLE");
        }
        let attempts = viewer.attempts.load(Ordering::SeqCst);
        let opened = viewer.opened.load(Ordering::SeqCst);
        let extra = usize::from(inject_duplicate_leaf);
        assert_eq!(attempts, (if open { 2 } else { 0 }) + extra);
        assert_eq!(opened, usize::from(open) + extra);
        Ok(
            json!({"session":before,"names":names,"outcomes":outcomes,"attempts":attempts,"opened":opened}),
        )
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}

fn replay(open: bool) -> Result {
    let action = if open {
        "ptyd.artifact_open"
    } else {
        "ptyd.artifact_list"
    };
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("a-{label}-{open}"))?;
        let trace = exercise(entry, root.path(), open, false)?;
        println!("{}", json!({"action":action,"entry":label,"trace":trace}));
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, action)?;
    let fault_root = FixtureTempDir::new(&format!("a-fault-{open}"))?;
    let fault = exercise(Entry::Mcp, fault_root.path(), open, true)?;
    assert_real_fault_rejected(&traces[0], &fault, &["session", "names", "outcomes"], action)?;
    println!(
        "{}",
        json!({"action":action,"case":if open{"preview, external launch, removal, viewer timeout and offline owner"}else{"session files"},"duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

pub(super) fn list() -> Result {
    replay(false)
}
pub(super) fn open() -> Result {
    replay(true)
}

fn exercise_set_cwd(entry: Entry, root: &Path, inject_fault_cwd: bool) -> Result<Value> {
    let data = root.join("ptyd");
    let dir_a = root.join("repo-a");
    let dir_b = root.join("repo-b");
    fs::create_dir_all(&dir_a)?;
    fs::create_dir_all(dir_b.join(".git"))?;
    fs::create_dir_all(dir_b.join(".owo/artifacts"))?;
    fs::write(dir_b.join(".owo/artifacts/repo-b.md"), "# Repo B artifact")?;

    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let service = PtydService::open(PtydConfig::in_dir(&data))?;
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title": "Base",
            "session_id": "local-1",
            "program": "/bin/cat",
            "cwd": dir_a
        }))?,
        None,
    )?;
    until(|| Ok(state(&mut observer)? == json!([1, 1])))?;

    let fixture = MuxControlFixture::builder(format!("scwd-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(dir_a.clone())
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
        let dir_b_str = dir_b.to_string_lossy().into_owned();
        let human = matches!(entry, Entry::Simulator);
        let front = |action: &str, input: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", action, input)?
                .ok_or_else(|| "missing reply".into())
        };
        let invalid_rejected = if human {
            let wakes_before = fixture.host_wake_count();
            let osc7 = format!("\x1b]7;file://localhost{dir_b_str}\x07\n");
            observer.dispatch_dynamic(
                "ptyd",
                "session_send",
                serde_json::from_value(json!({"session_id": "local-1", "input": osc7}))?,
                None,
            )?;
            until(|| {
                let list = observer.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
                Ok(list["sessions"][0]["session"]["cwd"].as_str() == Some(dir_b_str.as_str()))
            })?;
            let _ = fixture.click_target("right_tab_files")?;
            until(|| {
                Ok(rows(&fixture)?
                    .iter()
                    .any(|item| item.title == "repo-b.md"))
            })?;
            assert!(
                fixture.host_wake_count() > wakes_before,
                "OSC 7 CWD sync and ArtifactList reply must wake host loop"
            );
            // Invalid OSC 7 relative path is ignored and leaves ptyd session cwd unchanged.
            observer.dispatch_dynamic(
                "ptyd",
                "session_send",
                serde_json::from_value(json!({"session_id": "local-1", "input": "\x1b]7;file://localhostrelative/bad\x07\n"}))?,
                None,
            )?;
            thread::sleep(Duration::from_millis(80));
            let list = observer.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
            list["sessions"][0]["session"]["cwd"].as_str() == Some(dir_b_str.as_str())
        } else {
            let updated = front(
                "session_set_cwd",
                json!({"session_id": "local-1", "cwd": dir_b_str}),
            )?;
            assert_eq!(updated["session"]["cwd"], dir_b_str, "{updated}");
            let bad = front(
                "session_set_cwd",
                json!({"session_id": "local-1", "cwd": "relative/bad"}),
            )?;
            bad.as_str()
                .is_some_and(|text| text.contains("INVALID_PARAMS") || text.contains("invalid"))
        };
        assert!(invalid_rejected, "invalid relative cwd must fail closed");

        if inject_fault_cwd {
            // REAL fixture-level extraneous `ptyd.session_set_cwd` bounce (dir_a -> dir_b_str):
            // ALL final observable state (`cwd_matches`, `has_repo_b`, `invalid_rejected`) stays
            // identical while `owod`'s RPC journal records 3 real applied `session_set_cwd` calls
            // instead of 1!
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "session_set_cwd",
                json!({"session_id": "local-1", "cwd": dir_a}),
            )?;
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "ptyd",
                "session_set_cwd",
                json!({"session_id": "local-1", "cwd": dir_b_str}),
            )?;
        }

        let list = observer.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
        let observed_cwd = list["sessions"][0]["session"]["cwd"]
            .as_str()
            .ok_or("missing session cwd")?
            .to_owned();
        let arts = observer.dispatch_dynamic(
            "ptyd",
            "artifact_list",
            serde_json::from_value(json!({"session_id": "local-1"}))?,
            None,
        )?;
        let has_repo_b = arts["files"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|item| item["title"] == "repo-b.md"));
        assert!(
            has_repo_b,
            "artifact_list must see repo-b.md after cwd update: {arts:?}"
        );
        let applied_cwd_calls = fixture.hub().count_service_calls_where(
            "ptyd",
            "session_set_cwd",
            if inject_fault_cwd { 3 } else { 1 },
            |args| {
                args.get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.starts_with('/'))
            },
        )?;

        Ok(json!({
            "cwd_matches": observed_cwd == dir_b_str,
            "has_repo_b": has_repo_b,
            "invalid_rejected": invalid_rejected,
            "applied_cwd_calls": applied_cwd_calls,
        }))
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}

pub(super) fn set_cwd() -> Result {
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("scwd-{label}"))?;
        let trace = exercise_set_cwd(entry, root.path(), false)?;
        println!(
            "{}",
            json!({"action":"ptyd.session_set_cwd","entry":label,"trace":trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "ptyd.session_set_cwd")?;
    let fault_root = FixtureTempDir::new("scwd-fault")?;
    let fault = exercise_set_cwd(Entry::Mcp, fault_root.path(), true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["cwd_matches", "has_repo_b", "invalid_rejected"],
        "ptyd.session_set_cwd",
    )?;
    println!(
        "{}",
        json!({"action":"ptyd.session_set_cwd","case":"OSC 7 local CWD sync updates ptyd.db, spawn_configs, and artifact_list","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

pub(super) fn artifact_list_retries_after_ptyd_reconnect() -> Result {
    let hub = IsolatedHub::start("art-retry")?;
    let root = hub.root().to_path_buf();
    let socket = hub.socket().to_path_buf();
    let data = root.join("ptyd");
    let files = data.join("artifacts/local-1");
    fs::create_dir_all(&files)?;
    fs::write(files.join("recovered.md"), "after reconnect")?;

    let mut daemon =
        PtydDaemon::start(socket.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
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

    let fixture = MuxControlFixture::builder("art-retry-mux")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root)
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let result = (|| -> Result {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        // Stop ptyd BEFORE opening Files tab so initial artifact_list fails.
        daemon.stop();
        thread::sleep(Duration::from_millis(120));
        let _ = fixture.click_target("right_tab_files")?;
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .right_panel()
                .artifact_list_error
                .is_some())
        })?;

        // Restart ptyd: listed_session must NOT be latched, so Files tab recovers automatically.
        daemon = PtydDaemon::start(socket.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
        until(|| Ok(daemon.is_connected()))?;
        until(|| {
            let ctrl = mux.lock().map_err(|_| "mux lock")?;
            let guard = ctrl.runtime();
            Ok(guard.shell().right_panel().artifact_list_error.is_none()
                && guard
                    .shell()
                    .right_panel()
                    .artifacts
                    .iter()
                    .any(|item| item.title == "recovered.md"))
        })?;
        Ok(())
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}
