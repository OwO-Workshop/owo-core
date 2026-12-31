//! TDD regression suite for OwO-Workshop/owo-core-v2#155:
//! Variant #16 visual polish & micro-details (biome props/lamps, drag ghost/rail,
//! buddy markers, ticket modal wrap/copy/updated footer, FPS overlay radius,
//! click-bounce container IDs, and unified 300ms double-tap chord window).

mod common;

use std::collections::HashSet;
use std::error::Error;
use std::path::PathBuf;

use owo_ctl::{Clock, InjectBatchParams, InjectEvent};
use owo_mux::atlas_cache::{buddy_badge_rgba, BuddyBadge};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::biome_art::{
    append_biome_frame_texture, append_habitat_room_scene, append_primary_frame_ornaments,
    habitat_prop_sprites, PrimaryFrameRects,
};
use owo_mux::clock::ManualClock;
use owo_mux::fps_overlay::{append_fps_overlay_with_usage, FpsHistory};
use owo_mux::headless::DOUBLE_TAP_WINDOW_MS;
use owo_mux::live_data::{IssuesRefresh, LiveDataUpdate};
use owo_mux::palette::PaletteRegistry;
use owo_mux::px_icon::{status_pip_sprite, StatusPipKind};
use owo_mux::render_target::{ColorRgba, MetalOffscreenTarget, Rect, RenderScene, Z_PANEL};
use owo_mux::right_panel::{
    format_tickets_updated_label, RightPanelState, RightPanelTab, TicketEntry,
};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{BoringShell, ARROW_DOUBLE_TAP_WINDOW_MS};
use owo_mux::ChromeStyle;
use serde_json::Map;

type TestResult = Result<(), Box<dyn Error>>;

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

