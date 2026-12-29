//! Replay the live workspace bridge, status queries and explicit ⌘R against
//! an isolated owner. Only the network-capable helper is replaced.
use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    FixtureTempDir, IsolatedHub, MuxControlFixture, Result, LIMIT,
};
use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore, MemoryKeychainBackend};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

fn count_lines(path: &Path) -> Result<usize> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s.lines().count()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn exercise(
    root: &Path,
    entry: Entry,
    refresh: bool,
    inject_duplicate_leaf: bool,
) -> Result<Value> {
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.set_startup_perm_audit(false);
    let helper = root.join("probe");
    let marker = root.join("calls");
    fs::write(
        &helper,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = --workspace
echo called >> '{}'
if [ -e stalled ]; then sleep 2; echo late >> '{}'; fi
if [ -e offline ]; then exit 1; fi
echo '{{"issues":[{{"number":7,"title":"Offline demo","state":"OPEN"}}],"profiles":[{{"provider":"gh","profile":"demo","status":"fresh"}}],"quota":{{"provider":"agy","five_h_pct":42}}}}'
"#,
            marker.display(),
            marker.display(),
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    owner.set_workspace_helper(helper, Duration::from_millis(1400));
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));

    let fixture = MuxControlFixture::builder(format!("wp-{refresh}-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.to_path_buf())
        .spawn()?;
    let mux = Arc::clone(fixture.runtime());

    let result = (|| -> Result<Value> {
        let mut observer = hub.connect_client()?;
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
                    == Some("No git repository or local tickets in this folder."))
            })?;
        } else {
            let reply = call("workspace_status")?;
            assert_eq!(reply["tickets"], Value::Null);
            assert_eq!(reply["stale"], true);
        }
        assert!(!marker.try_exists()?);
        if !refresh {
            if inject_duplicate_leaf {
                // REAL fixture-level extraneous `auth.workspace_refresh` on a sibling folder so
                // the helper actually executes once (`calls: 0 -> 1`) while `root`'s final
                // observable `stale: true` and `tickets: null` stay 100% IDENTICAL!
                let extra_dir = root.join("extra-ws");
                fs::create_dir_all(extra_dir.join(".git"))?;
                let _ = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "auth",
                    "workspace_refresh",
                    json!({"cwd": extra_dir}),
                )?;
                until(|| Ok(count_lines(&marker)? == 1))?;
            }
            let state = read()?;
            return Ok(json!({
                "stale": state["stale"],
                "tickets": state["tickets"],
                "calls": count_lines(&marker)?
            }));
        }
        let mut updated = None;
        let mut traces = Vec::new();
        let mut extra_calls = 0usize;
        for (base_calls, scenario) in [(1, "online"), (2, "offline"), (3, "stalled")] {
            let expected_calls = base_calls + extra_calls;
            let failed = scenario != "online";
            if failed {
                fs::write(root.join(scenario), "")?;
            }
            if ui {
                fixture.press_key("r", true, false)?;
            } else {
                let accepted = call("workspace_refresh")?;
                assert_eq!(accepted["refreshing"], true, "{accepted}");
            }
            until(|| {
                let observed = count_lines(&marker)?;
                let data = read()?;
                Ok(observed >= expected_calls
                    && data["updated_unix_ms"].is_u64()
                    && data["failed"] == failed
                    && data["refreshing"] == false)
            })?;
            if inject_duplicate_leaf && scenario == "online" {
                // REAL fixture-level duplicate `auth.workspace_refresh` through `owod`:
                // final ticket/profile/quota state stays identical while helper calls bump 1 -> 2.
                let _ = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "auth",
                    "workspace_refresh",
                    json!({"cwd": root}),
                )?;
                extra_calls = 1;
                until(|| {
                    Ok(count_lines(&marker)? == base_calls + extra_calls
                        && read()?["refreshing"] == false)
                })?;
                updated = None;
            }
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
            if scenario == "stalled" {
                // Wait past the stalled helper's 2s sleep to prove kill-on-timeout prevented `late`.
                thread::sleep(Duration::from_millis(1800));
            }
            let calls = count_lines(&marker)?;
            assert_eq!(calls, base_calls + extra_calls);
            traces.push(json!({
                "title": state["tickets"][0]["title"],
                "profile": state["profiles"][0]["profile"],
                "quota": state["quotas"][0]["five_h_pct"],
                "failed": failed,
                "scenario": scenario,
                "calls": calls
            }));
        }
        Ok(Value::Array(traces))
    })();

    let shutdown_res = fixture.shutdown();
    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;
    shutdown_res?;
    result
}

