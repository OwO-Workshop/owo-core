//! Tier 5 Control Parity (`PROG-104`) for `#596`: Biome #1 (`minimal`), selectable color scheme
//! presets, fail-closed WCAG 2.1 AA custom color schemes, and live `268×92` System Metrics strip.
//!
//! Runs THREE independent isolated `owod` + connected `MuxRuntime` (`MuxControlFixture`) traces —
//! one per entry point (`Entry::Settings` Mux UI, `Entry::Cli`, `Entry::Mcp`) — proving identical
//! starting-state convergence, exact `config_rev` increments on valid writes, identical `mux.capture`
//! wire fields + rendered RGB tokens + live `SYSTEM METRICS` strip, identical fail-closed
//! rejection (`0` `config_rev` bump) on low-contrast custom palettes, and real fixture-level
//! duplicate config-write detection.

use std::sync::Arc;

use owo_ctl::sim::SimClock;
use owod::hub::{HubConfig, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, until_with, Entry, FixtureTempDir,
    IsolatedHub, MuxControlFixture, Result, LIMIT,
};

fn valid_custom_palette() -> Value {
    json!({
        "bg": "#0b1020",
        "surface": "#12182b",
        "chrome": "#182038",
        "term_bg": "#080c18",
        "border": "#2a3556",
        "text": "#f1f5f9",
        "muted": "#94a3b8",
        "accent": "#38bdf8",
        "accent2": "#a78bfa"
    })
}

fn invalid_low_contrast_palette() -> Value {
    json!({
        "bg": "#111111",
        "surface": "#151515",
        "chrome": "#191919",
        "term_bg": "#111111",
        "border": "#222222",
        "text": "#222222",
        "muted": "#333333",
        "accent": "#555555",
        "accent2": "#666666"
    })
}

fn read_display_config(hub: &IsolatedHub) -> Result<(u64, Map<String, Value>)> {
    let mut params = Map::new();
    params.insert(
        "keys".into(),
        json!([
            "display.biome",
            "display.color_scheme",
            "display.custom_palette"
        ]),
    );
    let resp = hub.call_raw("config.get", params)?;
    let rev = resp.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
    let cfg = resp
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .ok_or("config.get missing config object")?;
    Ok((rev, cfg))
}

fn capture_connected_mux(fixture: &MuxControlFixture) -> Result<Value> {
    let cap = fixture.capture_sized(Some(1440), Some(900), None, true)?;
    let mut ctrl = fixture.controller().lock().map_err(|_| "Mux lock poisoned")?;
    let guard = ctrl.runtime_mut();
    let (scene, _) = guard.build_scene(1440, 900, 1.0)?;
    let has_metrics_header = scene.texts.iter().any(|t| t.text == "SYSTEM METRICS");
    let has_placeholder = scene.texts.iter().any(|t| {
        matches!(
            t.text.as_str(),
            "clean-studio" | "0.0% idle" | "0 MB" | "owo-buddy: paused"
        )
    });
    assert!(has_metrics_header, "Biome #1 must render SYSTEM METRICS");
    assert!(
        !has_placeholder,
        "Biome #1 must emit zero retired static placeholder strings"
    );
    let theme = guard.shell().resolved_theme();
    Ok(json!({
        "biome": guard.shell().active_biome_id(),
        "color_scheme": cap.get("color_scheme"),
        "chrome_style": cap.get("chrome_style"),
        "slot_mode": cap.get("slot_mode"),
        "has_metrics_header": has_metrics_header,
        "has_placeholder": has_placeholder,
        "bg": [theme.tokens.bg.r, theme.tokens.bg.g, theme.tokens.bg.b],
        "accent": [theme.tokens.accent.r, theme.tokens.accent.g, theme.tokens.accent.b],
    }))
}

