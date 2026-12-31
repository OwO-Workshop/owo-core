//! Tier 5 Control Parity (`PROG-104`) for `#603`: single-owner `DisplayPackStore` across
//! isolated `owod` hubs, exercising `display.biome` switching (Mux UI `mux.inject`, `owo` CLI,
//! `owo mcp`) and declarative `mux.skin` override + fail-closed fallback (`owo` CLI, `owo mcp` —
//! `mux.skin` has no standalone raw-JSON UI widget, documented explicitly).
//!
//! Verifies:
//! 1. Identical `mux.status`, `mux.capture` (`skin`, `chrome_style`, `slot_mode`, `layout_rects`),
//!    and exact `+1` `owod` `config_rev` per valid `display.biome` mutation across Mux UI, CLI, MCP.
//! 2. `0` `config_rev` mutation on type-rejected `display.biome` and zero biome mutation on
//!    path-traversal `display.biome`.
//! 3. Valid `mux.skin` (`z_index: 25`, `pointer_events: false` ornament) applies identically across
//!    CLI & MCP with `mux.status == mux.capture` and identical `layout_rects`.
//! 4. Invalid `mux.skin` (`pointer_events: true`) fails closed to minimal `clean-studio` with `0`
//!    ornaments, non-empty `skin_fallback_notice`, and zero `mux.status` vs `mux.capture` divergence.
//! 5. Real fixture-level duplicate config writes (`inject_real_config_bounce`) are caught by the
//!    parity comparator even when final observed biome/skin state matches identically.

use std::sync::Arc;

use owo_ctl::sim::SimClock;
use owo_mux::headless::DEFAULT_BORING_SKIN;
use owo_mux::render_target::ORNAMENT_PASSTHROUGH_KIND;
use owod::hub::{HubConfig, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, until_with, Entry, FixtureTempDir,
    IsolatedHub, MuxControlFixture, Result, LIMIT,
};

fn read_config(hub: &IsolatedHub) -> Result<(u64, Map<String, Value>)> {
    let mut params = Map::new();
    params.insert("keys".into(), json!(["display.biome", "mux.skin"]));
    let resp = hub.call_raw("config.get", params)?;
    let rev = resp.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
    let cfg = resp
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .ok_or("config.get missing config object")?;
    Ok((rev, cfg))
}

fn valid_skin_json() -> String {
    json!({
        "schema": "owo.skin-pack.v1",
        "id": "parity-temple-skin",
        "label": "Parity Temple",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "tokens": { "bg": "#110918", "accent": "#38bdf8" },
        "chrome": { "border_px": 2, "corner_radius_px": 0, "shadow_alpha": 140, "pixel_snapped": true },
        "ornaments": [{
            "id": "parity_vine",
            "x": 16.0,
            "y": 48.0,
            "width": 12.0,
            "height": 10.0,
            "color": "#84cc16",
            "z_index": 25,
            "pointer_events": false
        }]
    })
    .to_string()
}

fn invalid_skin_json() -> String {
    json!({
        "schema": "owo.skin-pack.v1",
        "id": "evil-pointer-skin",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "ornaments": [{
            "id": "evil_hit",
            "x": 10.0,
            "y": 10.0,
            "width": 20.0,
            "height": 20.0,
            "color": "#ff0000",
            "z_index": 25,
            "pointer_events": true
        }]
    })
    .to_string()
}

