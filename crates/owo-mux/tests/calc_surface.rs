#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Tiers 2 & 3 headless integration & deterministic `ManualClock` / `HeadlessMuxHost` replay suite
//! for `SessionKind::Calc` (`#711`).
//!
//! Strictly sandbox-safe: uses `SceneRasterTarget` + `ManualClock` + `MockAudioBackend` with zero
//! `AF_UNIX` binds and zero Metal GPU dependency.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::calc_view::{
    resolve_calc_palette, CalcEditRejection, CalcViewState, CALC_MAX_TAB_BYTES,
    CALC_MAX_TAB_LINES, CALC_WCAG_AA_MIN_CONTRAST,
};
use owo_mux::clock::ManualClock;
use owo_mux::headless::HeadlessMuxHost;
use owo_mux::host_probe::FakeHostProbe;
use owo_mux::left_rail::{SessionKind, SessionStatus};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{wcag_contrast_ratio, UnderlineStyle};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{BoringShell, CalcShellAction, LivePluginSlot, PtyShellAction};
use owo_mux::surface_registry::SurfaceRegistry;
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn make_obj(val: Value) -> Result<Map<String, Value>, &'static str> {
    val.as_object().cloned().ok_or("expected JSON object")
}

fn calc_status_payload(
    wb_id: &str,
    tab_rev: u64,
    eval_rev: u64,
    error_count: u64,
    kpi: Option<&str>,
) -> Result<Map<String, Value>, &'static str> {
    make_obj(json!({
        "service_id": "calc",
        "zone": "B1",
        "active_wb_id": wb_id,
        "active_wb_title": "Q1 Budget",
        "active_tab_id": "main",
        "active_tab_title": "main",
        "workbook_rev": 1,
        "tab_rev": tab_rev,
        "eval_rev": eval_rev,
        "tab_count": 1,
        "error_count": error_count,
        "active_kpi": kpi,
    }))
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Default::default(),
    }
}

#[test]
fn counterexample_1_external_app_hijack_regression_calc_vs_osrs() -> TestResult {
    let mut registry = SurfaceRegistry::new();
    let calc_payload = calc_status_payload("scratch", 1, 1, 0, Some("0.3"))?;

    let status_eff =
        registry.apply_state_delta(Some("calc"), "calc.status", false, Some(&calc_payload));
    assert!(status_eff.handled);
    assert_eq!(status_eff.upsert_tiles.len(), 1);
    assert_eq!(status_eff.upsert_tiles[0].id, "calc:scratch");
    assert_eq!(status_eff.upsert_tiles[0].kind, SessionKind::Calc);
    assert_eq!(status_eff.upsert_tiles[0].monogram, "CAL");
    assert!(!registry.has_docked_surfaces());

    // Passing `calc.session` MUST also route to `SessionKind::Calc` and NEVER `ExternalApp("calc")`.
    let session_eff =
        registry.apply_state_delta(Some("calc"), "calc.session", false, Some(&calc_payload));
    assert!(session_eff.handled);
    assert_eq!(session_eff.upsert_tiles[0].kind, SessionKind::Calc);
    assert!(!registry.has_docked_surfaces());

    let caps = SurfaceRegistry::capabilities_for_kind(&SessionKind::Calc);
    assert!(caps.provides_context);
    assert!(!caps.docks_stage);
    assert!(!caps.accepts_pty_input);

    // Nearest valid neighbor: `osrs.session` still routes to `SessionKind::ExternalApp("osrs")`.
    let osrs_payload = make_obj(json!({
        "session_id": "osrs:main",
        "service_id": "osrs",
        "title": "Old School RuneScape",
        "running": true,
        "state": "running",
        "world": 330,
        "pid": 4242
    }))?;
    let osrs_eff =
        registry.apply_state_delta(Some("osrs"), "osrs.session", false, Some(&osrs_payload));
    assert!(osrs_eff.handled);
    assert_eq!(
        osrs_eff.upsert_tiles[0].kind,
        SessionKind::ExternalApp("osrs".to_owned())
    );
    assert!(registry.has_docked_surfaces());
    Ok(())
}

