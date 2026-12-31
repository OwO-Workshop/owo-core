//! Tier 5 OwO Control parity suite for terminal typography & zoom (`OwO-Workshop/owo-core#352`):
//! - `mux.font_size` across keyboard zoom (`⌘+` / `⌘-` / `⌘0`), `owo config set`, and `owo mcp`
//! - `mux.font_family` across Settings UI edit, `owo config set`, and `owo mcp`
//! - Live grid `(cols, rows)` recomputation and `ptyd.session_resize` `(xpixel, ypixel)` updates.

#![cfg(target_os = "macos")]

mod common;

use std::time::Duration;

use common::{
    assert_parity_traces_match, assert_real_fault_rejected, until_with, MuxControlFixture,
};
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::clock::ManualClock;
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParityEntry {
    Ui,
    Cli,
    Mcp,
}

fn until<F: FnMut() -> TestResult<bool>>(predicate: F) -> TestResult {
    until_with(TIMEOUT, predicate)
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn run_font_size_parity_trace(
    entry: ParityEntry,
    inject_duplicate_leaf: bool,
) -> TestResult<Value> {
    let fixture = MuxControlFixture::builder(format!("tz-sz-{entry:?}"))
        .clock_ms(50_000)
        .demo_mode(true)
        .with_runtime_setup(|app| {
            app.shell_mut().sync_terminal_grid_for_viewport(1_440, 900);
            assert!((app.shell().terminal_font_size() - 13.0).abs() < 1e-6);
            Ok(())
        })
        .spawn()?;
    let (initial_cols, initial_rows) = {
        let g = fixture.controller().lock().map_err(|_| "Mux lock")?;
        let g = g.runtime();
        (
            g.shell().terminal().with_vt(|vt| vt.cols()),
            g.shell().terminal().with_vt(|vt| vt.rows()),
        )
    };
    let wakes_before = fixture.host_wake_count();

    // Target: zoom from 13.0pt -> 15.0pt (+2 steps via Cmd+= twice, or direct CLI/MCP config.set).
    match entry {
        ParityEntry::Ui => {
            fixture.inject_typed(&[
                InjectEvent::KeyTap {
                    key: "=".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "+".into(),
                    modifiers: vec!["cmd".into(), "shift".into()],
                    count: 1,
                },
            ])?;
        }
        ParityEntry::Cli => {
            let _ = fixture.hub().invoke_cli_config_set("mux.font_size", "15")?;
        }
        ParityEntry::Mcp => {
            let response = fixture
                .hub()
                .invoke_mcp_config_set("mux.font_size", json!(15.0))?;
            assert!(
                response.get("error").is_none(),
                "MCP owo_config_set failed: {response}"
            );
        }
    }

    until(|| {
        let cfg = fixture.hub().config_get()?;
        let persisted_size = cfg["config"]["mux.font_size"].as_f64();
        let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
        let guard = guard.runtime();
        let live_size = guard.shell().terminal_font_size();
        let cols_shrunk = guard.shell().terminal().with_vt(|vt| vt.cols()) < initial_cols;
        let rows_shrunk = guard.shell().terminal().with_vt(|vt| vt.rows()) < initial_rows;
        Ok(persisted_size.is_some_and(|v| (v - 15.0).abs() < 1e-6)
            && (live_size - 15.0).abs() < 1e-6
            && cols_shrunk
            && rows_shrunk)
    })?;

    if !matches!(entry, ParityEntry::Ui) {
        assert!(
            fixture.host_wake_count() > wakes_before,
            "remote {entry:?} mux.font_size write must wake parked AppKit host"
        );
    }

    // Verify idempotent duplicate CLI write costs zero extra config_rev (including UI -> CLI whole-number parity).
    if matches!(entry, ParityEntry::Ui | ParityEntry::Cli) {
        let rev_before = fixture.hub().config_rev()?;
        let _ = fixture.hub().invoke_cli_config_set("mux.font_size", "15")?;
        let rev_after = fixture.hub().config_rev()?;
        assert_eq!(
            rev_after, rev_before,
            "idempotent duplicate mux.font_size write after {entry:?} must cost zero extra config revisions"
        );
    }

    if inject_duplicate_leaf {
        // REAL fixture-level duplicate config bounce through `owod`: final font_size/cols/rows
        // match identically while real `config_rev` increments by 2.
        let _ = fixture
            .hub()
            .inject_real_config_bounce("mux.font_size", json!(14.0), json!(15.0))?;
        until(|| {
            let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
            Ok((guard.runtime().shell().terminal_font_size() - 15.0).abs() < 1e-6)
        })?;
    }

    let cfg = fixture.hub().config_get()?;
    let rpc_status = fixture.status()?;
    let trace = {
        let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
        let guard = guard.runtime();
        let metrics = guard.shell().terminal_cell_metrics();
        json!({
            "persisted_size": cfg["config"]["mux.font_size"].as_f64(),
            "live_size": guard.shell().terminal_font_size(),
            "status_size": rpc_status["font_size"].as_f64(),
            "status_cell_width": rpc_status["cell_width"].as_f64(),
            "status_line_height": rpc_status["line_height"].as_f64(),
            "cols": guard.shell().terminal().with_vt(|vt| vt.cols()),
            "rows": guard.shell().terminal().with_vt(|vt| vt.rows()),
            "cell_width": metrics.cell_width,
            "line_height": metrics.line_height,
            "config_rev": cfg["config_rev"].as_u64().unwrap_or(0),
        })
    };
    fixture.shutdown()?;
    Ok(trace)
}

fn run_font_family_parity_trace(
    entry: ParityEntry,
    inject_duplicate_leaf: bool,
) -> TestResult<Value> {
    let fixture = MuxControlFixture::builder(format!("tz-fm-{entry:?}"))
        .clock_ms(60_000)
        .demo_mode(true)
        .with_runtime_setup(|app| {
            app.shell_mut().sync_terminal_grid_for_viewport(1_440, 900);
            assert_eq!(app.shell().terminal_font_family(), "0xProto");
            Ok(())
        })
        .spawn()?;
    let wakes_before = fixture.host_wake_count();

    match entry {
        ParityEntry::Ui => {
            // Open Settings UI, search mux.font_family, begin inline edit, type "Menlo", commit Enter.
            fixture.open_settings()?;
            fixture.type_text("mux.font_family")?;
            fixture.click_target("settings_edit_mux.font_family")?;
            let mut events: Vec<InjectEvent> = (0..16)
                .map(|_| InjectEvent::KeyTap {
                    key: "Backspace".into(),
                    modifiers: Vec::new(),
                    count: 1,
                })
                .collect();
            events.push(InjectEvent::Text {
                text: "Menlo".into(),
            });
            events.push(InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            });
            fixture.inject_typed(&events)?;
        }
        ParityEntry::Cli => {
            let _ = fixture
                .hub()
                .invoke_cli_config_set("mux.font_family", "Menlo")?;
        }
        ParityEntry::Mcp => {
            let response = fixture
                .hub()
                .invoke_mcp_config_set("mux.font_family", json!("Menlo"))?;
            assert!(
                response.get("error").is_none(),
                "MCP owo_config_set failed: {response}"
            );
        }
    }

    until(|| {
        let cfg = fixture.hub().config_get()?;
        let persisted = cfg["config"]["mux.font_family"] == json!("Menlo");
        let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
        Ok(persisted && guard.runtime().shell().terminal_font_family() == "Menlo")
    })?;

    if !matches!(entry, ParityEntry::Ui) {
        assert!(
            fixture.host_wake_count() > wakes_before,
            "remote {entry:?} mux.font_family write must wake parked AppKit host"
        );
    }

    if inject_duplicate_leaf {
        // REAL fixture-level duplicate config bounce through `owod`: final family/cols/rows match
        // identically while real `config_rev` increments by 2.
        let _ = fixture
            .hub()
            .inject_real_config_bounce("mux.font_family", json!("0xProto"), json!("Menlo"))?;
        until(|| {
            let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
            Ok(guard.runtime().shell().terminal_font_family() == "Menlo")
        })?;
    }

    let cfg = fixture.hub().config_get()?;
    let rpc_status = fixture.status()?;
    let trace = {
        let guard = fixture.controller().lock().map_err(|_| "Mux lock")?;
        let guard = guard.runtime();
        json!({
            "persisted_family": cfg["config"]["mux.font_family"],
            "live_family": guard.shell().terminal_font_family(),
            "status_family": rpc_status["font_family"],
            "cols": guard.shell().terminal().with_vt(|vt| vt.cols()),
            "rows": guard.shell().terminal().with_vt(|vt| vt.rows()),
            "config_rev": cfg["config_rev"].as_u64().unwrap_or(0),
        })
    };
    fixture.shutdown()?;
    Ok(trace)
}