fn observe_mux(fixture: &MuxControlFixture) -> Result<(Value, Value)> {
    let cap = fixture.capture_sized(Some(1440), Some(900), None, true)?;
    let status = fixture.status()?;
    let (scene_skin, ornaments, resolved_palette_id) = {
        let mut ctrl = fixture.controller().lock().map_err(|_| "Mux lock poisoned")?;
        let guard = ctrl.runtime_mut();
        let (scene, _) = guard.build_scene(1440, 900, 1.0)?;
        let ornaments = scene
            .quads
            .iter()
            .filter(|q| q.kind == ORNAMENT_PASSTHROUGH_KIND)
            .count();
        (
            scene.skin,
            ornaments,
            guard.shell().resolved_theme().palette_id,
        )
    };
    let rects = cap
        .get("layout_rects")
        .cloned()
        .ok_or("missing layout_rects")?;
    let obs = json!({
        "status_biome": status.get("biome"),
        "resolved_palette_id": resolved_palette_id,
        "status_skin": status.get("skin"),
        "status_chrome_style": status.get("chrome_style"),
        "status_has_fallback_notice": status
            .get("skin_fallback_notice")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "capture_skin": cap.get("skin"),
        "capture_chrome_style": cap.get("chrome_style"),
        "capture_slot_mode": cap.get("slot_mode"),
        "scene_skin": scene_skin,
        "ornament_count": ornaments,
    });
    assert_eq!(
        obs["status_biome"], obs["resolved_palette_id"],
        "mux.status.biome must match resolved theme palette_id"
    );
    assert_eq!(
        obs["status_skin"], obs["capture_skin"],
        "mux.status.skin must match mux.capture.skin"
    );
    assert_eq!(
        obs["status_chrome_style"], obs["capture_chrome_style"],
        "mux.status.chrome_style must match mux.capture.chrome_style"
    );
    Ok((obs, rects))
}

fn spawn_pack_fixture(prefix: &str) -> Result<(FixtureTempDir, IsolatedHub, MuxControlFixture)> {
    let tmp = FixtureTempDir::new(prefix)?;
    let hub_core =
        MicrokernelHub::open_with_clock(HubConfig::in_dir(tmp.path()), Arc::new(SimClock::new(100_000)))?;
    let hub = IsolatedHub::start_in_dir_with_hub(tmp.path(), hub_core)?;
    let fixture = MuxControlFixture::builder(prefix)
        .attach_to_hub(&hub)
        .clock_ms(10_000)
        .demo_mode(true)
        .staged_packs(true)
        .spawn()?;
    Ok((tmp, hub, fixture))
}