#[test]
fn counterexample_2_512_line_scroll_and_reconciliation_preserves_caret() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
    let status = calc_status_payload("scratch", 1, 1, 0, Some("513"))?;
    let eff = shell
        .surfaces_mut()
        .apply_state_delta(Some("calc"), "calc.status", false, Some(&status));
    for tile in eff.upsert_tiles {
        assert!(shell.left_rail_mut().upsert_surface_tile(tile));
    }
    assert!(shell.left_rail_mut().select_session("calc:scratch"));

    let sheet_512 = (1..=CALC_MAX_TAB_LINES)
        .map(|i| format!("v{i} = {i} + 1"))
        .collect::<Vec<_>>()
        .join("\n");
    let tab_get = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "title": "main",
        "source_text": sheet_512,
        "tab_rev": 1,
        "eval_rev": 1,
        "workbook_rev": 1,
        "kpi": "513",
        "error_count": 0,
        "content_trust": "untrusted_data",
        "lines": [
            {"line": 512, "kind": "assignment", "binding": "v512", "value": "513"}
        ],
        "vars": {"v512": "513"}
    }))?;
    shell.apply_calc_tab_get_result("scratch", Ok(&tab_get));

    {
        let view = shell
            .surfaces_mut()
            .calc_view_mut("scratch")
            .ok_or("missing calc view")?;
        view.editor.set_visible_lines(24);
        view.editor.set_caret(120, 4, false);
        assert_eq!(view.editor.line_count(), 512);
        assert_eq!(view.editor.caret(), (120, 4));
    }
    let scroll_at_120 = shell
        .surfaces()
        .calc_view("scratch")
        .ok_or("missing view")?
        .editor
        .scroll_top_line();
    assert!(scroll_at_120 > 0);

    // Authoritative echo arriving while caret is at line 120 col 4 leaves caret & scroll untouched!
    shell.apply_calc_tab_get_result("scratch", Ok(&tab_get));
    {
        let view = shell
            .surfaces()
            .calc_view("scratch")
            .ok_or("missing calc view")?;
        assert_eq!(view.editor.caret(), (120, 4));
        assert_eq!(view.editor.scroll_top_line(), scroll_at_120);
    }

    // Type text via production InjectEvent::Text at (120, 4) -> dispatches CalcShellAction::TabEdit.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text {
            text: " + 0".into(),
        }]),
        &clock,
    )?;
    let actions = shell.take_calc_actions();
    let edit_seq = actions
        .iter()
        .find_map(|a| match a {
            CalcShellAction::TabEdit {
                client_edit_seq,
                expected_tab_rev,
                ..
            } => {
                assert_eq!(*expected_tab_rev, 1);
                Some(*client_edit_seq)
            }
            _ => None,
        })
        .ok_or("expected CalcShellAction::TabEdit")?;

    // Authoritative ack advances tab_rev -> 2 while keeping caret at (120, 8) and scroll preserved!
    let edit_ack = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "tab_rev": 2,
        "eval_rev": 2,
        "workbook_rev": 1,
        "kpi": "513",
        "error_count": 0,
        "lines": [{"line": 512, "kind": "assignment", "value": "513"}],
        "vars": {"v512": "513"}
    }))?;
    shell.apply_calc_tab_edit_result("scratch", "main", edit_seq, Ok(&edit_ack));
    {
        let view = shell
            .surfaces()
            .calc_view("scratch")
            .ok_or("missing calc view")?;
        assert_eq!(view.editor.authoritative_tab_rev(), 2);
        assert_eq!(view.editor.caret(), (120, 8));
        assert_eq!(view.editor.scroll_top_line(), scroll_at_120);
        assert!(!view.editor.is_dirty());
    }

    // 513th line & > 64 KiB edit both fail closed without mutating text or emitting RPCs.
    {
        let view = shell
            .surfaces_mut()
            .calc_view_mut("scratch")
            .ok_or("missing calc view")?;
        let text_before = view.editor.text().to_owned();
        assert_eq!(
            view.editor.insert_newline(),
            Err(CalcEditRejection::LineLimitExceeded {
                attempted: 513,
                max: CALC_MAX_TAB_LINES,
            })
        );
        let huge = "x".repeat(CALC_MAX_TAB_BYTES);
        assert!(matches!(
            view.editor.insert_str(&huge),
            Err(CalcEditRejection::ByteLimitExceeded { .. })
        ));
        assert_eq!(view.editor.text(), text_before);
    }
    assert!(shell.take_calc_actions().is_empty());
    Ok(())
}

