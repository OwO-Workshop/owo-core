//! Tier 5 Control parity for `buddy.care` (human habitat heart click + CLI + MCP over `owod`)
//! and `buddy.prop_event` (habitat prop click + CLI + MCP over `owod`).
use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    IsolatedHub, MuxControlFixture, Result,
};
use owo_buddyd::{
    run_owod_service_loop, BuddyDb, BuddyService, BuddyServiceConfig, BUDDY_DB_FILENAME,
    BUDDY_SERVICE_ID, STATE_KEY_AMBIENT,
};
use owo_ctl::SimClock;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

fn read_ambient_entry(hub: &IsolatedHub) -> Result<Option<Value>> {
    let res = hub.state_get(BUDDY_SERVICE_ID, STATE_KEY_AMBIENT)?;
    Ok(res["entries"].as_array().and_then(|arr| arr.first()).cloned())
}

fn read_ambient(hub: &IsolatedHub) -> Result<Option<Value>> {
    Ok(read_ambient_entry(hub)?.and_then(|e| e.get("payload").cloned()))
}

fn exercise(entry: Entry, inject_duplicate_leaf: bool) -> Result<(Value, Option<Value>)> {
    let hub = IsolatedHub::start(&format!("t5-buddy-care-{entry:?}"))?;
    let socket = hub.socket().to_path_buf();

    // Seed ancient-temple biome + buddy.enabled so `owo-buddyd` stays live and Mux renders clickable habitat hearts.
    let _ = hub.config_set("display.biome", json!("ancient-temple"))?;
    let _ = hub.config_set("buddy.enabled", json!(true))?;

    let buddy_root = hub.root().join("buddy");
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
        until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(2))))?;

        let reply = match entry {
            Entry::Settings => {
                // Production Mux runtime loop: human clicks `habitat_hearts`, which dispatches
                // `service.call("buddy", "care", {"action":"pet"})` through `owod`.
                let fixture = MuxControlFixture::builder("buddy-care-ui")
                    .attach_to_hub(&hub)
                    .clock_ms(10_000)
                    .demo_mode(true)
                    .staged_packs(true)
                    .with_runtime_setup(|app| {
                        app.apply_config_map(
                            json!({
                                "display.biome": "ancient-temple",
                                "buddy.enabled": true
                            })
                            .as_object()
                            .ok_or("config map")?,
                        )?;
                        Ok(())
                    })
                    .spawn()?;
                fixture.click_target("habitat_hearts")?;
                until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(3))))?;
                fixture.shutdown()?;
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
                    read_ambient(&hub)?.and_then(|p| p["hearts"].as_u64()),
                    Some(2),
                    "rejected care action must leave hearts unchanged"
                );
                let reply =
                    invoke_frontend(entry, &socket, "buddy", "care", json!({"action": "pet"}))?
                        .ok_or("missing buddy.care reply")?;
                until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(3))))?;
                Some(reply)
            }
            Entry::Keyboard | Entry::Simulator => {
                return Err("unsupported entry for buddy.care".into());
            }
        };

        if inject_duplicate_leaf {
            // REAL fixture-level duplicate `buddy.care` delivery through `owod`: hearts stay
            // clamped at 3 and happiness at 100 while real SQLite `ledger_entries` increments to 2.
            let _ = invoke_frontend(Entry::Cli, &socket, "buddy", "care", json!({"action": "pet"}))?;
        }

        let after = read_ambient(&hub)?.ok_or("missing buddy.ambient after care")?;
        let status = hub.dispatch_dynamic("buddy", "status", Map::new())?;
        assert_eq!(status.get("hearts"), Some(&json!(3)));

        let db = BuddyDb::open_readonly(&buddy_root.join(BUDDY_DB_FILENAME))?;
        let active_id = after["active_buddy_id"]
            .as_str()
            .ok_or("missing active_buddy_id")?;
        let ledger_entries = db.recent_ledger(active_id, 10)?.len();
        drop(db);

        Ok((
            json!({
                "hearts": after["hearts"],
                "happiness": after["stats"]["happiness"],
                "pose": after["pose"],
                "quip": after["quip"],
                "marker": after["marker"],
                "ledger_entries": ledger_entries,
            }),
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
        let (trace, reply) = exercise(entry, false)?;
        println!("buddy.care {entry:?} {trace} reply={reply:?}");
        assert_eq!(trace["hearts"], json!(3));
        assert_eq!(trace["happiness"], json!(100));
        assert_eq!(trace["pose"], json!("happy"));
        assert_eq!(trace["quip"], json!("*purr* thanks!"));
        assert_eq!(trace["marker"], json!("heart"));
        assert_eq!(
            trace["ledger_entries"],
            json!(1),
            "must record exactly 1 care ledger entry with zero duplicate delivery"
        );
        traces.push(trace);
        replies.extend(reply);
    }

    assert_parity_traces_match(&traces, "buddy.care")?;
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0], replies[1],
        "CLI and MCP buddy.care JSON responses must match"
    );
    assert_eq!(replies[0]["stats"]["hearts"], json!(3));
    assert_eq!(replies[0]["delta_hearts"], json!(1));
    assert_eq!(replies[0]["already_full"], json!(false));

    // Real fixture-level duplicate `buddy.care` pet: final hearts/happiness stay identical (3/100)
    // while SQLite ledger records 2 entries and comparator rejects it.
    let (fault, _) = exercise(Entry::Mcp, true)?;
    assert_real_fault_rejected(&traces[0], &fault, &["hearts", "happiness"], "buddy.care")?;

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

