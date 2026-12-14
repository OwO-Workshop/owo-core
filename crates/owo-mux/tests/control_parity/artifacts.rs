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
    fs::create_dir_all(&files)?;
    fs::write(data.join("artifacts/other.md"), "not in session")?;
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
    let mux = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(cwd.to_owned()),
        )?
        .with_owo_home(root.to_owned()),
    ));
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
            hit("right_tab_files")?;
            until(|| Ok(rows(&mux)?.len() == 5))?;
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
                "offline.png"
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
                mux.lock().map_err(|_| "mux lock")?.trigger_live_refresh();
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