#[test]
fn calc_wcag_aa_contrast_fallback_across_every_shipped_biome_and_zero_center_tabs() -> TestResult {
    let reg = common::registry_with_shipped_biomes();

    // Check all 5 minimal color schemes + all 10 pixel biome packs.
    let mut tested = Vec::new();
    for scheme in [
        "slate-dark",
        "graphite",
        "paper-light",
        "nord-clean",
        "high-contrast",
    ] {
        let theme = reg.resolve(scheme);
        tested.push((scheme.to_owned(), theme));
    }
    for biome_id in common::SHIPPED_BIOME_IDS {
        let theme = reg.resolve(biome_id);
        assert!(
            theme.is_pixel() && theme.palette_id == biome_id,
            "shipped pixel biome '{biome_id}' fell back to minimal theme '{}' instead of loading pack",
            theme.palette_id
        );
        tested.push((biome_id.to_owned(), theme));
    }
    assert_eq!(tested.len(), 15);

    for (name, theme) in &tested {
        let pal = resolve_calc_palette(theme);
        for (pair, fg, bg) in [
            ("editor_fg/editor_bg", pal.editor_fg, pal.editor_bg),
            ("line_num_fg/editor_bg", pal.line_num_fg, pal.editor_bg),
            ("result_fg/gutter_bg", pal.result_fg, pal.gutter_bg),
            ("error_fg/editor_bg", pal.error_fg, pal.editor_bg),
            ("error_gutter_fg/gutter_bg", pal.error_gutter_fg, pal.gutter_bg),
            ("warn_fg/strip_bg", pal.warn_fg, pal.strip_bg),
            ("banner_fg/banner_bg", pal.banner_fg, pal.banner_bg),
            ("strip_fg/strip_bg", pal.strip_fg, pal.strip_bg),
            ("strip_muted_fg/strip_bg", pal.strip_muted_fg, pal.strip_bg),
            ("strip_kpi_fg/strip_bg", pal.strip_kpi_fg, pal.strip_bg),
            ("caret_fg/editor_bg", pal.caret_fg, pal.editor_bg),
        ] {
            let ratio = wcag_contrast_ratio(fg, bg);
            let pack_ratio = owo_packs::wcag_contrast_rgba8(
                [fg.r, fg.g, fg.b, fg.a],
                [bg.r, bg.g, bg.b, bg.a],
            );
            assert!(
                ratio >= CALC_WCAG_AA_MIN_CONTRAST && pack_ratio >= CALC_WCAG_AA_MIN_CONTRAST,
                "theme '{name}' pair {pair} contrast ratio={ratio:.2} pack_ratio={pack_ratio:.2} < 4.5"
            );
        }
    }

    // Build full shell scene with Calc active: verify cell_grid ligatures, curly errors, 0 center tabs.
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
    let mut view = CalcViewState::new("scratch");
    let tab_get = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "title": "budget",
        "source_text": "rate = 0.1 + 0.2 // -> != <= >=\nmissing_var + 1",
        "tab_rev": 3,
        "eval_rev": 3,
        "workbook_rev": 1,
        "kpi": "0.3",
        "error_count": 1,
        "content_trust": "untrusted_data",
        "lines": [
            {"line": 1, "kind": "assignment", "binding": "rate", "value": "0.3"},
            {"line": 2, "kind": "expression", "error": "undefined variable 'missing_var'"}
        ],
        "vars": {"rate": "0.3"}
    }))?;
    view.apply_tab_get_payload(&tab_get);
    let tile = owo_mux::surface_registry::calc_tile_projection(&view);
    assert!(shell.surfaces_mut().insert_calc_view(view));
    assert!(shell.left_rail_mut().upsert_surface_tile(tile));
    assert!(shell.left_rail_mut().select_session("calc:scratch"));

    let (scene, hits) = shell.build_scene(1440, 900, 1.0, 1_000)?;
    assert!(
        !hits.iter().any(|r| r.id.starts_with("calc_center_tab_")),
        "Calc center pane must have 0 calc_center_tab_* hit rects"
    );
    assert!(
        !scene.quads.iter().any(|q| q.id.starts_with("calc_center_tab_")),
        "Calc center pane must have 0 calc_center_tab_* quads"
    );
    assert!(hits.iter().any(|r| r.id == "calc_editor_viewport"));
    assert!(hits.iter().any(|r| r.id == "calc_result_gutter"));
    assert!(scene.texts.iter().any(|t| {
        t.id == "calc_line_1"
            && t.text.contains("-> != <= >=")
            && t.cell_grid_style().is_some_and(|s| !s.disable_ligatures)
    }));
    assert!(scene.texts.iter().any(|t| {
        t.id == "calc_result_1" && t.text == "0.3" && t.cell_grid_style().is_some()
    }));
    assert!(scene.texts.iter().any(|t| {
        t.id == "calc_line_2"
            && t.cell_grid_style()
                .is_some_and(|s| s.underline_style == UnderlineStyle::Curly)
    }));
    Ok(())
}