fn exercise_prop_event(entry: Entry, inject_duplicate_leaf: bool) -> Result<(Value, Option<Value>)> {
    let hub = IsolatedHub::start(&format!("t5-buddy-prop-{entry:?}"))?;
    let socket = hub.socket().to_path_buf();
    let _ = hub.config_set("display.biome", json!("ancient-temple"))?;
    let _ = hub.config_set("buddy.enabled", json!(true))?;

    let buddy_root = hub.root().join("buddy");
    let prop_dir = buddy_root
        .join("global")
        .join("props")
        .join("temple-brazier");
    fs::create_dir_all(&prop_dir)?;
    let prop_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../spec/schemas/v2/fixtures/valid/prop-pack-temple-brazier.json");
    fs::copy(&prop_fixture, prop_dir.join("prop.json"))?;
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
        until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(2))))?;

        let reply = match entry {
            Entry::Settings => {
                let fixture = MuxControlFixture::builder("buddy-prop-ui")
                    .attach_to_hub(&hub)
                    .clock_ms(10_000)
                    .demo_mode(true)
                    .staged_packs(true)
                    .with_runtime_setup(|app| {
                        app.apply_config_map(
                            json!({
                                "display.biome": "ancient-temple",
                                "buddy.enabled": true
                            })
                            .as_object()
                            .ok_or("config map")?,
                        )?;
                        Ok(())
                    })
                    .spawn()?;
                fixture.click_target("habitat_prop_left")?;
                until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(3))))?;
                fixture.shutdown()?;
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
                until(|| Ok(read_ambient(&hub)?.is_some_and(|p| p["hearts"] == json!(3))))?;
                Some(r)
            }
            Entry::Keyboard | Entry::Simulator => return Err("unsupported entry".into()),
        };

        let seq_after_first = hub.state_seq()?;
        if inject_duplicate_leaf {
            // REAL fixture-level duplicate `buddy.prop_event` through `owod`: hearts stay clamped
            // at 3 while StateTable advances and buddy transitions from happy/heart -> excited/sparkle.
            let _ = invoke_frontend(
                Entry::Cli,
                &socket,
                "buddy",
                "prop_event",
                json!({"prop_id": "temple-brazier", "event": "tap"}),
            )?;
            until(|| {
                Ok(hub.state_seq()? > seq_after_first
                    && read_ambient(&hub)?.is_some_and(|p| p["pose"] == json!("excited")))
            })?;
        }

        let after_entry = read_ambient_entry(&hub)?.ok_or("missing ambient after prop_event")?;
        let after = &after_entry["payload"];
        Ok((
            json!({
                "hearts": after["hearts"],
                "pose": after["pose"],
                "marker": after["marker"],
            }),
            reply,
        ))
    })();

    stop_buddy.store(true, Ordering::SeqCst);
    let _ = buddy_handle.join();
    result
}

pub(super) fn prop_event_replay() -> Result {
    let mut traces = Vec::new();
    let mut replies = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let (trace, reply) = exercise_prop_event(entry, false)?;
        assert_eq!(trace["hearts"], json!(3));
        assert_eq!(trace["pose"], json!("happy"));
        traces.push(trace);
        replies.extend(reply);
    }
    assert_parity_traces_match(&traces, "buddy.prop_event")?;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["hearts"], json!(3));
    assert_eq!(replies[0], replies[1]);

    // Real fixture-level duplicate `buddy.prop_event` tap: final hearts==3 matches identically
    // while real StateTable `ambient_rev` and `pose` diverge and comparator rejects it.
    let (fault, _) = exercise_prop_event(Entry::Mcp, true)?;
    assert_real_fault_rejected(&traces[0], &fault, &["hearts"], "buddy.prop_event")?;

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