fn replay(refresh: bool) -> Result {
    let action = if refresh {
        "auth.workspace_refresh"
    } else {
        "auth.workspace_status"
    };
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("wp-{refresh}-{label}"))?;
        let trace = exercise(root.path(), entry, refresh, false)?;
        println!("{}", json!({"action":action,"entry":label,"trace":trace}));
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, action)?;

    let fault_root = FixtureTempDir::new(&format!("wp-{refresh}-fault"))?;
    let fault = exercise(fault_root.path(), Entry::Mcp, refresh, true)?;
    if refresh {
        assert_eq!(fault[0]["title"], traces[0][0]["title"]);
        assert_eq!(fault[0]["profile"], traces[0][0]["profile"]);
        assert_eq!(fault[0]["quota"], traces[0][0]["quota"]);
        assert_ne!(
            fault, traces[0],
            "{action}: comparator must detect real duplicate workspace_refresh helper execution"
        );
    } else {
        assert_real_fault_rejected(&traces[0], &fault, &["stale", "tickets"], action)?;
    }

    println!(
        "{}",
        json!({"action":action,"case":if refresh{"explicit refresh, failure and timeout retaining stale cache"}else{"cold read without helper"},"duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

fn exercise_open_quota_and_telemetry(
    root: &Path,
    entry: Entry,
    inject_duplicate_leaf: bool,
) -> Result<Value> {
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.set_startup_perm_audit(false);
    let helper = root.join("probe-open");
    let marker = root.join("open-calls");
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
test "$1" = --workspace
DIR=$(dirname "$0")
echo called >> "$DIR/open-calls"
echo '{"issues":[{"number":483,"title":"Open quota parity","state":"OPEN"}],"profiles":[{"provider":"gh","profile":"demo","status":"fresh"}],"quota":{"provider":"anthropic","five_h_pct":37,"seven_d_pct":14}}'
"#,
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    owner.set_workspace_helper(helper, Duration::from_millis(1400));

    let ptyd_dir = root.join("ptyd");
    fs::create_dir(&ptyd_dir)?;
    let mut ptyd = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    until(|| Ok(ptyd.is_connected()))?;

    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title": "Pi Open",
            "session_id": "local-1",
            "program": "/bin/cat",
            "cwd": root
        }))?,
        None,
    )?;

    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let auth = {
        let signal = stop.clone();
        thread::spawn(move || daemon.run_until(&signal))
    };

    let fixture = MuxControlFixture::builder(format!("wp-open-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.to_path_buf())
        .spawn()?;
    let mux = Arc::clone(fixture.runtime());

    let result = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "Mux lock")?
                .shell()
                .terminal()
                .is_attached())
        })?;
        let ui = matches!(entry, Entry::Simulator);

        // 1. Patch explicit `ptyd.session_telemetry` FIRST (without quota) so a subsequent
        // `workspace_refresh` proves both open workspace quota projection AND explicit ctx_pct retention.
        let tele_args = json!({
            "session_id": "local-1",
            "agent": "pi",
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "ctx_pct": 61
        });
        if ui {
            let _ = observer.dispatch_dynamic(
                "ptyd",
                "session_telemetry",
                serde_json::from_value(tele_args)?,
                None,
            )?;
        } else {
            let patched = invoke_frontend(entry, &socket, "ptyd", "session_telemetry", tele_args)?
                .ok_or("missing session_telemetry reply")?;
            assert_eq!(patched["telemetry"]["ctx_pct"], json!(61), "{patched}");
        }
        until(|| {
            let guard = mux.lock().map_err(|_| "Mux lock")?;
            Ok(guard
                .shell()
                .session_telemetry("local-1")
                .is_some_and(|t| {
                    t.ctx_pct == Some(61)
                        && t.agent.as_deref() == Some("pi")
                        && t.provider.as_deref() == Some("anthropic")
                })
                && guard.shell().telemetry().ctx_pct == Some(61))
        })?;

        // 2. Trigger `auth.workspace_refresh` returning open `anthropic` quota (37% / 14%).
        if ui {
            fixture.press_key("r", true, false)?;
        } else {
            let accepted = invoke_frontend(
                entry,
                &socket,
                "auth",
                "workspace_refresh",
                json!({"cwd": root}),
            )?
            .ok_or("missing workspace_refresh reply")?;
            assert_eq!(accepted["refreshing"], true, "{accepted}");
        }

        let mut read_ws = || -> Result<Value> {
            Ok(Value::Object(observer.dispatch_dynamic(
                "auth",
                "workspace_status",
                serde_json::from_value(json!({"cwd": root}))?,
                None,
            )?))
        };
        until(|| {
            let data = read_ws()?;
            Ok(data["updated_unix_ms"].is_u64()
                && data["refreshing"] == false
                && data["quotas"][0]["provider"] == "anthropic")
        })?;
        if inject_duplicate_leaf {
            // REAL fixture-level duplicate `auth.workspace_refresh` through `owod`:
            // final quota + explicit telemetry match identically while helper calls bump 1 -> 2.
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "auth",
                "workspace_refresh",
                json!({"cwd": root}),
            )?;
            until(|| Ok(count_lines(&marker)? == 2 && read_ws()?["refreshing"] == false))?;
        }
        let ws = read_ws()?;
        let observed_quota = if ui {
            until(|| {
                let guard = mux.lock().map_err(|_| "Mux lock")?;
                Ok(guard
                    .shell()
                    .provider_quota("anthropic")
                    .is_some_and(|q| q.five_h_pct == Some(37) && q.seven_d_pct == Some(14))
                    && guard.shell().telemetry().ctx_pct == Some(61))
            })?;
            let guard = mux.lock().map_err(|_| "Mux lock")?;
            let mux_quota = guard
                .shell()
                .provider_quota("anthropic")
                .ok_or("missing open anthropic quota in Mux")?;
            json!({
                "provider": mux_quota.provider,
                "five_h_pct": mux_quota.five_h_pct,
                "seven_d_pct": mux_quota.seven_d_pct,
            })
        } else {
            let status_reply = invoke_frontend(
                entry,
                &socket,
                "auth",
                "workspace_status",
                json!({"cwd": root}),
            )?
            .ok_or("missing workspace_status reply")?;
            for key in ["tickets", "profiles", "quotas", "failed", "updated_unix_ms"] {
                assert_eq!(ws[key], status_reply[key], "workspace_status mismatch on {key}");
            }
            json!({
                "provider": status_reply["quotas"][0]["provider"],
                "five_h_pct": status_reply["quotas"][0]["five_h_pct"],
                "seven_d_pct": status_reply["quotas"][0]["seven_d_pct"],
            })
        };

        let calls = count_lines(&marker)?;
        assert_eq!(calls, if inject_duplicate_leaf { 2 } else { 1 });
        let guard = mux.lock().map_err(|_| "Mux lock")?;
        let explicit = guard
            .shell()
            .session_telemetry("local-1")
            .ok_or("missing explicit telemetry in Mux")?;
        assert_eq!(guard.shell().telemetry().ctx_pct, Some(61));
        Ok(json!({
            "ws_quota_provider": ws["quotas"][0]["provider"],
            "observed_quota": observed_quota,
            "explicit_agent": explicit.agent,
            "explicit_provider": explicit.provider,
            "explicit_ctx_pct": explicit.ctx_pct,
            "mux_ctx_pct": guard.shell().telemetry().ctx_pct,
            "calls": calls,
        }))
    })();

    let shutdown_res = fixture.shutdown();
    stop.store(true, Ordering::SeqCst);
    let auth_res = auth.join().map_err(|_| "daemon panic");
    ptyd.stop();
    let trace = result?;
    shutdown_res?;
    auth_res??;
    Ok(trace)
}