#[test]
fn typography_and_zoom_tier5_control_parity_across_ui_cli_and_mcp() -> TestResult {
    let mut size_traces = Vec::new();
    for entry in [ParityEntry::Ui, ParityEntry::Cli, ParityEntry::Mcp] {
        let trace = run_font_size_parity_trace(entry, false)?;
        println!("mux.font_size {entry:?} {trace}");
        size_traces.push(trace);
    }
    assert_parity_traces_match(&size_traces, "mux.font_size")?;
    // Real fixture-level duplicate config bounce: final size/metrics/cols/rows match identically
    // while real `config_rev` advances by 2 and comparator rejects it.
    let fault_size = run_font_size_parity_trace(ParityEntry::Cli, true)?;
    assert_real_fault_rejected(
        &size_traces[0],
        &fault_size,
        &[
            "persisted_size",
            "live_size",
            "status_size",
            "cols",
            "rows",
            "cell_width",
            "line_height",
        ],
        "mux.font_size",
    )?;

    let mut family_traces = Vec::new();
    for entry in [ParityEntry::Ui, ParityEntry::Cli, ParityEntry::Mcp] {
        let trace = run_font_family_parity_trace(entry, false)?;
        println!("mux.font_family {entry:?} {trace}");
        family_traces.push(trace);
    }
    assert_parity_traces_match(&family_traces, "mux.font_family")?;
    let fault_fam = run_font_family_parity_trace(ParityEntry::Cli, true)?;
    assert_real_fault_rejected(
        &family_traces[0],
        &fault_fam,
        &[
            "persisted_family",
            "live_family",
            "status_family",
            "cols",
            "rows",
        ],
        "mux.font_family",
    )?;

    println!(
        "{}",
        json!({
            "action": "config.set(mux.font_family, mux.font_size) + Cmd+/-/0 zoom",
            "entries": ["Ui", "Cli", "Mcp"],
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

#[test]
fn cmd_zoom_shortcuts_recompute_grid_and_reset_to_default() -> TestResult {
    use owo_mux::shell::BoringShell;

    let mut shell = BoringShell::new();
    let clock = ManualClock::new(100);
    shell.sync_terminal_grid_for_viewport(1_440, 900);
    let base_cols = shell.terminal().with_vt(|vt| vt.cols());
    let base_rows = shell.terminal().with_vt(|vt| vt.rows());
    let base_size = shell.terminal_font_size();
    assert!((base_size - 13.0).abs() < 1e-6);

    // Zoom in twice (Cmd+= and Cmd+Shift++): font grows 13 -> 15, cols/rows shrink, PTY resize queued.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "=".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "+".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            },
        ]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 15.0).abs() < 1e-6);
    assert!(shell.terminal().with_vt(|vt| vt.cols()) < base_cols);
    assert!(shell.terminal().with_vt(|vt| vt.rows()) < base_rows);
    let actions = shell.take_pty_actions();
    let resize_dims = actions.iter().rev().find_map(|a| match a {
        owo_mux::shell::PtyShellAction::ResizeSession { cols, rows, .. } => Some((*cols, *rows)),
        _ => None,
    });
    assert_eq!(
        resize_dims,
        Some((
            shell.terminal().with_vt(|vt| vt.cols()),
            shell.terminal().with_vt(|vt| vt.rows())
        )),
        "zoom must queue PtyShellAction::ResizeSession matching zoomed (cols, rows)"
    );
    let zoomed_metrics = shell.terminal_cell_metrics();
    let (xp, yp) = owo_mux::raster::terminal_pixel_dims_with_metrics(
        shell.terminal().with_vt(|vt| vt.cols()),
        shell.terminal().with_vt(|vt| vt.rows()),
        zoomed_metrics,
    );
    assert!(xp > 0 && yp > 0);
    assert!(
        zoomed_metrics.cell_width > 8.0 && zoomed_metrics.line_height > 21.0,
        "15pt metrics must exceed 13pt default metrics: {zoomed_metrics:?}"
    );

    // Zoom out once (Cmd+-): 15 -> 14.
    clock.advance_ms(100);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::KeyTap {
            key: "-".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 14.0).abs() < 1e-6);

    // Reset (Cmd+0): returns to 13.0 and exact base grid (cols, rows).
    clock.advance_ms(100);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::KeyTap {
            key: "0".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 13.0).abs() < 1e-6);
    assert_eq!(shell.terminal().with_vt(|vt| vt.cols()), base_cols);
    assert_eq!(shell.terminal().with_vt(|vt| vt.rows()), base_rows);
    Ok(())
}