#[test]
fn sakura_shoji_lattice_steps_by_20px_both_axes() -> TestResult {
    let reg = common::registry_with_shipped_biomes();
    let mut scene = RenderScene::new(
        400,
        300,
        1.0,
        ColorRgba::rgb(0x17, 0x0d, 0x12),
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    append_biome_frame_texture(
        &mut scene,
        reg.biome_art("sakura-shrine"),
        Rect::new(10.0, 10.0, 200.0, 160.0),
        Z_PANEL,
    );

    let mut ys: Vec<f64> = scene
        .quads
        .iter()
        .filter(|q| q.id.starts_with("ftex_sakura_h_"))
        .map(|q| q.y)
        .collect();
    let mut xs: Vec<f64> = scene
        .quads
        .iter()
        .filter(|q| q.id.starts_with("ftex_sakura_v_"))
        .map(|q| q.x)
        .collect();
    ys.sort_by(f64::total_cmp);
    xs.sort_by(f64::total_cmp);

    assert!(
        ys.len() >= 6,
        "expected >=6 horizontal shoji ribs, got {}",
        ys.len()
    );
    assert!(
        xs.len() >= 8,
        "expected >=8 vertical shoji ribs, got {}",
        xs.len()
    );
    for pair in ys.windows(2) {
        assert!(
            ((pair[1] - pair[0]) - 20.0).abs() < 0.01,
            "sakura horizontal shoji step must be 20.0px, got {}",
            pair[1] - pair[0]
        );
    }
    for pair in xs.windows(2) {
        assert!(
            ((pair[1] - pair[0]) - 20.0).abs() < 0.01,
            "sakura vertical shoji step must be 20.0px, got {}",
            pair[1] - pair[0]
        );
    }
    Ok(())
}

#[test]
fn all_10_biomes_animate_both_habitat_props_and_secondary_frame_ornaments_respect_reduce_motion(
) -> TestResult {
    let reg = common::registry_with_shipped_biomes();
    assert_eq!(common::SHIPPED_BIOME_IDS.len(), 10);
    for biome_id in common::SHIPPED_BIOME_IDS {
        let art = reg.biome_art(biome_id);
        let (left_a, right_a) = habitat_prop_sprites(art, false)
            .ok_or_else(|| format!("missing alt=false habitat props for {biome_id}"))?;
        let (left_b, right_b) = habitat_prop_sprites(art, true)
            .ok_or_else(|| format!("missing alt=true habitat props for {biome_id}"))?;
        assert_ne!(
            left_a, left_b,
            "biome '{biome_id}' left habitat prop must vary on alt frame"
        );
        assert_ne!(
            right_a, right_b,
            "biome '{biome_id}' right habitat prop must vary on alt frame"
        );

        let rect = Rect::new(0.0, 0.0, 268.0, 92.0);
        let mut s_rm0 = RenderScene::new(
            300,
            120,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        let mut s_rm1 = RenderScene::new(
            300,
            120,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_habitat_room_scene(&mut s_rm0, art, rect, 0, true);
        append_habitat_room_scene(&mut s_rm1, art, rect, 1_500, true);
        assert_eq!(
            s_rm0.sprites, s_rm1.sprites,
            "reduce_motion must freeze habitat props for biome '{biome_id}'"
        );
    }

    // Secondary frame ornaments (deep-ocean kelp/coral, enchanted-forest roots) animate and respect reduce_motion.
    let rects = PrimaryFrameRects::new(
        Rect::new(0.0, 0.0, 1440.0, 44.0),
        Rect::new(0.0, 50.0, 288.0, 840.0),
        Rect::new(294.0, 50.0, 820.0, 840.0),
        Some(Rect::new(1120.0, 50.0, 316.0, 840.0)),
    );
    for biome_id in ["deep-ocean", "enchanted-forest"] {
        let art = reg.biome_art(biome_id);
        let mut anim_a = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        let mut anim_b = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_primary_frame_ornaments(&mut anim_a, art, rects, 0, false);
        append_primary_frame_ornaments(&mut anim_b, art, rects, 1_200, false);
        assert!(
            anim_a.sprites != anim_b.sprites || anim_a.glows != anim_b.glows,
            "biome '{biome_id}' secondary frame ornaments must animate when reduce_motion=false"
        );

        let mut rm_a = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        let mut rm_b = RenderScene::new(
            1440,
            900,
            1.0,
            ColorRgba::rgb(0, 0, 0),
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        append_primary_frame_ornaments(&mut rm_a, art, rects, 0, true);
        append_primary_frame_ornaments(&mut rm_b, art, rects, 1_200, true);
        assert_eq!(rm_a.sprites, rm_b.sprites);
        assert_eq!(rm_a.glows, rm_b.glows);
    }
    Ok(())
}

#[test]
fn all_10_biomes_have_distinct_non_fallback_status_pip_silhouettes() -> TestResult {
    let fg = ColorRgba::rgb(0x4a, 0xde, 0x80);
    let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
    let fallback_ok = status_pip_sprite("fb", "boring", StatusPipKind::Ok, rect, fg, Z_PANEL);

    let biomes = [
        "ancient-temple",
        "space",
        "christmas",
        "cozy-studio",
        "deep-ocean",
        "sakura-shrine",
        "cyber-arcade",
        "enchanted-forest",
        "fourth-of-july",
        "halloween",
    ];
    let mut ok_silhouettes = HashSet::new();
    for biome in biomes {
        let ok_spr = status_pip_sprite("pip", biome, StatusPipKind::Ok, rect, fg, Z_PANEL);
        assert_ne!(
            ok_spr.rgba_pixels, fallback_ok.rgba_pixels,
            "biome '{biome}' must not use generic square fallback status pip"
        );
        ok_silhouettes.insert(ok_spr.rgba_pixels.as_ref().clone());

        let mut state_buffers = HashSet::new();
        for kind in StatusPipKind::SEMANTIC_SIX {
            let spr = status_pip_sprite("pip", biome, kind, rect, fg, Z_PANEL);
            assert!(
                spr.rgba_pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0),
                "empty pip for biome '{biome}' / {kind:?}"
            );
            state_buffers.insert(spr.rgba_pixels.as_ref().clone());
        }
        assert_eq!(
            state_buffers.len(),
            6,
            "biome '{biome}' must produce 6 distinct semantic lamp states"
        );
    }
    assert_eq!(
        ok_silhouettes.len(),
        10,
        "all 10 biomes must have unique 8x8 status pip silhouettes"
    );
    Ok(())
}

#[test]
fn all_six_buddy_badge_markers_render_distinct_non_empty_buffers() -> TestResult {
    assert!(buddy_badge_rgba(BuddyBadge::None).is_none());

    let markers = [
        BuddyBadge::AlertBang,
        BuddyBadge::AlarmQuestion,
        BuddyBadge::SleepZz,
        BuddyBadge::ThinkingDots,
        BuddyBadge::OkCheck,
        BuddyBadge::Star,
    ];
    let mut unique = HashSet::new();
    for badge in markers {
        let pixels = buddy_badge_rgba(badge).ok_or("missing pixel buffer for BuddyBadge")?;
        assert_eq!(pixels.len(), 12 * 12 * 4);
        assert!(
            pixels.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
            "badge {badge:?} must contain visible pixels"
        );
        unique.insert(pixels.as_ref().clone());
    }
    assert_eq!(
        unique.len(),
        6,
        "all 6 markers must render distinct sprites"
    );
    Ok(())
}

#[test]
fn active_session_drag_renders_4px_cyan_drop_line_and_68x68_ghost_until_pointer_up() -> TestResult {
    let mut shell = BoringShell::default();
    let clock = ManualClock::new(1_000);
    let (_, initial_hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;

    let mux_rect = initial_hits
        .iter()
        .find(|r| r.id == "session_tile_mux-dev")
        .ok_or("session_tile_mux-dev missing")?
        .clone();
    let hw_rect = initial_hits
        .iter()
        .find(|r| r.id == "session_tile_hw-lab")
        .ok_or("session_tile_hw-lab missing")?
        .clone();

    let pt1 = (hw_rect.x + 60.0, hw_rect.y + hw_rect.height * 0.80);
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::PointerDown {
                x: mux_rect.x + 60.0,
                y: mux_rect.y + 30.0,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerMove { x: pt1.0, y: pt1.1 },
        ]),
        &clock,
    )?;

    let (drag_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let drop_line = drag_scene
        .quads
        .iter()
        .find(|q| q.id == "session_drop_line")
        .ok_or("session_drop_line missing during active drag")?;
    assert!(
        (drop_line.height - 4.0).abs() < f64::EPSILON,
        "session_drop_line height must be 4.0, got {}",
        drop_line.height
    );
    assert_eq!(
        drop_line.color,
        ColorRgba::rgb(0x38, 0xbd, 0xf8),
        "session_drop_line must use #38bdf8 cyan"
    );

    let ghost1 = drag_scene
        .quads
        .iter()
        .find(|q| q.id == "session_drag_ghost")
        .ok_or("session_drag_ghost missing during active drag")?;
    assert!((ghost1.width - 68.0).abs() < f64::EPSILON);
    assert!((ghost1.height - 68.0).abs() < f64::EPSILON);
    let gx1 = ghost1.x;
    let gy1 = ghost1.y;

    // Move pointer -> ghost follows pointer motion.
    let pt2 = (pt1.0 + 48.0, pt1.1 + 36.0);
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerMove { x: pt2.0, y: pt2.1 }]),
        &clock,
    )?;
    let (drag_scene2, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let ghost2 = drag_scene2
        .quads
        .iter()
        .find(|q| q.id == "session_drag_ghost")
        .ok_or("session_drag_ghost missing after motion")?;
    assert!(
        (ghost2.x - gx1).abs() > 10.0 && (ghost2.y - gy1).abs() > 10.0,
        "drag ghost must follow pointer motion"
    );

    // PointerUp -> ghost disappears cleanly.
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerUp {
            x: pt2.0,
            y: pt2.1,
            button: Some("left".into()),
        }]),
        &clock,
    )?;
    let (after_scene, _) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert!(
        !after_scene
            .quads
            .iter()
            .any(|q| q.id == "session_drag_ghost"),
        "session_drag_ghost must disappear on PointerUp"
    );
    Ok(())
}