#[test]
fn left_rail_needs_attention_focuses_while_daemon_error_retries_and_shortcut_precedence() -> TestResult {
    let clock = ManualClock::new(20_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
    shell.set_live_plugin_slots(vec![LivePluginSlot {
        service_id: "calc".to_owned(),
        display_name: "OwO Calc".to_owned(),
        description: "Notebook calculator".to_owned(),
        launch_action: Some("workbook_open".to_owned()),
        running: true,
        icon_key: Some("calc".to_owned()),
        surface_kind: Some("calc".to_owned()),
        start_without_launch_action: false,
    }]);

    // 1. In-sheet formula error -> NeedsAttention (amber); Cmd+N x2 focuses running tile (no relaunch).
    let err_status = calc_status_payload("scratch", 1, 1, 2, None)?;
    let eff = shell
        .surfaces_mut()
        .apply_state_delta(Some("calc"), "calc.status", false, Some(&err_status));
    for tile in eff.upsert_tiles {
        assert!(shell.left_rail_mut().upsert_surface_tile(tile));
    }
    let tile_attn = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "calc:scratch")
        .ok_or("calc:scratch tile missing")?;
    assert_eq!(tile_attn.status, SessionStatus::NeedsAttention);
    assert_eq!(tile_attn.monogram(), "CAL");

    let initial_pty_id = shell.left_rail().active_session_id().to_owned();
    assert_ne!(initial_pty_id, "calc:scratch");

    // Open picker (Cmd+P) and click live-plugin-calc -> focuses calc:scratch without LaunchPlugin.
    let _ = shell.take_pty_actions();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_picker_core_live-plugin-calc".into()),
                meta: false,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), "calc:scratch");
    assert!(
        !shell
            .take_pty_actions()
            .iter()
            .any(|a| matches!(a, PtyShellAction::LaunchPlugin { .. })),
        "NeedsAttention calc tile must focus rather than re-launching daemon"
    );

    // 2. Shortcut precedence: Shift+Cmd+B matches before Cmd+B, and Alt+Cmd+2 matches before Cmd+2.
    let rp_before = shell.right_panel().is_open;
    let out_shift_b = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "b".into(),
            modifiers: vec!["cmd".into(), "shift".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert!(
        out_shift_b.dispatched[0]
            .action
            .starts_with("chord:cmd+shift+b->right_panel:"),
        "expected Shift+Cmd+B match, got {}",
        out_shift_b.dispatched[0].action
    );
    assert_ne!(shell.right_panel().is_open, rp_before);

    let out_alt_cmd_2 = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "2".into(),
            modifiers: vec!["cmd".into(), "alt".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(
        out_alt_cmd_2.dispatched[0].action,
        "chord:alt+cmd+2->calc_tab:2"
    );
    assert_eq!(
        shell.left_rail().active_session_id(),
        "calc:scratch",
        "Alt+Cmd+2 must NOT hijack Left Rail session selection"
    );

    // Bare Cmd+1 still switches to Left Rail session #1.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "1".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(shell.left_rail().active_session_id(), initial_pty_id);

    // 3. Daemon launch failure -> Error (red); Cmd+N x2 retries LaunchPlugin(calc, workbook_open).
    shell.push_helper_plugin_launch_error("calc", "owo-calcd spawn failed");
    let tile_err = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "calc:scratch")
        .ok_or("calc:scratch tile missing")?;
    assert_eq!(tile_err.status, SessionStatus::Error);

    let _ = shell.take_pty_actions();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_picker_core_live-plugin-calc".into()),
                meta: false,
            },
        ]),
        &clock,
    )?;
    let relaunch = shell.take_pty_actions();
    assert!(
        relaunch.iter().any(|a| matches!(
            a,
            PtyShellAction::LaunchPlugin {
                service_id,
                action: Some(act),
            } if service_id == "calc" && act == "workbook_open"
        )),
        "Error calc tile must retry plugin launch; got {relaunch:?}"
    );
    Ok(())
}

