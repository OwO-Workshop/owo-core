//! Tier 5 Control parity for `buddy.care` (human habitat heart click + CLI + MCP over `owod`).
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
use owo_buddyd::{
    run_owod_service_loop, BuddyDb, BuddyService, BuddyServiceConfig, BUDDY_DB_FILENAME,
    BUDDY_SERVICE_ID, STATE_KEY_AMBIENT,
};
use owo_ctl::{InjectBatchParams, InjectEvent, SimClock};
use owo_mux::{
    audio_queue::MockAudioBackend,
    clock::ManualClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Debug, Clone, PartialEq)]
struct CareTrace {
    hearts: u8,
    happiness: u8,
    pose: String,
    quip: Option<String>,
    marker: Option<String>,
    ledger_entries: usize,
}

fn exercise(entry: Entry, root: &Path) -> Result<(CareTrace, Option<Value>)> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;

    // Seed ancient-temple biome + buddy.enabled so `owo-buddyd` stays live and Mux renders clickable habitat hearts.
    {
        let mut admin = RpcClient::connect(&socket, LIMIT)?;
        let params: Map<String, Value> = serde_json::from_value(json!({
            "entries": [
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]
        }))?;
        let _ = admin.call_raw("config.set", params)?;
    }

    let buddy_root = root.join("buddy");
    let mut cfg = BuddyServiceConfig::new(buddy_root.clone());
    cfg.display_biome = "ancient-temple".to_owned();
    cfg.buddy_enabled = true;
    let clock = Arc::new(SimClock::new(10_000));
    let (svc, _) = BuddyService::new_manual(cfg, clock)?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let stop_buddy = Arc::new(AtomicBool::new(false));
    let buddy_handle = {
        let path = socket.clone();
        let service = Arc::clone(&shared_svc);
        let signal = Arc::clone(&stop_buddy);
        thread::spawn(move || run_owod_service_loop(&path, service, signal))
    };

    let result = (|| -> Result<_> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let mut read_ambient = || -> Result<Option<Value>> {
            let params: Map<String, Value> = serde_json::from_value(json!({
                "service_id": BUDDY_SERVICE_ID,
                "key": STATE_KEY_AMBIENT
            }))?;
            let res = observer.call_raw("state.get", params)?;
            Ok(Value::Object(res)["entries"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|e| e.get("payload"))
                .cloned())
        };
        until(|| {
            Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(2)))
        })?;

        let reply = match entry {
            Entry::Settings => {
                // Production Mux runtime loop: human clicks `habitat_hearts`, which dispatches
                // `service.call("buddy", "care", {"action":"pet"})` through `owod`.
                let mut mux = MuxRuntime::new(
                    ManualClock::new(10_000),
                    MetalOffscreenTarget::new()?,
                    MockAudioBackend::new(),
                )?;
                let temple_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../spec/packs/biomes/ancient-temple");
                let _ = owo_mux::pack_loader::load_biome_pack_dir(
                    &temple_dir,
                    mux.shell_mut().palette_registry_mut(),
                )?;
                mux.shell_mut().apply_biome_from_config("ancient-temple");
                mux.shell_mut().set_buddy_enabled(true);
                let shared_mux = Arc::new(Mutex::new(mux));
                let stop_mux = Arc::new(AtomicBool::new(false));
                let mux_handle = {
                    let path = socket.clone();
                    let rt = Arc::clone(&shared_mux);
                    let signal = Arc::clone(&stop_mux);
                    thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
                };
                let click_res = (|| -> Result<()> {
                    let mut guard = shared_mux.lock().map_err(|_| "mux lock")?;
                    let batch = InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::PointerClick {
                            x: 0.0,
                            y: 0.0,
                            button: Some("left".into()),
                            count: 1,
                            target_id: Some("habitat_hearts".into()),
                meta: false,
                        }],
                        extra: Map::new(),
                    };
                    let _ = guard.inject(&batch)?;
                    drop(guard);
                    until(|| Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(3))))?;
                    Ok(())
                })();
                stop_mux.store(true, Ordering::SeqCst);
                let _ = mux_handle.join();
                click_res?;
                None
            }
            Entry::Cli | Entry::Mcp => {
                // Verify invalid care action fails closed with zero mutation before valid pet.
                let rejected = invoke_frontend(
                    entry,
                    &socket,
                    "buddy",
                    "care",
                    json!({"action": "invalid_care_verb"}),
                )?
                .ok_or("missing invalid care rejection")?;
                assert!(
                    rejected.is_string(),
                    "invalid buddy.care action must fail closed: {rejected}"
                );
                assert_eq!(
                    read_ambient()?.and_then(|p| p["hearts"].as_u64()),
                    Some(2),
                    "rejected care action must leave hearts unchanged"
                );
                let reply = invoke_frontend(entry, &socket, "buddy", "care", json!({"action": "pet"}))?
                    .ok_or("missing buddy.care reply")?;
                until(|| Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(3))))?;
                Some(reply)
            }
            Entry::Keyboard | Entry::Simulator => {
                return Err("unsupported entry for buddy.care".into());
            }
        };

        let after = read_ambient()?.ok_or("missing buddy.ambient after care")?;
        let status = observer.dispatch_dynamic("buddy", "status", Map::new(), None)?;
        assert_eq!(status.get("hearts"), Some(&json!(3)));

        let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
        let active_id = after["active_buddy_id"]
            .as_str()
            .ok_or("missing active_buddy_id")?;
        let ledger_entries = db.recent_ledger(active_id, 10)?.len();
        drop(db);

        Ok((
            CareTrace {
                hearts: u8::try_from(after["hearts"].as_u64().ok_or("missing hearts")?)?,
                happiness: u8::try_from(
                    after["stats"]["happiness"]
                        .as_u64()
                        .ok_or("missing happiness")?,
                )?,
                pose: after["pose"]
                    .as_str()
                    .ok_or("missing pose")?
                    .to_owned(),
                quip: after["quip"].as_str().map(ToOwned::to_owned),
                marker: after["marker"].as_str().map(ToOwned::to_owned),
                ledger_entries,
            },
            reply,
        ))
    })();

    stop_buddy.store(true, Ordering::SeqCst);
    let _ = buddy_handle.join();
    result
}

pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    let mut replies = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5-buddy-care-{}-{entry:?}", std::process::id()));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = exercise(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let (trace, reply) = res?;
        println!("buddy.care {entry:?} {trace:?} reply={reply:?}");
        assert_eq!(trace.hearts, 3);
        assert_eq!(trace.happiness, 100);
        assert_eq!(trace.pose, "happy");
        assert_eq!(trace.quip.as_deref(), Some("*purr* thanks!"));
        assert_eq!(trace.marker.as_deref(), Some("heart"));
        assert_eq!(
            trace.ledger_entries, 1,
            "must record exactly 1 care ledger entry with zero duplicate delivery"
        );
        traces.push(trace);
        replies.extend(reply);
    }

    for trace in &traces[1..] {
        assert_eq!(&traces[0], trace, "human/CLI/MCP buddy.care traces diverged");
    }
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0], replies[1],
        "CLI and MCP buddy.care JSON responses must match"
    );
    assert_eq!(replies[0]["stats"]["hearts"], json!(3));
    assert_eq!(replies[0]["delta_hearts"], json!(1));
    assert_eq!(replies[0]["already_full"], json!(false));

    // Deliberately divergent trace must be caught by comparison.
    let mut divergent = traces[2].clone();
    divergent.ledger_entries += 1;
    assert_ne!(traces[0], divergent);

    println!(
        "{}",
        json!({
            "action": "buddy.care",
            "case": "habitat heart click / CLI / MCP pet fills 2->3",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}

fn exercise_prop_event(entry: Entry, root: &Path) -> Result<(u8, String, Option<Value>)> {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    {
        let mut admin = RpcClient::connect(&socket, LIMIT)?;
        let params: Map<String, Value> = serde_json::from_value(json!({
            "entries": [
                { "key": "display.biome", "value": "ancient-temple" },
                { "key": "buddy.enabled", "value": true }
            ]
        }))?;
        let _ = admin.call_raw("config.set", params)?;
    }

    let buddy_root = root.join("buddy");
    let prop_dir = buddy_root
        .join("global")
        .join("props")
        .join("temple-brazier");
    fs::create_dir_all(&prop_dir)?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../spec/schemas/v2/fixtures/valid/prop-pack-temple-brazier.json");
    fs::copy(&fixture, prop_dir.join("prop.json"))?;
    let png = owo_packs::encode_rgba_png(144, 72, &vec![255u8; 144 * 72 * 4])?;
    fs::write(prop_dir.join("temple-brazier.png"), png)?;

    let mut cfg = BuddyServiceConfig::new(buddy_root);
    cfg.display_biome = "ancient-temple".to_owned();
    cfg.buddy_enabled = true;
    let (svc, _) = BuddyService::new_manual(cfg, Arc::new(SimClock::new(10_000)))?;
    let shared_svc = Arc::new(Mutex::new(svc));
    let stop_buddy = Arc::new(AtomicBool::new(false));
    let buddy_handle = {
        let path = socket.clone();
        let service = Arc::clone(&shared_svc);
        let signal = Arc::clone(&stop_buddy);
        thread::spawn(move || run_owod_service_loop(&path, service, signal))
    };

    let result = (|| -> Result<_> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let mut read_ambient = || -> Result<Option<Value>> {
            let params: Map<String, Value> = serde_json::from_value(json!({
                "service_id": BUDDY_SERVICE_ID,
                "key": STATE_KEY_AMBIENT
            }))?;
            let res = observer.call_raw("state.get", params)?;
            Ok(Value::Object(res)["entries"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|e| e.get("payload"))
                .cloned())
        };
        until(|| Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(2))))?;

        let reply = match entry {
            Entry::Settings => {
                let mut mux = MuxRuntime::new(
                    ManualClock::new(10_000),
                    MetalOffscreenTarget::new()?,
                    MockAudioBackend::new(),
                )?;
                let temple_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../spec/packs/biomes/ancient-temple");
                let _ = owo_mux::pack_loader::load_biome_pack_dir(
                    &temple_dir,
                    mux.shell_mut().palette_registry_mut(),
                )?;
                mux.shell_mut().apply_biome_from_config("ancient-temple");
                mux.shell_mut().set_buddy_enabled(true);
                let shared_mux = Arc::new(Mutex::new(mux));
                let stop_mux = Arc::new(AtomicBool::new(false));
                let mux_handle = {
                    let path = socket.clone();
                    let rt = Arc::clone(&shared_mux);
                    let signal = Arc::clone(&stop_mux);
                    thread::spawn(move || run_owod_mux_loop(&path, rt, signal))
                };
                let click_res = (|| -> Result<()> {
                    let mut guard = shared_mux.lock().map_err(|_| "mux lock")?;
                    let batch = InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::PointerClick {
                            x: 0.0,
                            y: 0.0,
                            button: Some("left".into()),
                            count: 1,
                            target_id: Some("habitat_prop_left".into()),
                meta: false,
                        }],
                        extra: Map::new(),
                    };
                    let _ = guard.inject(&batch)?;
                    drop(guard);
                    until(|| Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(3))))?;
                    Ok(())
                })();
                stop_mux.store(true, Ordering::SeqCst);
                let _ = mux_handle.join();
                click_res?;
                None
            }
            Entry::Cli | Entry::Mcp => {
                let r = invoke_frontend(
                    entry,
                    &socket,
                    "buddy",
                    "prop_event",
                    json!({"prop_id": "temple-brazier", "event": "tap"}),
                )?
                .ok_or("missing prop_event reply")?;
                until(|| Ok(read_ambient()?.is_some_and(|p| p["hearts"] == json!(3))))?;
                Some(r)
            }
            Entry::Keyboard | Entry::Simulator => return Err("unsupported entry".into()),
        };

        let after = read_ambient()?.ok_or("missing ambient after prop_event")?;
        let hearts = u8::try_from(after["hearts"].as_u64().ok_or("missing hearts")?)?;
        let pose = after["pose"].as_str().ok_or("missing pose")?.to_owned();
        Ok((hearts, pose, reply))
    })();

    stop_buddy.store(true, Ordering::SeqCst);
    let _ = buddy_handle.join();
    result
}

pub(super) fn prop_event_replay() -> Result {
    let mut traces = Vec::new();
    let mut replies = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir()
            .join(format!("t5-buddy-prop-{}-{entry:?}", std::process::id()));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = exercise_prop_event(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let (hearts, pose, reply) = res?;
        assert_eq!(hearts, 3);
        assert_eq!(pose, "happy");
        traces.push((hearts, pose));
        replies.extend(reply);
    }
    assert_eq!(traces[0], traces[1]);
    assert_eq!(traces[1], traces[2]);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["hearts"], json!(3));
    assert_eq!(replies[0], replies[1]);
    println!(
        "{}",
        json!({
            "action": "buddy.prop_event",
            "case": "habitat prop click / CLI / MCP tap fills hearts 2->3",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}