#[test]
fn ticket_modal_wraps_more_than_5_lines_exposes_copy_url_and_queues_clipboard() -> TestResult {
    let mut shell = BoringShell::default();
    let long_body = "Line one details the GPUI layout invariants and modal framing rules. \
                     Line two covers the 6-state semantic status lamps across all ten pixel biomes. \
                     Line three describes drag-reorder ghost geometry and cyan insertion rails. \
                     Line four checks all six buddy badge marker sprites and rim highlights. \
                     Line five verifies keyboard chord window alignment and container click bounce. \
                     Line six ensures long GitHub issue descriptions are never prematurely truncated at five lines. \
                     Line seven confirms clean clamping inside available modal viewport height.";
    let issue_url = "https://github.com/OwO-Workshop/owo-core-v2/issues/155";
    shell.right_panel_mut().tickets = vec![TicketEntry {
        id: "#155".into(),
        title: "Variant #16 visual polish & micro-details".into(),
        status: "in-progress".into(),
        repo: "OwO-Workshop/owo-core-v2".into(),
        body: long_body.into(),
        labels: vec!["phase:3".into()],
        url: Some(issue_url.into()),
        ..TicketEntry::default()
    }];
    shell.right_panel_mut().tickets_updated_unix_ms = Some(1_000_000);
    shell.right_panel_mut().now_unix_ms_override = Some(1_012_000);
    shell.right_panel_mut().open_ticket(0);

    let clock = ManualClock::new(2_000);
    let (scene, hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;

    let body_line_count = scene
        .texts
        .iter()
        .filter(|t| t.id.starts_with("ticket_modal_body_"))
        .count();
    assert!(
        body_line_count > 5,
        "Ticket Modal must render >5 wrapped body lines when viewport permits, got {body_line_count}"
    );
    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.id == "ticket_modal_updated_txt" && t.text == "Updated 12s ago"),
        "Ticket Modal footer must show live relative update age when updated timestamp is present"
    );

    let copy_rect = hits
        .iter()
        .find(|r| r.id == "ticket_modal_copy_url")
        .ok_or("ticket_modal_copy_url hit rect missing")?
        .clone();
    assert!(hits.iter().any(|r| r.id == "ticket_modal_open_github"));

    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: copy_rect.x + copy_rect.width * 0.5,
            y: copy_rect.y + copy_rect.height * 0.5,
            button: Some("left".into()),
            count: 1,
            target_id: None,
                meta: false,
        }]),
        &clock,
    )?;
    assert_eq!(
        shell.take_pending_clipboard_copy().as_deref(),
        Some(issue_url),
        "clicking ticket_modal_copy_url must queue the issue URL for clipboard write"
    );
    assert!(shell.take_pending_clipboard_copy().is_none());
    Ok(())
}