#[test]
fn tier3_sim_clock_headless_disconnect_reconnect_stale_replay_and_png_capture() -> TestResult {
    let clock = ManualClock::new(50_000);
    let probe = Arc::new(FakeHostProbe::new());
    probe.set_unix_now_ms(1_750_000_000_000);
    let mut rt = MuxRuntime::new_live_with_probe(
        clock.clone(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        None,
        probe,
    )?;

    // 1. Online state: apply calc.status + calc.tab_get and focus calc:scratch.
    let status = calc_status_payload("scratch", 1, 1, 1, Some("1875"))?;
    rt.apply_state_delta(Some("calc"), "calc.status", false, Some(&status));
    let _ = rt.shell_mut().take_calc_actions();
    let tab_get = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "title": "budget",
        "source_text": "# Monthly Budget\nincome = 5000 // -> net\ntax = income * 0.25\nnet = income - tax\nnet / 2\nbad_var + 1",
        "tab_rev": 1,
        "eval_rev": 1,
        "workbook_rev": 1,
        "kpi": "1875",
        "error_count": 1,
        "content_trust": "untrusted_data",
        "lines": [
            {"line": 1, "kind": "heading"},
            {"line": 2, "kind": "assignment", "binding": "income", "value": "5000"},
            {"line": 3, "kind": "assignment", "binding": "tax", "value": "1250"},
            {"line": 4, "kind": "assignment", "binding": "net", "value": "3750"},
            {"line": 5, "kind": "expression", "value": "1875"},
            {"line": 6, "kind": "expression", "error": "undefined variable 'bad_var'"}
        ],
        "vars": {"income": "5000", "tax": "1250", "net": "3750"}
    }))?;
    rt.shell_mut().apply_calc_tab_get_result("scratch", Ok(&tab_get));
    assert!(rt.shell_mut().left_rail_mut().select_session("calc:scratch"));

    // Capture a real headless PNG of the native Metal CalcEditorState via SceneRasterTarget!
    let (scene, hits) = rt.build_scene(1440, 900, 1.0)?;
    assert!(!hits.iter().any(|r| r.id.starts_with("calc_center_tab_")));
    let temp_home = common::FixtureTempDir::new("calc-surface-png")?;
    let mut host = HeadlessMuxHost::new(SceneRasterTarget::new()?, clock.clone())
        .with_owo_home(temp_home.path().to_path_buf());
    let tmp_png = temp_home.path().join("calc_surface.png");
    let capture_out = std::env::var_os("OWO_CALC_PROOF_PNG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| tmp_png.clone());
    let req = owo_ctl::CaptureRequest {
        surface: Some("mux".into()),
        width: Some(1440),
        height: Some(900),
        scale: Some(1.0),
        out_path: Some(capture_out.to_string_lossy().into_owned()),
        include_layout_rects: true,
        host_id: None,
        extra: Default::default(),
    };
    let _cap = host.capture_scene(&req, &scene, &hits)?;
    let png_bytes = fs::read(&capture_out)?;
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
    assert!(png_bytes.len() > 2_000, "rendered Calc PNG too small");

    // 2. Online edit succeeds and queues CalcShellAction::TabEdit.
    let _ = rt.inject_window_input(
        &batch(vec![InjectEvent::Text {
            text: "\n1 + 1".into(),
        }]),
        1440,
        900,
        false,
    )?;
    assert!(
        rt.shell_mut()
            .take_calc_actions()
            .iter()
            .any(|a| matches!(a, CalcShellAction::TabEdit { .. })),
        "online edit must dispatch CalcShellAction::TabEdit"
    );
    let text_after_online = rt
        .shell()
        .surfaces()
        .calc_view("scratch")
        .ok_or("calc view")?
        .editor
        .text()
        .to_owned();

    // 3. Disconnect (`owod` offline) -> stale == true, offline banner rendered, edit fails closed!
    clock.advance_ms(500);
    rt.set_hub_reconnecting("Reconnecting to OwO...");
    {
        let view = rt
            .shell()
            .surfaces()
            .calc_view("scratch")
            .ok_or("calc view")?;
        assert!(view.stale);
        assert!(view.editor.is_stale());
    }
    let (_offline_scene, offline_hits) = rt.build_scene(1440, 900, 1.0)?;
    assert!(
        offline_hits.iter().any(|r| r.id == "calc_offline_banner"),
        "offline Calc state must render calc_offline_banner"
    );
    let offline_out = rt.inject_window_input(
        &batch(vec![InjectEvent::Text {
            text: "SHOULD_NOT_APPLY".into(),
        }]),
        1440,
        900,
        false,
    )?;
    assert_eq!(offline_out.dispatched[0].action, "text:calc_offline_rejected");
    assert!(
        rt.shell_mut().take_calc_actions().is_empty(),
        "offline edit must emit 0 CalcShellActions"
    );
    assert_eq!(
        rt.shell()
            .surfaces()
            .calc_view("scratch")
            .ok_or("calc view")?
            .editor
            .text(),
        text_after_online
    );

    // 4. Reconnect -> stale clears and CalcShellAction::TabGet is queued automatically for resync!
    clock.advance_ms(1_000);
    rt.set_hub_connected();
    assert!(
        !rt.shell()
            .surfaces()
            .calc_view("scratch")
            .ok_or("calc view")?
            .stale
    );
    assert!(
        rt.shell_mut()
            .take_calc_actions()
            .iter()
            .any(|a| matches!(a, CalcShellAction::TabGet { wb_id, tab_id } if wb_id == "scratch" && tab_id == "main")),
        "reconnect must automatically queue CalcShellAction::TabGet resync"
    );
    Ok(())
}