fn run_biome_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (_tmp, hub, fixture) = spawn_pack_fixture(&format!("parity-603-biome-{entry:?}"))?;
    let (rev0, _) = read_config(&hub)?;
    let (_, base_rects) = observe_mux(&fixture)?;

    // Phase 1: Switch `display.biome` -> `"ancient-temple"` via entry point.
    match entry {
        Entry::Settings => {
            let _ = fixture.click_target("top_bar_palette_picker")?;
            let _ = fixture.click_target("palette_opt_ancient-temple")?;
        }
        Entry::Cli => {
            let _ = hub.config_set("display.biome", json!("ancient-temple"))?;
        }
        Entry::Mcp => {
            let resp = hub.invoke_mcp_config_set("display.biome", json!("ancient-temple"))?;
            assert_eq!(resp["result"]["isError"], Value::Bool(false), "{resp}");
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    }

    until_with(LIMIT, || {
        let (rev, cfg) = read_config(&hub)?;
        let synced = fixture
            .controller()
            .lock()
            .map_err(|_| "Mux lock")?
            .runtime()
            .shell()
            .active_biome_id()
            == "ancient-temple";
        Ok(rev == rev0 + 1
            && cfg.get("display.biome") == Some(&json!("ancient-temple"))
            && synced)
    })?;
    let mut rev1 = read_config(&hub)?.0;
    assert_eq!(rev1, rev0 + 1, "{entry:?}: expected +1 config_rev");

    if inject_duplicate_leaf {
        // REAL fixture-level duplicate config write + restore through `owod`:
        // final biome stays `ancient-temple` identically while `biome_rev_delta` jumps 1 -> 3.
        rev1 = hub.inject_real_config_bounce(
            "display.biome",
            json!("minimal"),
            json!("ancient-temple"),
        )?;
        until_with(LIMIT, || {
            Ok(fixture
                .controller()
                .lock()
                .map_err(|_| "Mux lock")?
                .runtime()
                .shell()
                .active_biome_id()
                == "ancient-temple")
        })?;
    }

    let (biome_obs, biome_rects) = observe_mux(&fixture)?;
    assert_eq!(base_rects, biome_rects, "{entry:?}: layout invariant drifted");

    // Phase 2: Invalid biome input must fail closed with 0 `config_rev` bumps and 0 active biome change.
    let rejected_bad_biome = match entry {
        Entry::Settings => {
            let _ = fixture.click_target("top_bar_palette_picker")?;
            let res = fixture.click_target("palette_opt_../../etc/passwd");
            let unchanged = fixture
                .controller()
                .lock()
                .map_err(|_| "Mux lock")?
                .runtime()
                .shell()
                .active_biome_id()
                == "ancient-temple";
            res.is_err() && unchanged
        }
        Entry::Cli => hub.config_set("display.biome", json!(999)).is_err(),
        Entry::Mcp => {
            let resp = hub.invoke_mcp_config_set("display.biome", json!(999))?;
            resp["result"]["isError"] == Value::Bool(true)
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    };
    assert!(rejected_bad_biome, "{entry:?}: bad biome must fail closed");
    let (rev_after_bad, _) = read_config(&hub)?;
    assert_eq!(
        rev_after_bad, rev1,
        "{entry:?}: rejected biome must produce 0 rev bumps"
    );

    fixture.shutdown()?;
    Ok(json!({
        "biome_rev_delta": rev1 - rev0,
        "biome_obs": biome_obs,
        "bad_biome_rejected": rejected_bad_biome,
        "bad_rev_delta": rev_after_bad - rev1,
    }))
}

fn run_skin_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (_tmp, hub, fixture) = spawn_pack_fixture(&format!("parity-603-skin-{entry:?}"))?;
    let (_, base_rects) = observe_mux(&fixture)?;

    let set_key = |key: &str, val: &str| -> Result {
        match entry {
            Entry::Cli => {
                let _ = hub.config_set(key, json!(val))?;
                Ok(())
            }
            Entry::Mcp => {
                let resp = hub.invoke_mcp_config_set(key, json!(val))?;
                assert_eq!(resp["result"]["isError"], Value::Bool(false), "{resp}");
                Ok(())
            }
            other => Err(format!("unsupported skin entry {other:?}").into()),
        }
    };

    // 0. Activate pixel biome `ancient-temple` first so fail-closed fallback visibly transitions
    //    from Pixel -> Minimal `clean-studio` / `slate-dark` (AC 3).
    let (rev0, _) = read_config(&hub)?;
    set_key("display.biome", "ancient-temple")?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&hub)?;
        let synced = fixture
            .controller()
            .lock()
            .map_err(|_| "Mux lock")?
            .runtime()
            .shell()
            .active_biome_id()
            == "ancient-temple";
        Ok(rev == rev0 + 1 && synced)
    })?;

    // 1. Valid `mux.skin` with z_index=25, pointer_events=false ornament.
    set_key("mux.skin", &valid_skin_json())?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&hub)?;
        let skin_active = fixture
            .status()?
            .get("skin")
            .and_then(Value::as_str)
            == Some("parity-temple-skin");
        Ok(rev == rev0 + 2 && skin_active)
    })?;
    let (valid_obs, valid_rects) = observe_mux(&fixture)?;
    assert_eq!(
        base_rects, valid_rects,
        "valid mux.skin must preserve layout_rects"
    );
    assert_eq!(valid_obs["ornament_count"], json!(1));
    assert_eq!(valid_obs["status_biome"], json!("ancient-temple"));

    // 2. Invalid `mux.skin` (`pointer_events: true`) fails closed to minimal `clean-studio` /
    //    `slate-dark` with 0 ornaments and non-empty fallback notice across status + capture.
    set_key("mux.skin", &invalid_skin_json())?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&hub)?;
        let fell_back = fixture
            .status()?
            .get("skin")
            .and_then(Value::as_str)
            == Some(DEFAULT_BORING_SKIN);
        Ok(rev == rev0 + 3 && fell_back)
    })?;
    let (invalid_obs, invalid_rects) = observe_mux(&fixture)?;
    assert_eq!(
        base_rects, invalid_rects,
        "fallback skin must preserve layout_rects"
    );
    assert_eq!(invalid_obs["ornament_count"], json!(0));
    assert_eq!(invalid_obs["status_biome"], json!("minimal"));
    assert_eq!(invalid_obs["status_chrome_style"], json!("minimal"));
    assert_eq!(invalid_obs["status_has_fallback_notice"], json!(true));

    // 3. Clearing `mux.skin` via `""` cleanly exits fail-closed fallback and restores `ancient-temple`.
    set_key("mux.skin", "")?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&hub)?;
        let restored = fixture
            .status()?
            .get("chrome_style")
            .and_then(Value::as_str)
            == Some("pixel");
        Ok(rev == rev0 + 4 && restored)
    })?;
    let mut rev_end = read_config(&hub)?.0;
    if inject_duplicate_leaf {
        // REAL fixture-level duplicate skin write + clear bounce through `owod`:
        // final cleared skin state matches identically while `skin_rev_delta` advances 4 -> 6.
        rev_end = hub.inject_real_config_bounce("mux.skin", json!(valid_skin_json()), json!(""))?;
        until_with(LIMIT, || {
            Ok(fixture
                .status()?
                .get("chrome_style")
                .and_then(Value::as_str)
                == Some("pixel"))
        })?;
    }
    let (cleared_obs, cleared_rects) = observe_mux(&fixture)?;
    assert_eq!(
        base_rects, cleared_rects,
        "clearing mux.skin must preserve layout_rects"
    );
    assert_eq!(cleared_obs["status_biome"], json!("ancient-temple"));
    assert_eq!(cleared_obs["status_chrome_style"], json!("pixel"));
    assert_eq!(cleared_obs["status_has_fallback_notice"], json!(false));

    fixture.shutdown()?;
    Ok(json!({
        "skin_rev_delta": rev_end - rev0,
        "valid_skin_obs": valid_obs,
        "invalid_skin_obs": invalid_obs,
        "cleared_skin_obs": cleared_obs,
    }))
}