pub(super) fn status() -> Result {
    replay(false)
}
pub(super) fn refresh() -> Result {
    replay(true)?;
    let mut traces = Vec::new();
    for (entry, label) in [
        (Entry::Simulator, "Mux"),
        (Entry::Cli, "CLI"),
        (Entry::Mcp, "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("wp-open-{label}"))?;
        let trace = exercise_open_quota_and_telemetry(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"auth.workspace_refresh","mode":"open-quota-telemetry","entry":label,"trace":trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "auth.workspace_refresh#open-quota")?;
    let fault_root = FixtureTempDir::new("wp-open-fault")?;
    let fault = exercise_open_quota_and_telemetry(fault_root.path(), Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &[
            "ws_quota_provider",
            "observed_quota",
            "explicit_agent",
            "explicit_provider",
            "explicit_ctx_pct",
            "mux_ctx_pct",
        ],
        "auth.workspace_refresh#open-quota",
    )?;
    println!(
        "{}",
        json!({"action":"auth.workspace_refresh","case":"explicit ptyd.session_telemetry retention + open provider quota (anthropic) parity across Mux, CLI and MCP","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

pub(super) fn git_workspace_auto_primes_once_and_wakes_host() -> Result {
    let hub = IsolatedHub::start("wp-autoprime")?;
    let root = hub.root().to_path_buf();
    let repo = root.join("git-repo");
    fs::create_dir_all(repo.join(".git"))?;

    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.set_startup_perm_audit(false);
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
    let mut daemon = AuthDaemon::connect(hub.socket(), LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));

    let fixture = MuxControlFixture::builder("wp-autoprime-mux")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(repo)
        .spawn()?;
    let mux = Arc::clone(fixture.runtime());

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
            fixture.host_wake_count() > 0,
            "Workspace reply must wake the host loop"
        );
        thread::sleep(Duration::from_millis(350));
        let calls = count_lines(&marker)?;
        assert_eq!(
            calls, 1,
            "auto-prime must be throttled/deduped to a single probe"
        );
        Ok(())
    })();

    let shutdown_res = fixture.shutdown();
    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;
    shutdown_res?;
    result
}