#[test]
fn settings_ui_font_size_stepper_bounds_and_null_reset() -> TestResult {
    use owo_mux::shell::BoringShell;

    let mut shell = BoringShell::new();
    let clock = ManualClock::new(200);
    shell.sync_terminal_grid_for_viewport(1_440, 900);

    // 1. Settings UI `+` / `-` stepper must move mux.font_size cleanly by 1pt (not stick at 13.0).
    let settings = shell.settings_mut();
    assert!(settings.apply_click("settings_inc_mux.font_size", 200));
    assert!((settings.terminal_font_size() - 14.0).abs() < 1e-6);
    assert!(settings.apply_click("settings_dec_mux.font_size", 210));
    assert!((settings.terminal_font_size() - 13.0).abs() < 1e-6);

    // 2. Minimum/maximum schema bounds (8.0..=36.0) must reject out-of-range values.
    assert!(
        settings
            .set_value("mux.font_size", json!(4.0), 220)
            .is_err(),
        "mux.font_size below 8.0 must be rejected by schema bounds"
    );
    assert!(
        settings
            .set_value("mux.font_size", json!(99.0), 230)
            .is_err(),
        "mux.font_size above 36.0 must be rejected by schema bounds"
    );
    assert!(
        settings
            .set_value("mux.font_family", json!("  Menlo  "), 240)
            .is_ok()
    );
    assert_eq!(settings.terminal_font_family(), "Menlo");

    // 3. Explicit Value::Null in owod config.get map resets both keys cleanly to defaults.
    let mut cfg = Map::new();
    cfg.insert("mux.font_family".into(), Value::Null);
    cfg.insert("mux.font_size".into(), Value::Null);
    let _ = settings.sync_from_config_map(&cfg, Some(10));
    assert_eq!(settings.terminal_font_family(), "0xProto");
    assert!((settings.terminal_font_size() - 13.0).abs() < 1e-6);
    let _ = clock;
    Ok(())
}
