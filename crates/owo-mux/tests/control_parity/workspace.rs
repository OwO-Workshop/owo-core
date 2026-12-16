//! Replay the live workspace bridge, status queries and explicit ⌘R against
//! an isolated owner. Only the network-capable helper is replaced.
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore, MemoryKeychainBackend};
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::{
    audio_queue::MockAudioBackend,
    clock::UptimeClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

fn exercise(root: &Path, entry: Entry, refresh: bool) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let helper = root.join("probe");
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
test "$1" = --workspace
echo called >> calls
if [ -e stalled ]; then sleep 2; echo late >> calls; fi
if [ -e offline ]; then exit 1; fi
echo '{"issues":[{"number":7,"title":"Offline demo","state":"OPEN"}],"profiles":[{"provider":"gh","profile":"demo","status":"fresh"}],"quota":{"provider":"agy","five_h_pct":42}}'
"#,
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    owner.set_workspace_helper(helper, Duration::from_millis(1400));
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));
    let mux = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.to_owned()),
        )?
        .with_owo_home(root.to_owned()),
    ));
    let signal = stop.clone();
    let runtime = mux.clone();
    let path = socket.clone();
    let bridge = thread::spawn(move || run_owod_mux_loop(&path, runtime, signal));
    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let mut read = || -> Result<Value> {
            Ok(Value::Object(observer.dispatch_dynamic(
                "auth",
                "workspace_status",
                serde_json::from_value(json!({"cwd":root}))?,
                None,
            )?))
        };
        let call = |verb: &str| -> Result<Value> {
            invoke_frontend(entry, &socket, "auth", verb, json!({"cwd":root}))?
                .ok_or_else(|| "no response".into())
        };
        let ui = matches!(entry, Entry::Simulator);
        let marker = root.join("calls");
        if ui {
            until(|| {
                Ok(mux
                    .lock()
                    .map_err(|_| "Mux lock")?
                    .shell()
                    .right_panel()
                    .tickets_empty_reason
                    .as_deref()
                    == Some("Press ⌘R to refresh issues."))
            })?;
        } else {
            let reply = call("workspace_status")?;
            assert_eq!(reply["tickets"], Value::Null);
            assert_eq!(reply["stale"], true);
        }
        assert!(!marker.try_exists()?);
        if !refresh {
            let state = read()?;
            return Ok(json!({"stale":state["stale"],"tickets":state["tickets"],"calls":0}));
        }
        let mut updated = None;
        let mut traces = Vec::new();
        for (expected_calls, scenario) in [(1, "online"), (2, "offline"), (3, "stalled")] {
            let failed = scenario != "online";
            if failed {
                fs::write(root.join(scenario), "")?;
            }
            if ui {
                mux.lock()
                    .map_err(|_| "Mux lock")?
                    .inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::KeyTap {
                            key: "r".into(),
                            modifiers: vec!["cmd".into()],
                            count: 1,
                        }],
                        extra: Map::new(),
                    })?;
            } else {
                let accepted = call("workspace_refresh")?;
                assert_eq!(accepted["refreshing"], true, "{accepted}");
            }
            until(|| {
                let observed = match fs::read_to_string(&marker) {
                    Ok(s) => s.lines().count(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(e) => return Err(e.into()),
                };
                let data = read()?;
                Ok(observed >= expected_calls
                    && data["updated_unix_ms"].is_u64()
                    && data["failed"] == failed
                    && data["refreshing"] == false)
            })?;
            let state = read()?;
            assert_eq!(state["tickets"][0]["title"], "Offline demo");
            assert_eq!(state["profiles"][0]["profile"], "demo");
            assert_eq!(state["quotas"][0]["five_h_pct"], 42);
            assert_eq!(state["stale"], failed);
            assert_eq!(
                *updated.get_or_insert(state["updated_unix_ms"].clone()),
                state["updated_unix_ms"]
            );
            if ui {
                until(|| {
                    let runtime = mux.lock().map_err(|_| "Mux lock")?;
                    let shell = runtime.shell();
                    let panel = shell.right_panel();
                    Ok(panel
                        .tickets
                        .first()
                        .is_some_and(|t| t.title == "Offline demo")
                        && shell
                            .top_bar()
                            .auth_providers
                            .iter()
                            .any(|p| p.profile == "demo")
                        && shell
                            .provider_quota("agy")
                            .is_some_and(|q| q.five_h_pct == Some(42))
                        && panel.tickets_empty_reason.is_some() == failed)
                })?;
            } else {
                let reply = call("workspace_status")?;
                for key in ["tickets", "profiles", "quotas", "failed", "updated_unix_ms"] {
                    assert_eq!(state[key], reply[key]);
                }
            }
            thread::sleep(Duration::from_millis(if scenario == "stalled" {
                1800
            } else {
                300
            }));
            let calls = fs::read_to_string(&marker)?.lines().count();
            assert_eq!(calls, expected_calls);
            traces.push(json!({"title":state["tickets"][0]["title"],"profile":state["profiles"][0]["profile"],"quota":state["quotas"][0]["five_h_pct"],"failed":failed,"scenario":scenario,"calls":calls}));
        }
        Ok(Value::Array(traces))
    })();
    stop.store(true, Ordering::SeqCst);
    bridge
        .join()
        .map_err(|_| "bridge panic")?
        .map_err(|e| e.to_string())?;
    auth.join().map_err(|_| "daemon panic")??;
    result
}