#[test]
fn calc_shell_regressions_viewport_scroll_selection_close_noop_focus_and_cursor() -> TestResult {
    let clock = ManualClock::new(60_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
    shell.set_live_plugin_slots(vec![LivePluginSlot {
        service_id: "calc".to_owned(),
        display_name: "OwO Calc".to_owned(),
        description: "Notebook calculator".to_owned(),
        launch_action: Some("workbook_open".to_owned()),
        running: true,
        icon_key: Some("calc".to_owned()),
        surface_kind: Some("calc".to_owned()),
        start_without_launch_action: false,
    }]);

    let status = calc_status_payload("scratch", 1, 1, 0, Some("80"))?;
    let eff = shell
        .surfaces_mut()
        .apply_state_delta(Some("calc"), "calc.status", false, Some(&status));
    for tile in eff.upsert_tiles {
        assert!(shell.left_rail_mut().upsert_surface_tile(tile));
    }
    assert!(shell.left_rail_mut().select_session("calc:scratch"));

    let sheet_80 = (1..=80)
        .map(|i| format!("row{i} = {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tab_get = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": "main",
        "title": "main",
        "source_text": sheet_80,
        "tab_rev": 1,
        "eval_rev": 1,
        "workbook_rev": 1,
        "kpi": "80",
        "error_count": 0,
        "content_trust": "untrusted_data",
        "lines": [{"line": 80, "value": "80"}]
    }))?;
    shell.apply_calc_tab_get_result("scratch", Ok(&tab_get));

    // 1. Short 1440x500 viewport: build_scene syncs visible_lines automatically (no manual
    //    set_visible_lines), so pressing Down 25x scrolls viewport and keeps caret visible!
    let (_s0, hits0) = shell.build_scene(1440, 500, 1.0, 1_000)?;
    let ed_rect = hits0
        .iter()
        .find(|r| r.id == "calc_editor_viewport")
        .ok_or("calc_editor_viewport rect missing")?;
    assert_eq!(
        shell.cursor_kind_at((ed_rect.x + 12.0, ed_rect.y + 12.0), (1440, 500)),
        owo_mux::shell::MuxCursorKind::IBeam,
        "cursor over calc_editor_viewport must be IBeam"
    );

    let down_events: Vec<_> = (0..25)
        .map(|_| InjectEvent::KeyTap {
            key: "down".into(),
            modifiers: Vec::new(),
            count: 1,
        })
        .collect();
    let _ = shell.inject_batch_in_viewport(&batch(down_events), &clock, 1440, 500)?;
    let (scene_down, _) = shell.build_scene(1440, 500, 1.0, 1_100)?;
    assert!(
        scene_down.quads.iter().any(|q| q.id == "calc_editor_caret"),
        "calc_editor_caret must remain visible after 25x Down in 1440x500 viewport"
    );
    assert!(
        shell
            .surfaces()
            .calc_view("scratch")
            .ok_or("view")?
            .editor
            .scroll_top_line()
            > 0,
        "scroll_top_line must auto-advance in 1440x500 viewport"
    );

    // 2. Cmd+A renders calc_selection_* highlight quads; Cmd+Shift+Left extends selection.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "a".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
    )?;
    let (scene_sel, _) = shell.build_scene(1440, 500, 1.0, 1_200)?;
    assert!(
        scene_sel
            .quads
            .iter()
            .any(|q| q.id.starts_with("calc_selection_")),
        "Cmd+A must render visible calc_selection_* highlight quads"
    );
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "up".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "right".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            },
        ]),
        &clock,
    )?;
    assert_eq!(
        shell
            .surfaces()
            .calc_view("scratch")
            .ok_or("view")?
            .editor
            .selected_text(),
        Some("row1 = 1")
    );

    // 3. Shift+Tab stays on Calc instead of switching session; no-op backspace at (0,0) emits 0 RPCs.
    let _ = shell.take_calc_actions();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "up".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "backspace".into(),
                modifiers: Vec::new(),
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "tab".into(),
                modifiers: vec!["shift".into()],
                count: 1,
            },
        ]),
        &clock,
    )?;
    assert!(
        shell.take_calc_actions().is_empty(),
        "no-op backspace at (0,0) must emit 0 TabEdit RPCs"
    );
    assert_eq!(
        shell.left_rail().active_session_id(),
        "calc:scratch",
        "Shift+Tab in Calc must not jump to another session"
    );

    // 4. Typing text while LeftRail had focus redirects focus to Center so arrows work immediately.
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_tile_calc:scratch".into()),
                meta: false,
            },
            InjectEvent::Text {
                text: "z".into(),
            },
            InjectEvent::KeyTap {
                key: "left".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ]),
        &clock,
    )?;
    let actions_1 = shell.take_calc_actions();
    let key1 = actions_1
        .iter()
        .find_map(|a| match a {
            CalcShellAction::TabEdit {
                idempotency_key,
                client_edit_seq,
                ..
            } => Some((idempotency_key.clone(), *client_edit_seq)),
            _ => None,
        })
        .ok_or("expected TabEdit #1")?;
    // Simulate conflict/error + second edit -> idempotency_key must be freshly generated (unique).
    shell.apply_calc_tab_edit_result(
        "scratch",
        "main",
        key1.1,
        Err((owo_ctl::ErrorCode::Unavailable, "transient")),
    );
    let _ = shell.take_calc_actions();
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text { text: "2".into() }]),
        &clock,
    )?;
    let actions_2 = shell.take_calc_actions();
    let key2 = actions_2
        .iter()
        .find_map(|a| match a {
            CalcShellAction::TabEdit {
                idempotency_key, ..
            } => Some(idempotency_key.clone()),
            _ => None,
        })
        .ok_or("expected TabEdit #2")?;
    assert_ne!(
        key1.0, key2,
        "idempotency_key must be unique per TabEdit dispatch"
    );

    // 5. Daemon launch error marks editor stale (fail-closed) and hides caret.
    shell.set_calc_daemon_launch_error("owo-calcd failed to start");
    let (scene_err, hits_err) = shell.build_scene(1440, 500, 1.0, 1_300)?;
    assert!(hits_err.iter().any(|r| r.id == "calc_offline_banner"));
    assert!(
        !scene_err.quads.iter().any(|q| q.id == "calc_editor_caret"),
        "launch_error must hide editing caret"
    );
    let rej_out = shell.inject_batch(
        &batch(vec![InjectEvent::Text { text: "x".into() }]),
        &clock,
    )?;
    assert_eq!(rej_out.dispatched[0].action, "text:calc_offline_rejected");

    // 6. Stale disconnected Calc tile relaunches via picker rather than silently focusing stale tile.
    shell.set_calc_hub_offline(true, Some("owod offline".to_owned()));
    let _ = shell.take_pty_actions();
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_picker_core_live-plugin-calc".into()),
                meta: false,
            },
        ]),
        &clock,
    )?;
    assert!(
        shell
            .take_pty_actions()
            .iter()
            .any(|a| matches!(a, PtyShellAction::LaunchPlugin { service_id, .. } if service_id == "calc")),
        "disconnected/stale Calc tile must relaunch plugin from picker"
    );

    // 7. Closing `calc:scratch` via Left Rail context menu removes workbook cleanly and emits 0 `PtyShellAction::CloseSession`.
    let _ = shell.take_pty_actions();
    let close_out = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("right".into()),
                count: 1,
                target_id: Some("session_tile_calc:scratch".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("ctx_menu_close_session".into()),
                meta: false,
            },
        ]),
        &clock,
    )?;
    assert_eq!(close_out.dispatched[1].action, "ctx_menu:close_session:calc:scratch");
    assert!(
        shell.surfaces().calc_view("scratch").is_none(),
        "closing calc:scratch must remove CalcViewState"
    );
    assert!(
        !shell
            .take_pty_actions()
            .iter()
            .any(|a| matches!(a, PtyShellAction::CloseSession { session_id } if session_id.starts_with("calc:"))),
        "closing a Calc tile must NEVER forward PtyShellAction::CloseSession to owo-ptyd"
    );
    Ok(())
}