#[test]
fn right_panel_tickets_tab_shows_live_updated_timestamp_footer_and_fallback() -> TestResult {
    assert_eq!(
        format_tickets_updated_label(None, 10_000),
        "Not yet updated"
    );
    assert_eq!(
        format_tickets_updated_label(Some(10_000), 12_500),
        "Updated just now"
    );
    assert_eq!(
        format_tickets_updated_label(Some(10_000), 18_000),
        "Updated 8s ago"
    );
    assert_eq!(
        format_tickets_updated_label(Some(10_000), 130_000),
        "Updated 2m ago"
    );

    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");
    let bounds = Rect::new(1120.0, 50.0, 316.0, 820.0);

    // 1. Never polled -> clean fallback label visible at bottom of Tickets tab.
    let mut panel = RightPanelState::empty_live();
    panel.is_open = true;
    panel.active_tab = RightPanelTab::Tickets;
    let mut scene_empty =
        RenderScene::new(1440, 900, 1.0, theme.tokens.bg, &theme.skin, theme.chrome_style);
    let mut hits = Vec::new();
    panel.append_right_panel_scene(
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        &theme,
        &mut scene_empty,
        &mut hits,
    );
    assert!(
        scene_empty
            .texts
            .iter()
            .any(|t| t.id == "right_tickets_updated_txt" && t.text == "Not yet updated"),
        "Tickets tab footer must display fallback when never polled"
    );

    // 2. Populated + polled timestamp via live bridge update -> live relative age rendered at bottom.
    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::default(),
    )?;
    rt.shell_mut().right_panel_mut().is_open = true;
    rt.shell_mut().right_panel_mut().active_tab = RightPanelTab::Tickets;
    rt.apply_live_data_update(LiveDataUpdate::GithubIssues {
        cwd: PathBuf::from("."),
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#155".into(),
                title: "Polish".into(),
                status: "open".into(),
                repo: "OwO-Workshop/owo-core-v2".into(),
                body: "Body".into(),
                labels: Vec::new(),
                url: None,
                ..TicketEntry::default()
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 5_000_000,
    });
    assert_eq!(
        rt.shell().right_panel().tickets_updated_unix_ms,
        Some(5_000_000)
    );
    rt.shell_mut().right_panel_mut().now_unix_ms_override = Some(5_008_000);
    let (live_scene, _) = rt.build_scene(1_440, 900, 1.0)?;
    let footer_txt = live_scene
        .texts
        .iter()
        .find(|t| t.id == "right_tickets_updated_txt")
        .ok_or("right_tickets_updated_txt missing")?;
    assert_eq!(footer_txt.text, "Updated 8s ago");
    Ok(())
}