fn replay(refresh: bool) -> Result {
    let action = if refresh {
        "auth.workspace_refresh"
    } else {
        "auth.workspace_status"
    };
    let mut baseline = None;
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root =
            std::env::temp_dir().join(format!("wp-{}-{refresh}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(&root, entry, refresh);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!("{}", json!({"action":action,"entry":label,"trace":trace}));
        if let Some(expected) = &baseline {
            assert_eq!(expected, &trace)
        } else {
            baseline = Some(trace.clone());
        }
        let mut duplicate = trace;
        if refresh {
            duplicate[0]["calls"] = json!(2)
        } else {
            duplicate["calls"] = json!(1)
        }
        assert_ne!(Some(duplicate), baseline);
    }
    println!(
        "{}",
        json!({"action":action,"case":if refresh{"explicit refresh, failure and timeout retaining stale cache"}else{"cold read without helper"},"status":"verified"})
    );
    Ok(())
}
pub(super) fn status() -> Result {
    replay(false)
}
pub(super) fn refresh() -> Result {
    replay(true)
}

pub(super) fn git_workspace_auto_primes_once_and_wakes_host() -> Result {
    use std::sync::atomic::AtomicUsize;

    let root = std::env::temp_dir().join(format!("wp-autoprime-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let repo = root.join("git-repo");
    fs::create_dir_all(repo.join(".git"))?;

    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let helper = root.join("probe");
    let marker = root.join("calls");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nset -eu\necho called >> '{}'\necho '{{\"issues\":[{{\"number\":375,\"title\":\"Auto-primed ticket\",\"state\":\"OPEN\"}}],\"profiles\":[{{\"provider\":\"gh\",\"profile\":\"demo\",\"status\":\"fresh\"}}],\"quota\":null}}'\n",
            marker.display()
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    owner.set_workspace_helper(helper, Duration::from_millis(1400));
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));

    let wakes = Arc::new(AtomicUsize::new(0));
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(repo),
    )?
    .with_owo_home(root.clone());
    let wakes_cb = wakes.clone();
    rt.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let mux = Arc::new(Mutex::new(rt));
    let bridge = {
        let signal = stop.clone();
        let runtime = mux.clone();
        let path = socket.clone();
        thread::spawn(move || run_owod_mux_loop(&path, runtime, signal))
    };

    let result = (|| -> Result {
        // Without pressing ⌘R, entering a git workspace auto-primes once and wakes the host loop.
        until(|| {
            let guard = mux.lock().map_err(|_| "Mux lock")?;
            Ok(guard
                .shell()
                .right_panel()
                .tickets
                .first()
                .is_some_and(|t| t.title == "Auto-primed ticket"))
        })?;
        assert!(
            wakes.load(Ordering::SeqCst) > 0,
            "Workspace reply must wake the host loop"
        );
        thread::sleep(Duration::from_millis(350));
        let calls = fs::read_to_string(&marker)?.lines().count();
        assert_eq!(
            calls, 1,
            "auto-prime must be throttled/deduped to a single probe"
        );
        Ok(())
    })();

    stop.store(true, Ordering::SeqCst);
    bridge
        .join()
        .map_err(|_| "bridge panic")?
        .map_err(|e| e.to_string())?;
    auth.join().map_err(|_| "daemon panic")??;
    let _ = fs::remove_dir_all(&root);
    result
}