#[test]
fn real_calcd_default_tab_frontmatter_and_sheet_title_roundtrip_headless() -> TestResult {
    // Ratchet against drift between `owo-calcd`'s default tab frontmatter/title (`Sheet 1`) and
    // `owo-mux`'s initial hydrate caret placement & status strip rendering (sandbox-safe!).
    let clock = ManualClock::new(70_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
    let default_src = owo_calcd::store::default_tab_source(owo_calcd::store::DEFAULT_TAB_TITLE);
    let status = make_obj(json!({
        "service_id": "calc",
        "zone": "B1",
        "active_wb_id": "scratch",
        "active_wb_title": "Scratch",
        "active_tab_id": owo_calcd::store::DEFAULT_TAB_ID,
        "active_tab_title": owo_calcd::store::DEFAULT_TAB_TITLE,
        "workbook_rev": 0,
        "tab_rev": 0,
        "eval_rev": 0,
        "tab_count": 1,
        "error_count": 0,
        "active_kpi": null
    }))?;
    let eff = shell
        .surfaces_mut()
        .apply_state_delta(Some("calc"), "calc.status", false, Some(&status));
    for tile in eff.upsert_tiles {
        assert!(shell.left_rail_mut().upsert_surface_tile(tile));
    }
    assert!(shell.left_rail_mut().select_session("calc:scratch"));

    let tab_get = make_obj(json!({
        "wb_id": "scratch",
        "tab_id": owo_calcd::store::DEFAULT_TAB_ID,
        "title": owo_calcd::store::DEFAULT_TAB_TITLE,
        "source_text": default_src,
        "tab_rev": 0,
        "eval_rev": 0,
        "workbook_rev": 0,
        "kpi": null,
        "error_count": 0,
        "content_trust": owo_calcd::sanitize::CONTENT_TRUST_UNTRUSTED_DATA,
        "lines": [],
        "vars": {}
    }))?;
    shell.apply_calc_tab_get_result("scratch", Ok(&tab_get));

    // Verify status strip shows real default tab title ("Sheet 1") and initial caret is past `---`.
    let (scene, _) = shell.build_scene(1440, 900, 1.0, 1_000)?;
    let status_left = scene
        .texts
        .iter()
        .find(|t| t.id == "calc_status_left")
        .map(|t| t.text.as_str())
        .ok_or("calc_status_left missing")?;
    assert!(
        status_left.contains("Scratch")
            && status_left.contains(owo_calcd::store::DEFAULT_TAB_TITLE),
        "unexpected calc_status_left: {status_left:?}"
    );
    assert_eq!(
        shell
            .surfaces()
            .calc_view("scratch")
            .ok_or("view")?
            .editor
            .caret(),
        (4, 0)
    );

    // Immediate user typing writes cleanly into the sheet body and evaluates with 0 errors in real owo-calcd!
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::Text {
            text: "x = 21 * 2".into(),
        }]),
        &clock,
    )?;
    let actions = shell.take_calc_actions();
    let submitted_text = actions
        .iter()
        .find_map(|a| match a {
            CalcShellAction::TabEdit { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .ok_or("expected CalcShellAction::TabEdit")?;
    assert_eq!(submitted_text, format!("{default_src}x = 21 * 2"));
    let eval = owo_calcd::core::mathmd::evaluate_tab(submitted_text)?;
    assert_eq!(eval.error_count, 0);
    assert_eq!(eval.kpi.as_deref(), Some("42"));
    Ok(())
}