#[test]
fn fps_overlay_corner_radius_respects_display_mode() -> TestResult {
    let mut history = FpsHistory::new();
    history.record(8.0, 16.6);

    let mut fun_scene = RenderScene::new(
        1440,
        900,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    append_fps_overlay_with_usage(
        &mut fun_scene,
        1440.0,
        900.0,
        &history,
        None,
        None,
        ChromeStyle::Pixel,
    );
    let fun_card = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "fps-overlay-card")
        .ok_or("fps-overlay-card missing in Fun")?;
    assert!(
        fun_card.corner_radius.abs() < f64::EPSILON,
        "FPS overlay must have corner_radius == 0.0 in Fun mode, got {}",
        fun_card.corner_radius
    );

    let mut boring_scene = RenderScene::new(
        1440,
        900,
        1.0,
        ColorRgba::rgb(0, 0, 0),
        "clean-studio",
        ChromeStyle::Minimal,
    );
    append_fps_overlay_with_usage(
        &mut boring_scene,
        1440.0,
        900.0,
        &history,
        None,
        None,
        ChromeStyle::Minimal,
    );
    let boring_card = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "fps-overlay-card")
        .ok_or("fps-overlay-card missing in Boring")?;
    assert!(
        (boring_card.corner_radius - 4.0).abs() < f64::EPSILON,
        "FPS overlay must have corner_radius == 4.0 in Boring mode, got {}",
        boring_card.corner_radius
    );
    Ok(())
}

#[test]
fn modal_background_frames_never_record_click_bounce_and_chord_window_is_unified() -> TestResult {
    assert_eq!(DOUBLE_TAP_WINDOW_MS, 300);
    assert_eq!(ARROW_DOUBLE_TAP_WINDOW_MS, DOUBLE_TAP_WINDOW_MS);

    let mut shell = BoringShell::default();
    let clock = ManualClock::new(1_000);

    // 1. session_picker background click -> zero click bounce
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "p".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
    )?;
    let (_, sp_hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let sp = sp_hits
        .iter()
        .find(|r| r.id == "session_picker")
        .ok_or("session_picker frame missing")?
        .clone();
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: sp.x + 6.0,
            y: sp.y + 6.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
                meta: false,
        }]),
        &clock,
    )?;
    assert_eq!(
        shell.active_click_bounces().len(),
        0,
        "clicking session_picker container frame must record zero ClickBounce entries"
    );

    // 2. settings_view background click -> zero click bounce
    let _ = shell.inject_batch(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: Vec::new(),
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "/".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
        ]),
        &clock,
    )?;
    let (_, sv_hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let sv = sv_hits
        .iter()
        .find(|r| r.id == "settings_view")
        .ok_or("settings_view frame missing")?
        .clone();
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: sv.x + 6.0,
            y: sv.y + 6.0,
            button: Some("left".into()),
            count: 1,
            target_id: None,
                meta: false,
        }]),
        &clock,
    )?;
    assert_eq!(
        shell.active_click_bounces().len(),
        0,
        "clicking settings_view container frame must record zero ClickBounce entries"
    );

    // 3. buddy_picker background click (in Fun mode) -> zero click bounce
    let _ = shell.select_biome("ancient-temple");
    let _ = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Escape".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    let (_, main_hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    if let Some(hab) = main_hits.iter().find(|r| r.id == "habitat_buddy") {
        let _ = shell.inject_batch(
            &batch(vec![InjectEvent::PointerClick {
                x: hab.x + hab.width * 0.5,
                y: hab.y + hab.height * 0.5,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            }]),
            &clock,
        )?;
        let (_, bp_hits) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
        let bp = bp_hits
            .iter()
            .find(|r| r.id == "buddy_picker")
            .ok_or("buddy_picker frame missing")?
            .clone();
        // Advance past habitat click bounce before clicking buddy_picker frame.
        let clock_later = ManualClock::new(5_000);
        let _ = shell.tick_animations(clock_later.now_ms());
        let _ = shell.inject_batch(
            &batch(vec![InjectEvent::PointerClick {
                x: bp.x + 6.0,
                y: bp.y + 6.0,
                button: Some("left".into()),
                count: 1,
                target_id: None,
                meta: false,
            }]),
            &clock_later,
        )?;
        assert_eq!(
            shell.active_click_bounces().len(),
            0,
            "clicking buddy_picker container frame must record zero ClickBounce entries"
        );
    }
    Ok(())
}