fn run_entry_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let tmp = FixtureTempDir::new(&format!("parity-596-{entry:?}"))?;
    let hub_core = MicrokernelHub::open_with_clock(
        HubConfig::in_dir(tmp.path()),
        Arc::new(SimClock::new(100_000)),
    )?;
    let hub = IsolatedHub::start_in_dir_with_hub(tmp.path(), hub_core)?;
    let fixture = MuxControlFixture::builder(format!("parity-596-{entry:?}"))
        .attach_to_hub(&hub)
        .clock_ms(10_000)
        .demo_mode(true)
        .spawn()?;

    let (rev_initial, _) = read_display_config(&hub)?;

    // Phase 1: Select Biome #1 + `nord-clean` preset through the entry point.
    let preset_entries = json!([
        { "key": "display.biome", "value": "minimal" },
        { "key": "display.color_scheme", "value": "nord-clean" }
    ]);
    match entry {
        Entry::Settings => {
            let _ = fixture.click_target("top_bar_palette_picker")?;
            let _ = fixture.click_target("palette_scheme_nord-clean")?;
        }
        Entry::Cli => {
            let _ = hub.config_set_entries(preset_entries)?;
        }
        Entry::Mcp => {
            let resp = hub.invoke_mcp_config_set_entries(preset_entries)?;
            assert_eq!(
                resp["result"]["isError"],
                Value::Bool(false),
                "unexpected MCP preset error: {resp}"
            );
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    }

    until_with(LIMIT, || {
        let (rev, cfg) = read_display_config(&hub)?;
        let mux_synced = fixture
            .controller()
            .lock()
            .map_err(|_| "Mux lock")?
            .runtime()
            .shell()
            .active_color_scheme()
            == "nord-clean";
        Ok(rev == rev_initial + 1
            && cfg.get("display.biome") == Some(&json!("minimal"))
            && cfg.get("display.color_scheme") == Some(&json!("nord-clean"))
            && mux_synced)
    })?;
    let mut rev_after_preset = read_display_config(&hub)?.0;
    assert_eq!(
        rev_after_preset,
        rev_initial + 1,
        "{entry:?}: preset switch must increment owod config_rev by exactly +1"
    );
    if inject_duplicate_leaf {
        // REAL fixture-level duplicate scheme bounce through `owod`: final scheme stays
        // `nord-clean` identically while `preset_rev_delta` increments 1 -> 3.
        rev_after_preset = hub.inject_real_config_bounce(
            "display.color_scheme",
            json!("slate-dark"),
            json!("nord-clean"),
        )?;
        until_with(LIMIT, || {
            Ok(fixture
                .controller()
                .lock()
                .map_err(|_| "Mux lock")?
                .runtime()
                .shell()
                .active_color_scheme()
                == "nord-clean")
        })?;
    }
    let preset_view = capture_connected_mux(&fixture)?;

    // Phase 2: Apply valid custom WCAG-AA palette through the entry point.
    let custom = valid_custom_palette();
    let custom_entries = json!([
        { "key": "display.biome", "value": "minimal" },
        { "key": "display.color_scheme", "value": "custom" },
        { "key": "display.custom_palette", "value": custom.clone() }
    ]);
    match entry {
        Entry::Settings => {
            let _ = fixture.click_target("top_bar_palette_picker")?;
            let _ = fixture.click_target("palette_scheme_customize")?;
            {
                let mut ctrl = fixture.controller().lock().map_err(|_| "Mux lock")?;
                for (k, v) in custom.as_object().ok_or("custom obj")? {
                    if let Some(hex) = v.as_str() {
                        ctrl.runtime_mut()
                            .shell_mut()
                            .settings_mut()
                            .set_custom_palette_draft_token(k, hex);
                    }
                }
            }
            let _ = fixture.click_target("settings_custom_palette_apply")?;
            let _ = fixture.click_target("settings_close")?;
        }
        Entry::Cli => {
            let _ = hub.config_set_entries(custom_entries)?;
        }
        Entry::Mcp => {
            let resp = hub.invoke_mcp_config_set_entries(custom_entries)?;
            assert_eq!(
                resp["result"]["isError"],
                Value::Bool(false),
                "unexpected MCP custom error: {resp}"
            );
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    }

    until_with(LIMIT, || {
        let (rev, cfg) = read_display_config(&hub)?;
        let ctrl = fixture.controller().lock().map_err(|_| "Mux lock")?;
        let theme = ctrl.runtime().shell().resolved_theme();
        Ok(rev == rev_after_preset + 1
            && cfg.get("display.color_scheme") == Some(&json!("custom"))
            && cfg.get("display.custom_palette") == Some(&custom)
            && theme.tokens.bg.r == 0x0b
            && theme.tokens.accent.r == 0x38)
    })?;
    let (rev_after_custom, _) = read_display_config(&hub)?;
    assert_eq!(
        rev_after_custom,
        rev_after_preset + 1,
        "{entry:?}: valid custom palette must increment owod config_rev by exactly +1"
    );
    let custom_view = capture_connected_mux(&fixture)?;

    // Phase 3: Negative parity — low-contrast custom palette MUST fail closed with 0 rev bump.
    let bad = invalid_low_contrast_palette();
    let rejected = match entry {
        Entry::Settings => {
            let _ = fixture.click_target("top_bar_palette_picker")?;
            let _ = fixture.click_target("palette_scheme_customize")?;
            let ui_rev_before = {
                let mut ctrl = fixture.controller().lock().map_err(|_| "Mux lock")?;
                let guard = ctrl.runtime_mut();
                let rev = guard.shell().settings().config_rev();
                guard
                    .shell_mut()
                    .settings_mut()
                    .set_custom_palette_draft_token("bg", "#111111");
                guard
                    .shell_mut()
                    .settings_mut()
                    .set_custom_palette_draft_token("text", "#222222");
                rev
            };
            let _ = fixture.click_target("settings_custom_palette_apply")?;
            let ctrl = fixture.controller().lock().map_err(|_| "Mux lock")?;
            let guard = ctrl.runtime();
            let err_shown = guard
                .shell()
                .settings()
                .custom_palette_error()
                .is_some();
            let rev_unchanged = guard.shell().settings().config_rev() == ui_rev_before;
            drop(ctrl);
            let _ = fixture.click_target("settings_close")?;
            err_shown && rev_unchanged
        }
        Entry::Cli => hub.config_set("display.custom_palette", bad).is_err(),
        Entry::Mcp => {
            let resp = hub.invoke_mcp_config_set("display.custom_palette", bad)?;
            resp["result"]["isError"] == Value::Bool(true)
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    };
    assert!(
        rejected,
        "{entry:?}: low-contrast custom palette must fail closed"
    );

    let (rev_after_bad, cfg_after_bad) = read_display_config(&hub)?;
    assert_eq!(
        rev_after_bad, rev_after_custom,
        "{entry:?}: rejected low-contrast palette must produce 0 owod config_rev mutations"
    );
    assert_eq!(cfg_after_bad.get("display.custom_palette"), Some(&custom));

    fixture.shutdown()?;
    Ok(json!({
        "preset_rev_delta": rev_after_preset - rev_initial,
        "preset_view": preset_view,
        "custom_rev_delta": rev_after_custom - rev_after_preset,
        "custom_view": custom_view,
        "bad_rejected": rejected,
        "bad_rev_delta": rev_after_bad - rev_after_custom,
    }))
}

pub fn biome1_color_scheme_and_wcag_parity() -> Result {
    let entries = [Entry::Settings, Entry::Cli, Entry::Mcp];
    let mut traces = Vec::with_capacity(entries.len());
    for entry in entries {
        let trace = run_entry_trace(entry, false)?;
        println!("display.biome1_custom_palette {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "display.biome1_custom_palette")?;
    let fault = run_entry_trace(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["preset_view", "custom_view", "bad_rejected"],
        "display.biome1_custom_palette",
    )?;
    println!(
        "{}",
        json!({
            "action": "display.biome1_custom_palette",
            "entries": ["mux_ui", "owo_cli", "owo_mcp"],
            "valid_parity": "identical_isolated_traces",
            "low_contrast_reject": "fail_closed_zero_rev_bump",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
