//! Real PTY owner with a counted external viewer. No desktop applications are launched.
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::{
    audio_queue::MockAudioBackend,
    clock::UptimeClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owo_ptyd::{CommandOutput, CommandRunner, MultiBoxError, PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

type Runtime = MuxRuntime<MetalOffscreenTarget, UptimeClock, MockAudioBackend>;
type Shared = Arc<Mutex<Runtime>>;

fn click(id: &str) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.,
            y: 0.,
            button: Some("left".into()),
            count: 1,
            target_id: Some(id.to_owned()),
                meta: false,
        }],
        extra: Map::new(),
    }
}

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

fn rows(mux: &Shared) -> Result<Vec<owo_ctl::artifacts::ArtifactEntry>> {
    Ok(mux
        .lock()
        .map_err(|_| "Mux lock")?
        .shell()
        .right_panel()
        .artifacts
        .clone())
}
fn exercise(entry: Entry, root: &Path, open: bool) -> Result<Value> {
    let socket = root.join("owod.sock");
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
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let viewer = Arc::new(Viewer::default());
    let mut config = PtydConfig::in_dir(&data);
    config.command_runner = viewer.clone();
    let service = PtydService::open(config)?;
    let cwd = root;
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;
    let mut observer = RpcClient::connect(&socket, LIMIT)?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title":"Base","session_id":"local-1","program":"/bin/cat","cwd":cwd
        }))?,
        None,
    )?;
    until(|| Ok(state(&mut observer)? == json!([1, 1])))?;
    let wakes = Arc::new(AtomicUsize::new(0));
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(cwd.to_owned()),
    )?
    .with_owo_home(root.to_owned());
    let wakes_cb = wakes.clone();
    rt.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let mux = Arc::new(Mutex::new(rt));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let signal = stop.clone();
        let sock = socket.clone();
        let runtime = mux.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, runtime, signal))
    };
    let result = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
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
        let hit = |id: &str| -> Result {
            mux.lock().map_err(|_| "Mux lock")?.inject(&click(id))?;
            Ok(())
        };
        if human {
            let wakes_before = wakes.load(Ordering::SeqCst);
            hit("right_tab_files")?;
            until(|| Ok(rows(&mux)?.len() == 6))?;
            assert!(
                wakes.load(Ordering::SeqCst) > wakes_before,
                "ArtifactList reply must wake the host loop"
            );
        }
        let front = |action: &str, input: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", action, input)?
                .ok_or_else(|| "missing reply".into())
        };
        let entries: Vec<owo_ctl::artifacts::ArtifactEntry> = if human {
            rows(&mux)?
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
                    daemon.stop();
                    thread::sleep(Duration::from_millis(100));
                }
                let path = files.join(name);
                if human {
                    let idx = rows(&mux)?
                        .iter()
                        .position(|e| e.title == name)
                        .ok_or("row missing")?;
                    hit(&format!("right_artifact_{idx}"))?;
                    if expected == "opened" {
                        until(|| Ok(viewer.opened.load(Ordering::SeqCst) == 1))?;
                    } else {
                        until(|| {
                            Ok(rows(&mux)?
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
                // Closing and reopening Right Panel onto Files tab must re-fetch without manual ⌘R.
                mux.lock().map_err(|_| "mux lock")?.shell_mut().right_panel_mut().is_open = false;
                thread::sleep(Duration::from_millis(40));
                mux.lock().map_err(|_| "mux lock")?.shell_mut().right_panel_mut().is_open = true;
                until(|| Ok(rows(&mux)?.first().is_some_and(|e| e.title == "fresh.txt")))?;
            } else {
                let reply = front("artifact_list", json!({"session_id":"local-1"}))?;
                assert_eq!(reply["files"][0]["title"], "fresh.txt");
            }
            outcomes.push("fresh.txt");
            assert_eq!(state(&mut observer)?, before);
            daemon.stop();
            thread::sleep(Duration::from_millis(100));
            if human {
                mux.lock().map_err(|_| "mux lock")?.trigger_live_refresh();
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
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
        thread::sleep(Duration::from_millis(220));
        let attempts = viewer.attempts.load(Ordering::SeqCst);
        let opened = viewer.opened.load(Ordering::SeqCst);
        assert_eq!(attempts, if open { 2 } else { 0 });
        assert_eq!(opened, usize::from(open));
        Ok(
            json!({"session":before,"names":names,"outcomes":outcomes,"attempts":attempts,"opened":opened}),
        )
    })();
    stop.store(true, Ordering::SeqCst);
    worker
        .join()
        .map_err(|_| "Mux worker panic")?
        .map_err(|err| err.to_string())?;
    daemon.stop();
    result
}
fn replay(open: bool) -> Result {
    let action = if open {
        "ptyd.artifact_open"
    } else {
        "ptyd.artifact_list"
    };
    let mut baseline = None;
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = std::env::temp_dir().join(format!("a{}-{label}-{open}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(entry, &root, open);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!("{}", json!({"action":action,"entry":label,"trace":trace}));
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace);
        } else {
            baseline = Some(trace.clone());
        }
        let mut divergent = trace;
        divergent["opened"] = json!(2);
        assert_ne!(Some(divergent), baseline);
    }
    println!(
        "{}",
        json!({"action":action,"case":if open{"preview, external launch, removal, viewer timeout and offline owner"}else{"session files"},"status":"verified"})
    );
    Ok(())
}
pub(super) fn list() -> Result {
    replay(false)
}
pub(super) fn open() -> Result {
    replay(true)
}

fn exercise_set_cwd(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let data = root.join("ptyd");
    let dir_a = root.join("repo-a");
    let dir_b = root.join("repo-b");
    fs::create_dir_all(&dir_a)?;
    fs::create_dir_all(dir_b.join(".git"))?;
    fs::create_dir_all(dir_b.join(".owo/artifacts"))?;
    fs::write(dir_b.join(".owo/artifacts/repo-b.md"), "# Repo B artifact")?;

    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let service = PtydService::open(PtydConfig::in_dir(&data))?;
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = RpcClient::connect(&socket, LIMIT)?;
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

    let wakes = Arc::new(AtomicUsize::new(0));
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(dir_a.clone()),
    )?
    .with_owo_home(root.to_owned());
    let wakes_cb = wakes.clone();
    rt.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let mux = Arc::new(Mutex::new(rt));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let signal = stop.clone();
        let sock = socket.clone();
        let runtime = mux.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, runtime, signal))
    };

    let result = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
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
            let wakes_before = wakes.load(Ordering::SeqCst);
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
            mux.lock().map_err(|_| "mux lock")?.inject(&click("right_tab_files"))?;
            until(|| {
                Ok(rows(&mux)?
                    .iter()
                    .any(|item| item.title == "repo-b.md"))
            })?;
            assert!(
                wakes.load(Ordering::SeqCst) > wakes_before,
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
        assert!(has_repo_b, "artifact_list must see repo-b.md after cwd update: {arts:?}");

        Ok(json!({
            "cwd_matches": observed_cwd == dir_b_str,
            "has_repo_b": has_repo_b,
            "invalid_rejected": invalid_rejected
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    worker
        .join()
        .map_err(|_| "Mux worker panic")?
        .map_err(|err| err.to_string())?;
    daemon.stop();
    result
}

pub(super) fn set_cwd() -> Result {
    let mut baseline = None;
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = std::env::temp_dir().join(format!("scwd-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise_set_cwd(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let trace = result?;
        println!(
            "{}",
            json!({"action":"ptyd.session_set_cwd","entry":label,"trace":trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace);
        } else {
            baseline = Some(trace.clone());
        }
        let mut divergent = trace;
        divergent["has_repo_b"] = json!(false);
        assert_ne!(Some(divergent), baseline);
    }
    println!(
        "{}",
        json!({"action":"ptyd.session_set_cwd","case":"OSC 7 local CWD sync updates ptyd.db, spawn_configs, and artifact_list","status":"verified"})
    );
    Ok(())
}

pub(super) fn artifact_list_retries_after_ptyd_reconnect() -> Result {
    let root = std::env::temp_dir().join(format!("art-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let socket = root.join("owod.sock");
    let data = root.join("ptyd");
    let files = data.join("artifacts/local-1");
    fs::create_dir_all(&files)?;
    fs::write(files.join("recovered.md"), "after reconnect")?;

    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
    let mut daemon = PtydDaemon::start(socket.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = RpcClient::connect(&socket, LIMIT)?;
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

    let mux = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.clone()),
        )?
        .with_owo_home(root.clone()),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let signal = stop.clone();
        let sock = socket.clone();
        let runtime = mux.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, runtime, signal))
    };

    let result = (|| -> Result {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .shell()
                .terminal()
                .is_attached())
        })?;
        // Stop ptyd BEFORE opening Files tab so initial artifact_list fails.
        daemon.stop();
        thread::sleep(Duration::from_millis(120));
        mux.lock().map_err(|_| "mux lock")?.inject(&click("right_tab_files"))?;
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .shell()
                .right_panel()
                .artifact_list_error
                .is_some())
        })?;

        // Restart ptyd: listed_session must NOT be latched, so Files tab recovers automatically.
        daemon = PtydDaemon::start(socket.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
        until(|| Ok(daemon.is_connected()))?;
        until(|| {
            let guard = mux.lock().map_err(|_| "mux lock")?;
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

    stop.store(true, Ordering::SeqCst);
    worker
        .join()
        .map_err(|_| "Mux worker panic")?
        .map_err(|err| err.to_string())?;
    daemon.stop();
    let _ = fs::remove_dir_all(&root);
    result
}