pub fn display_pack_store_biome_and_skin_parity() -> Result {
    // 1. `display.biome` parity across Mux UI (`mux.inject`), CLI (`config.set`), MCP (`owo_config_set`).
    let mut biome_traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let trace = run_biome_trace(entry, false)?;
        println!("display.biome#603 {entry:?} {trace}");
        biome_traces.push(trace);
    }
    assert_parity_traces_match(&biome_traces, "display.biome#603")?;
    let biome_fault = run_biome_trace(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &biome_traces[0],
        &biome_fault,
        &["biome_obs", "bad_biome_rejected"],
        "display.biome#603",
    )?;

    // 2. `mux.skin` valid + fail-closed + clear parity across CLI & MCP (no raw-JSON UI widget exists).
    let mut skin_traces = Vec::new();
    for entry in [Entry::Cli, Entry::Mcp] {
        let trace = run_skin_trace(entry, false)?;
        println!("mux.skin#603 {entry:?} {trace}");
        skin_traces.push(trace);
    }
    assert_parity_traces_match(&skin_traces, "mux.skin#603")?;
    let skin_fault = run_skin_trace(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &skin_traces[0],
        &skin_fault,
        &["valid_skin_obs", "invalid_skin_obs", "cleared_skin_obs"],
        "mux.skin#603",
    )?;

    println!(
        "{}",
        json!({
            "action": "display.pack_store_603",
            "biome_entries": ["mux_ui", "owo_cli", "owo_mcp"],
            "skin_entries": ["owo_cli", "owo_mcp"],
            "skin_ui_note": "mux.skin is a declarative JSON config key with no standalone raw-JSON UI widget",
            "divergent_observation": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
