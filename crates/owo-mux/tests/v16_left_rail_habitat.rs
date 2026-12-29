//! Wave 2B TDD integration suite: Living Habitat Diorama, 16-Buddy Session Cards,
//! Folders, Inline Rename, Drag-Drop & 4x2 Keybar (`OwO-Workshop/owo-core-v2#74`).

mod common;

use std::collections::HashSet;
use std::error::Error;

use owo_mux::atlas_cache::{BuddyBadge, BuddyPose, ALL_BUDDIES};
use owo_mux::headless::SESSION_TILE_HEIGHT;
use owo_mux::left_rail::SessionKind;
use owo_mux::left_rail::{
    InlineRenameTarget, LeftRailRenderOptions, LeftRailState, RenameOutcome, SessionLinkState,
    SessionStatus, HABITAT_STAGE_MAX_X, HABITAT_STAGE_MIN_X, KEYBAR_KEY_COUNT,
};
use owo_mux::palette::PaletteRegistry;
use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{ColorRgba, MuxRenderTarget, Rect, RenderScene, Z_PANEL};
use owo_mux::ChromeStyle;

type TestResult = Result<(), Box<dyn Error>>;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn find_hit_pos(hits: &[owo_ctl::LayoutRect], id: &str) -> Option<usize> {
    hits.iter().position(|r| r.id == id)
}

#[test]
fn habitat_walk_hop_wander_and_reduce_motion_freeze() -> TestResult {
    let mut rail = LeftRailState::with_v16_demo_sessions();
    // Clear alert so wander/walk thoughts are observable cleanly.
    let mut sessions = rail.sessions().to_vec();
    for s in &mut sessions {
        s.status = SessionStatus::Running;
        s.link_state = SessionLinkState::Connected;
        s.disconnected = false;
    }
    rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));
    rail.tick_habitat(100, false, true);

    // Click right side of ground -> faces right and walks smoothly with hopping.
    rail.habitat_click_ground(200.0);
    assert!(rail.habitat().facing_right);
    assert!(rail.habitat().target_x > rail.habitat().x);
    assert!(rail.habitat().target_x <= HABITAT_STAGE_MAX_X);

    let start_x = rail.habitat().x;
    let mut saw_hop = false;
    let mut now = 220u64;
    for _ in 0..40 {
        rail.tick_habitat(now, false, true);
        if rail.habitat().hop_y < 0.0 {
            saw_hop = true;
        }
        now += 120;
    }
    assert!(saw_hop, "walking must animate vertical hop_y < 0.0");
    assert!(
        rail.habitat().x > start_x,
        "buddy x must advance toward clicked target"
    );
    assert!(
        (rail.habitat().x - rail.habitat().target_x).abs() <= 0.5,
        "buddy must arrive at target_x"
    );
    assert!(
        rail.habitat().hop_y.abs() < f64::EPSILON,
        "hop_y must settle back to 0.0 upon arrival"
    );

    // Click left side of ground -> flips facing_right = false and clamps to min bound.
    rail.habitat_click_ground(-50.0);
    assert!(!rail.habitat().facing_right);
    assert!((rail.habitat().target_x - HABITAT_STAGE_MIN_X).abs() < f64::EPSILON);

    // Non-finite click fails closed.
    let prev_target = rail.habitat().target_x;
    rail.habitat_click_ground(f64::NAN);
    rail.habitat_click_ground(f64::INFINITY);
    assert!((rail.habitat().target_x - prev_target).abs() < f64::EPSILON);

    // reduce_motion freezes walking, hopping, and autonomous wander completely.
    let frozen_x = rail.habitat().x;
    rail.tick_habitat(now + 120, true, true);
    rail.tick_habitat(now + 10_000, true, true);
    assert!(
        (rail.habitat().x - frozen_x).abs() < f64::EPSILON,
        "reduce_motion must freeze buddy position"
    );
    assert!(rail.habitat().hop_y.abs() < f64::EPSILON);

    // Autonomous wander triggers when idle past next_wander_ms with reduce_motion = false.
    let arrive_x = rail.habitat().x;
    rail.habitat_mut().target_x = arrive_x;
    let wander_at = rail.habitat().next_wander_ms.max(now + 10_500) + 500;
    rail.tick_habitat(wander_at, false, true);
    assert!(
        (rail.habitat().target_x - arrive_x).abs() > 1.0,
        "autonomous wander must pick a new target_x once idle timer elapses"
    );

    Ok(())
}

#[test]
fn habitat_click_buddy_cycles_all_16_and_bubble_jumps_without_local_quip_synthesis() -> TestResult {
    let mut rail = LeftRailState::with_v16_demo_sessions();
    rail.set_habitat_biome("sakura-shrine");

    // Clicking buddy 16 times visits every single species in ALL_BUDDIES without synthesizing
    // local bubble text (`buddyd` is the sole bubble author, #321).
    let mut visited = HashSet::new();
    for _ in 0..ALL_BUDDIES.len() {
        rail.habitat_click_buddy();
        visited.insert(rail.habitat().helper_buddy_idx);
        assert!(
            rail.habitat().bubble().text.is_none(),
            "local buddy click must not synthesize bubble text"
        );
    }
    assert_eq!(visited.len(), ALL_BUDDIES.len());

    // Clicking bubble when prod-api is disconnected/alert jumps directly to prod-api.
    rail.tick_habitat(240, false, true);
    assert!(rail.habitat().is_alert);
    assert_eq!(rail.habitat().alert_session_id.as_deref(), Some("prod-api"));
    assert_eq!(rail.active_session_id(), "mux-dev");

    let jumped = rail.habitat_click_bubble();
    assert_eq!(jumped.as_deref(), Some("prod-api"));
    assert_eq!(rail.active_session_id(), "prod-api");

    // Once alert clears, tick clears alert without synthesizing a local bubble; bubble click returns None.
    let mut clear = rail.sessions().to_vec();
    for s in &mut clear {
        s.status = SessionStatus::Running;
        s.link_state = SessionLinkState::Connected;
        s.disconnected = false;
    }
    rail.replace_sessions(rail.folders().to_vec(), clear, Some("mux-dev"));
    rail.tick_habitat(480, false, true);
    assert!(!rail.habitat().is_alert);
    assert!(rail.habitat().alert_session_id.is_none());
    assert!(rail.habitat().bubble().text.is_none());

    let nudge_res = rail.habitat_click_bubble();
    assert!(nudge_res.is_none());
    assert!(rail.habitat().bubble().text.is_none());

    Ok(())
}

#[test]
fn all_10_biome_habitat_dioramas_render_distinct_scenes_and_christmas_auto_santa() -> TestResult {
    let mut target = SceneRasterTarget::new()?;
    let reg = common::registry_with_shipped_biomes();
    let catalog = common::catalog_with_shipped_buddies();
    let mut hashes = HashSet::new();

    for biome_id in common::SHIPPED_BIOME_IDS {
        let mut rail = LeftRailState::with_v16_demo_sessions();
        rail.set_habitat_biome(biome_id);
        rail.habitat_mut().hat = BuddyHat::Auto;
        rail.habitat_mut().accessory = BuddyAccessory::Scarf;
        rail.tick_habitat(360, false, true);

        let theme = reg.resolve(biome_id);
        let mut scene = RenderScene::new(
            308,
            760,
            1.0,
            theme.tokens.bg,
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        let mut hits = Vec::new();
        let opts = LeftRailRenderOptions::new(true)
            .with_clock(360, false)
            .with_pack_rev(12)
            .with_buddy_catalog(&catalog);

        rail.append_v16_left_rail_scene(
            Rect::new(10.0, 10.0, 288.0, 740.0),
            &theme,
            opts,
            &mut scene,
            &mut hits,
        );

        // Biome diorama sprites present: ground + left/right props + habitat buddy sprite + accessory.
        assert!(
            scene.sprites.iter().any(|s| s.id == "hab_ground"),
            "missing hab_ground for {biome_id}"
        );
        assert!(
            scene.sprites.iter().any(|s| s.id == "hab_prop_left"),
            "missing hab_prop_left for {biome_id}"
        );
        assert!(
            scene.sprites.iter().any(|s| s.id == "hab_prop_right"),
            "missing hab_prop_right for {biome_id}"
        );
        assert!(
            scene.sprites.iter().any(|s| s.id == "habitat_buddy_sprite"),
            "missing habitat_buddy_sprite for {biome_id}"
        );
        assert!(
            scene
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_acc"),
            "missing habitat accessory sprite for {biome_id}"
        );

        // Christmas Santa, Deep Ocean Scuba, & Halloween Witch auto-hats when hat == BuddyHat::Auto!
        let has_hat = scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite_hat");
        if matches!(biome_id, "christmas" | "deep-ocean" | "halloween") {
            assert!(
                has_hat,
                "{biome_id} biome must auto-equip its biome hat when habitat.hat == BuddyHat::Auto"
            );
        } else {
            assert!(
                !has_hat,
                "{biome_id} should not auto-equip hat when habitat.hat == BuddyHat::Auto"
            );
        }

        // Explicit BuddyHat::None must NEVER be overridden to a biome auto-hat.
        rail.habitat_mut().hat = BuddyHat::None;
        let mut none_scene = RenderScene::new(
            308,
            760,
            1.0,
            theme.tokens.bg,
            "pixel-biome",
            ChromeStyle::Pixel,
        );
        let mut none_hits = Vec::new();
        rail.append_v16_left_rail_scene(
            Rect::new(10.0, 10.0, 288.0, 740.0),
            &theme,
            opts,
            &mut none_scene,
            &mut none_hits,
        );
        assert!(
            !none_scene
                .sprites
                .iter()
                .any(|s| s.id == "habitat_buddy_sprite_hat"),
            "{biome_id} must render zero hat when habitat.hat == BuddyHat::None"
        );

        // Hit target ordering for reverse hit-test: habitat_stage < habitat_buddy < habitat_bubble.
        let stage_idx = find_hit_pos(&hits, "habitat_stage").ok_or("missing habitat_stage hit")?;
        let buddy_idx = find_hit_pos(&hits, "habitat_buddy").ok_or("missing habitat_buddy hit")?;
        let bubble_idx =
            find_hit_pos(&hits, "habitat_bubble").ok_or("missing habitat_bubble hit")?;
        assert!(
            stage_idx < buddy_idx && buddy_idx < bubble_idx,
            "hit priority must be habitat_bubble > habitat_buddy > habitat_stage"
        );

        let frame = target.render_frame(&scene)?;
        hashes.insert(fnv1a_64(&frame.rgba_pixels));
    }

    assert_eq!(
        hashes.len(),
        common::SHIPPED_BIOME_IDS.len(),
        "every single one of the 10 biome dioramas must produce a visually distinct framebuffer"
    );

    Ok(())
}

#[test]
fn v16_demo_sessions_render_distinct_buddies_badges_disconnected_pill_and_unique_creation(
) -> TestResult {
    let reg = common::registry_with_shipped_biomes();
    let catalog = common::catalog_with_shipped_buddies();
    let mut rail = LeftRailState::with_v16_demo_sessions();

    // Verify exact V16 seeded folders & 6 sessions.
    assert_eq!(rail.folders().len(), 2);
    assert_eq!(rail.folders()[0].name, "OwO");
    assert_eq!(rail.folders()[1].name, "Remote");
    assert_eq!(rail.sessions().len(), 6);
    assert_eq!(rail.sessions()[0].name, "owo-mux");
    assert_eq!(rail.sessions()[0].buddy_id, "neko");
    assert_eq!(rail.sessions()[1].name, "mini-shell");
    assert_eq!(rail.sessions()[1].buddy_id, "pip");
    assert_eq!(rail.sessions()[2].name, "owo-hardware");
    assert_eq!(rail.sessions()[2].buddy_id, "owo_bot");
    assert_eq!(rail.sessions()[3].name, "owo-speak");
    assert_eq!(rail.sessions()[3].buddy_id, "moth");
    assert_eq!(rail.sessions()[4].name, "owo-macros");
    assert_eq!(rail.sessions()[4].buddy_id, "wisp");
    assert_eq!(rail.sessions()[5].name, "prod-api");
    assert_eq!(rail.sessions()[5].buddy_id, "spark");
    assert!(rail.sessions()[5].disconnected);
    assert_eq!(rail.sessions()[5].kind, SessionKind::agent("agy"));

    let theme = reg.resolve("ancient-temple");
    let mut scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true)
            .with_clock(500, false)
            .with_buddy_catalog(&catalog),
        &mut scene,
        &mut hits,
    );

    // All 6 session cards emit distinct species pixel buffers (real BuddyCatalog sprites).
    let mut card_hashes = HashSet::new();
    for sess in rail.sessions() {
        let spr_id = format!("session_sprite_{}", sess.id);
        let spr = scene
            .sprites
            .iter()
            .find(|s| s.id == spr_id)
            .ok_or_else(|| format!("missing {spr_id}"))?;
        assert_eq!((spr.tex_w, spr.tex_h), (64, 64));
        assert!((spr.width - 32.0).abs() < f64::EPSILON);
        assert!((spr.height - 32.0).abs() < f64::EPSILON);
        card_hashes.insert(fnv1a_64(&spr.rgba_pixels));

        // Clickable avatar box above session_tile for Buddy Customizer in Fun mode.
        let tile_idx = find_hit_pos(&hits, &format!("session_tile_{}", sess.id))
            .ok_or("missing session_tile hit")?;
        let av_idx = find_hit_pos(&hits, &format!("session_avatar_{}", sess.id))
            .ok_or("missing session_avatar hit")?;
        assert!(av_idx > tile_idx);

        // Biome-native 8x8 pixel status pip sprite present on every card.
        assert!(scene
            .sprites
            .iter()
            .any(|s| s.id == format!("session_pip_{}", sess.id) && s.tex_w == 8 && s.tex_h == 8));
    }
    assert_eq!(
        card_hashes.len(),
        6,
        "all 6 demo sessions must render distinct species sprites"
    );

    // Sleeping sessions emit zZ badge; prod-api emits ! badge + DISCONNECTED pill + reconnect hit.
    for idle_id in ["mini-shell", "hw-lab", "owo-speak"] {
        assert!(
            scene
                .sprites
                .iter()
                .any(|s| s.id == format!("session_sprite_{idle_id}_badge")),
            "idle session {idle_id} must render zZ badge"
        );
    }
    assert!(
        scene
            .sprites
            .iter()
            .any(|s| s.id == "session_sprite_prod-api_badge"),
        "prod-api must render ! alert badge"
    );
    assert!(scene.texts.iter().any(|t| t.text == "DISCONNECTED"));
    let tile_idx = find_hit_pos(&hits, "session_tile_prod-api").ok_or("missing prod-api tile")?;
    let reconn_idx =
        find_hit_pos(&hits, "session_reconnect_prod-api").ok_or("missing reconnect hit")?;
    assert!(reconn_idx > tile_idx);

    // Creating 10 more sessions assigns unique unused species until all 16 ALL_BUDDIES are covered.
    for _ in 0..10 {
        let _ = rail.create_quick_session(Some("OwO"));
    }
    let unique_species: HashSet<&str> = rail
        .sessions()
        .iter()
        .map(|s| s.buddy_id.as_str())
        .collect();
    assert_eq!(
        unique_species.len(),
        ALL_BUDDIES.len(),
        "creating sessions up to 16 must assign every species uniquely"
    );

    Ok(())
}

#[test]
fn boring_mode_workspace_status_monograms_and_zero_fun_buddy_sprites() -> TestResult {
    let reg = PaletteRegistry::new();
    let rail = LeftRailState::with_v16_demo_sessions();
    let theme = reg.resolve("slate-dark");

    // Case A: buddy_enabled = true on minimal biome -> "owo-buddy: parked"
    let mut parked_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    let mut parked_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true)
            .with_pack_rev(43)
            .with_system_metrics(owo_mux::left_rail::SystemMetricsStripSnapshot {
                cpu_pct: 37,
                cpu_p_core_pct: Some(44),
                cpu_e_core_pct: Some(21),
                ram_used_gb: 22.0,
                ram_total_gb: 64.0,
                ram_pct: 34,
                ssd_used_gb: 148.0,
                ssd_total_gb: 228.0,
                ssd_pct: 65,
                live_sessions: 3,
                ctx_pct: Some(34),
                pace_5h_pct: Some(28),
                scheme_label: Some("Slate Dark"),
                is_live_sampled: true,
            }),
        &mut parked_scene,
        &mut parked_hits,
    );

    for expected in [
        "SYSTEM METRICS",
        "SLATE DARK",
        "CPU",
        "37% P44 E21",
        "RAM",
        "22/64G 34%",
        "SSD",
        "148/228G 65%",
        "3 live · CTX 34% · 5H 28%",
        "⌘M",
        "CLA",
        "SHE",
        "COD",
        "AGY",
    ] {
        assert!(
            parked_scene.texts.iter().any(|t| t.text == expected),
            "missing Minimal System Metrics text '{expected}'"
        );
    }
    for retired_placeholder in ["clean-studio", "0.0% idle", "0 MB", "owo-buddy: paused"] {
        assert!(
            !parked_scene.texts.iter().any(|t| t.text == retired_placeholder),
            "retired static placeholder '{retired_placeholder}' must not appear in System Metrics strip"
        );
    }

    // Zero buddy sprites or habitat room sprites in Minimal biome!
    assert!(
        !parked_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("habitat_buddy")
                || s.id.starts_with("hab_")
                || s.id.starts_with("session_sprite_")),
        "Minimal biome must never emit buddy or habitat diorama sprites"
    );
    assert!(
        !parked_hits
            .iter()
            .any(|r| r.id.starts_with("session_avatar_") || r.id == "habitat_buddy"),
        "Minimal biome must not emit buddy picker hit targets"
    );

    // Case B: unsampled live metrics -> truthful em-dash omission (no fake zeros or placeholder copy).
    let mut paused_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    let mut paused_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(false).with_pack_rev(7),
        &mut paused_scene,
        &mut paused_hits,
    );
    assert!(paused_scene
        .texts
        .iter()
        .any(|t| t.text == "SYSTEM METRICS"));
    assert!(paused_scene.texts.iter().any(|t| t.text == "—"));
    assert!(paused_scene.texts.iter().any(|t| t.text == "⌘M"));

    Ok(())
}

#[test]
fn folders_inline_rename_and_drag_drop_session_move() -> TestResult {
    let reg = PaletteRegistry::new();
    let mut rail = LeftRailState::with_v16_demo_sessions();
    let theme = reg.resolve("ancient-temple");

    // At rest, non-empty folders hide the noisy folder_delete button.
    let mut rest_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut rest_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut rest_scene,
        &mut rest_hits,
    );
    assert!(find_hit_pos(&rest_hits, "folder_delete_OwO").is_none());
    assert!(find_hit_pos(&rest_hits, "folder_delete_Remote").is_none());
    // Folder headers render pixel chevron + pixel folder icon sprites.
    assert!(rest_scene
        .sprites
        .iter()
        .any(|s| s.id == "folder_hdr_OwO_chev"));
    assert!(rest_scene
        .sprites
        .iter()
        .any(|s| s.id == "folder_hdr_OwO_icon"));

    // Hovering folder header reveals folder_delete_<name>.
    let mut hover_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hover_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true).with_hovered_id(Some("folder_hdr_OwO")),
        &mut hover_scene,
        &mut hover_hits,
    );
    assert!(find_hit_pos(&hover_hits, "folder_delete_OwO").is_some());

    // Inline rename: session cancel + commit.
    assert!(rail.start_inline_rename(InlineRenameTarget::Session("mux-dev".into())));
    assert_eq!(
        rail.inline_rename_target(),
        Some(InlineRenameTarget::Session("mux-dev".into()))
    );
    rail.set_inline_rename_draft("temp-ignored");
    assert!(rail.cancel_inline_rename());
    assert_eq!(rail.sessions()[0].name, "owo-mux");

    assert!(rail.start_inline_rename(InlineRenameTarget::Session("mux-dev".into())));
    rail.set_inline_rename_draft("mux-prime");
    let sess_outcome = rail.commit_inline_rename();
    assert_eq!(
        sess_outcome,
        Some(RenameOutcome::Session {
            id: "mux-dev".into(),
            from: "owo-mux".into(),
            to: "mux-prime".into(),
        })
    );
    assert_eq!(rail.sessions()[0].name, "mux-prime");

    // Inline rename: folder commit updates folder display name while keeping stable folder_id.
    assert!(rail.start_inline_rename(InlineRenameTarget::Folder("Remote".into())));
    rail.set_inline_rename_draft("Cloud");
    let folder_outcome = rail.commit_inline_rename();
    assert_eq!(
        folder_outcome,
        Some(RenameOutcome::Folder {
            id: "Remote".into(),
            from: "Remote".into(),
            to: "Cloud".into(),
        })
    );
    assert!(rail
        .folders()
        .iter()
        .any(|f| f.id == "Remote" && f.name == "Cloud"));
    assert!(rail
        .sessions()
        .iter()
        .any(|s| s.id == "prod-api" && s.folder == "Remote"));

    // Drag-and-drop move session into another folder (and empty folder shows drop zone).
    assert!(rail.begin_session_drag("prod-api"));
    rail.set_drop_target_folder(Some("OwO"));
    assert_eq!(rail.dragged_session_id(), Some("prod-api"));
    assert_eq!(rail.drop_target_folder(), Some("OwO"));
    assert!(rail.complete_session_drag("OwO"));
    assert!(rail.dragged_session_id().is_none());
    assert!(rail.drop_target_folder().is_none());
    assert!(rail
        .sessions()
        .iter()
        .any(|s| s.id == "prod-api" && s.folder == "OwO"));

    // Now Cloud is empty -> renders "Drop session here" and delete button is available.
    let mut empty_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut empty_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut empty_scene,
        &mut empty_hits,
    );
    assert!(empty_scene
        .texts
        .iter()
        .any(|t| t.text == "Drop session here"));
    assert!(find_hit_pos(&empty_hits, "folder_empty_Remote").is_some());
    assert!(find_hit_pos(&empty_hits, "folder_delete_Remote").is_some());

    // Direct move_session_to_folder into a collapsed folder expands it automatically.
    assert!(rail.toggle_folder_collapsed("Cloud"));
    assert!(rail.move_session_to_folder("prod-api", "Cloud"));
    assert!(rail
        .folders()
        .iter()
        .any(|f| f.name == "Cloud" && !f.collapsed));

    Ok(())
}

#[test]
fn keybar_4x2_px_icons_twin_pips_active_modal_amber_and_v16_frame_border() -> TestResult {
    let reg = common::registry_with_shipped_biomes();
    let mut rail = LeftRailState::with_v16_demo_sessions();
    let theme = reg.resolve("ancient-temple");

    // 1. Auth popover open -> ⌘U lit amber; outer frame uses v16_frame with theme.tokens.border.
    let mut scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true).with_modals(true, false),
        &mut scene,
        &mut hits,
    );

    let frame = scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail")
        .ok_or("missing left_rail quad")?;
    assert_eq!(frame.z_layer, Z_PANEL);
    assert_eq!(
        frame.border_color,
        Some(theme.tokens.border),
        "left_rail v16_frame must use theme.tokens.border (not border_hi)"
    );
    assert_eq!(
        frame.outer_outline_color,
        Some(ColorRgba::rgb(0x12, 0x0d, 0x0a))
    );
    assert!(frame.bevel_top_left.is_some());
    assert!(frame.bevel_bottom_right.is_some());

    // 8 keycaps, 24px tall, each with PxIcon::Cmd sprite + ASCII key or ArrowUpDown sprite.
    let keycaps: Vec<_> = scene.quads.iter().filter(|q| q.kind == "keycap").collect();
    assert_eq!(keycaps.len(), KEYBAR_KEY_COUNT);
    for kc in &keycaps {
        assert!((kc.height - 24.0).abs() < f64::EPSILON);
        assert!(
            scene
                .sprites
                .iter()
                .any(|s| s.id == format!("{}_cmd_icon", kc.id)),
            "missing PxIcon::Cmd sprite for {}",
            kc.id
        );
    }
    assert!(
        scene.sprites.iter().any(|s| s.id == "keycap_nav_dpad_icon"),
        "keycap_nav must render PxIcon::ArrowUpDown sprite"
    );
    for letter in ["K", "N", "M", "U", "B", "R", "/"] {
        assert!(
            scene.texts.iter().any(|t| t.text == letter),
            "missing keycap letter '{letter}'"
        );
    }

    // Twin 3x2 pips ONLY on double-tap keys: K, N, M, Nav (4 x 2 = 8 pips).
    let pips: Vec<_> = scene
        .quads
        .iter()
        .filter(|q| q.kind == "double_tap_pip")
        .collect();
    assert_eq!(pips.len(), 8);
    assert!(pips
        .iter()
        .all(|p| (p.width - 3.0).abs() < f64::EPSILON && (p.height - 2.0).abs() < f64::EPSILON));
    assert!(!scene.quads.iter().any(|q| q.id == "keycap_u_pip_0"));

    // ⌘U lit amber because auth_open == true; ⌘K not lit.
    let kc_u = keycaps
        .iter()
        .find(|q| q.id == "keycap_u")
        .ok_or("missing keycap_u")?;
    let kc_k = keycaps
        .iter()
        .find(|q| q.id == "keycap_k")
        .ok_or("missing keycap_k")?;
    assert_eq!(kc_u.color, theme.tokens.accent);
    assert_ne!(kc_k.color, theme.tokens.accent);

    // 2. cmd_held == true -> all 8 keycap borders highlight in accent without flooding fill or depressing.
    let mut held_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut held_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true).with_cmd_held(true),
        &mut held_scene,
        &mut held_hits,
    );
    for kc in held_scene.quads.iter().filter(|q| q.kind == "keycap") {
        assert_ne!(kc.color, theme.tokens.accent);
        assert_eq!(kc.border_color, Some(theme.tokens.accent));
        assert!(held_scene
            .quads
            .iter()
            .any(|lip| lip.id == format!("{}_lip", kc.id)));
    }

    // 2b. Single-tap vs double-tap pip illumination on unpressed double-tap keycap.
    rail.keycap_tap_state = Some((owo_mux::left_rail::KeybarKeyId::CmdNav, 1));
    let mut tap1_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut tap1_scene,
        &mut Vec::new(),
    );
    let nav_p0 = tap1_scene
        .quads
        .iter()
        .find(|q| q.id == "keycap_nav_pip_0")
        .ok_or("missing keycap_nav_pip_0")?;
    let nav_p1 = tap1_scene
        .quads
        .iter()
        .find(|q| q.id == "keycap_nav_pip_1")
        .ok_or("missing keycap_nav_pip_1")?;
    assert!(nav_p0.x < nav_p1.x);
    assert_eq!(nav_p0.color, theme.tokens.accent);
    assert_ne!(nav_p1.color, theme.tokens.accent);

    rail.keycap_tap_state = Some((owo_mux::left_rail::KeybarKeyId::CmdNav, 2));
    let mut tap2_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut tap2_scene,
        &mut Vec::new(),
    );
    let nav2_p0 = tap2_scene
        .quads
        .iter()
        .find(|q| q.id == "keycap_nav_pip_0")
        .ok_or("missing keycap_nav_pip_0")?;
    let nav2_p1 = tap2_scene
        .quads
        .iter()
        .find(|q| q.id == "keycap_nav_pip_1")
        .ok_or("missing keycap_nav_pip_1")?;
    assert_eq!(nav2_p0.color, theme.tokens.accent);
    assert_eq!(nav2_p1.color, theme.tokens.accent);
    rail.keycap_tap_state = None;

    // 3. Non-finite bounds fail closed cleanly.
    let mut invalid_scene = RenderScene::new(
        308,
        900,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut invalid_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(f64::NAN, 10.0, 288.0, 860.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut invalid_scene,
        &mut invalid_hits,
    );
    assert!(invalid_scene.quads.is_empty());
    assert!(invalid_hits.is_empty());

    // 4. Stale drag/drop targets clear on delete_session / delete_folder_safe and narrow viewports clamp cleanly.
    let mut drag_rail = LeftRailState::with_v16_demo_sessions();
    assert!(drag_rail.begin_session_drag("prod-api"));
    drag_rail.set_drop_target_folder(Some("Remote"));
    assert!(drag_rail.delete_session("prod-api"));
    assert!(drag_rail.dragged_session_id().is_none());
    assert!(drag_rail.drop_target_folder().is_none());

    drag_rail.set_drop_target_folder(Some("Remote"));
    assert!(drag_rail.delete_folder_safe("Remote").is_some());
    assert!(drag_rail.drop_target_folder().is_none());

    // Narrow 90px rail stays strictly inside bounds with positive text widths.
    let mut narrow_scene = RenderScene::new(
        120,
        200,
        1.0,
        theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut narrow_hits = Vec::new();
    drag_rail.append_v16_left_rail_scene(
        Rect::new(0.0, 0.0, 90.0, 180.0),
        &theme,
        LeftRailRenderOptions::new(true),
        &mut narrow_scene,
        &mut narrow_hits,
    );
    for txt in &narrow_scene.texts {
        assert!(txt.width > 0.0, "non-positive text width on {}", txt.id);
    }

    Ok(())
}

#[test]
fn ticket_86_habitat_autonomous_roam_hop_is_moving_and_warn_pip_blink() -> TestResult {
    let mut rail = LeftRailState::with_v16_demo_sessions();
    let reg = common::registry_with_shipped_biomes();
    let fun_theme = reg.resolve("ancient-temple");

    // 1. Autonomous roaming begins within 1.8s of startup and sets is_moving() + lively hop_y.
    let start_x = rail.habitat().x;
    rail.tick_habitat(0, false, true);
    assert!(!rail.habitat().is_moving());
    rail.tick_habitat(1_850, false, true);
    assert!(
        (rail.habitat().target_x - start_x).abs() > 1.0,
        "pet must pick a new autonomous wander target by 1.85s"
    );
    assert!(rail.habitat().is_moving());

    let mut moved = false;
    let mut saw_hop = false;
    for step in 1..=20u64 {
        rail.tick_habitat(1_850 + step * 50, false, true);
        if (rail.habitat().x - start_x).abs() > 2.0 {
            moved = true;
        }
        if rail.habitat().hop_y < 0.0 {
            saw_hop = true;
        }
    }
    assert!(moved, "autonomous roam must move habitat x smoothly");
    assert!(saw_hop, "autonomous roam must animate hop_y < 0");

    // 2. Warning/disconnected session pip (`prod-api`) blinks via SeededAnimation and freezes on reduce_motion.
    assert!(rail.has_blinking_pip());
    let pip_anim = owo_mux::anim::OrganicAnim::new(1_000, 10);
    let pip_seed = owo_mux::anim::derive_anim_seed(0, "session_pip_prod-api");
    let on_ms = (0u64..1_200)
        .step_by(20)
        .find(|&ms| owo_mux::anim::SeededAnimation::step(&pip_anim, ms, pip_seed, 2, false) == 0)
        .ok_or("expected bright phase in cycle")?;
    let off_ms = (0u64..1_200)
        .step_by(20)
        .find(|&ms| owo_mux::anim::SeededAnimation::step(&pip_anim, ms, pip_seed, 2, false) == 1)
        .ok_or("expected dim phase in cycle")?;

    let mut scene_on = RenderScene::new(
        308,
        760,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 740.0),
        &fun_theme,
        LeftRailRenderOptions::new(true).with_clock(on_ms, false),
        &mut scene_on,
        &mut hits,
    );
    assert!(
        scene_on
            .glows
            .iter()
            .any(|g| g.id == "session_pip_glow_prod-api"),
        "bright phase ({on_ms}ms) must emit warm amber glow for prod-api warn pip"
    );
    let pip_on = scene_on
        .sprites
        .iter()
        .find(|s| s.id == "session_pip_prod-api")
        .ok_or("missing bright session_pip_prod-api")?;
    let max_alpha_on = pip_on
        .rgba_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .max()
        .unwrap_or(0);
    assert_eq!(max_alpha_on, 255);

    let mut scene_off = RenderScene::new(
        308,
        760,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 740.0),
        &fun_theme,
        LeftRailRenderOptions::new(true).with_clock(off_ms, false),
        &mut scene_off,
        &mut Vec::new(),
    );
    assert!(
        !scene_off
            .glows
            .iter()
            .any(|g| g.id == "session_pip_glow_prod-api"),
        "dim phase ({off_ms}ms) must suppress warn pip glow"
    );
    let pip_off = scene_off
        .sprites
        .iter()
        .find(|s| s.id == "session_pip_prod-api")
        .ok_or("missing dimmed session_pip_prod-api")?;
    let max_alpha_off = pip_off
        .rgba_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .max()
        .unwrap_or(0);
    assert!(
        max_alpha_off > 0 && max_alpha_off < 120,
        "dim phase ({off_ms}ms) must visibly dim warn pip alpha (got {max_alpha_off})"
    );

    let mut scene_rm = RenderScene::new(
        308,
        760,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 740.0),
        &fun_theme,
        LeftRailRenderOptions::new(true).with_clock(off_ms, true),
        &mut scene_rm,
        &mut Vec::new(),
    );
    assert!(
        scene_rm
            .glows
            .iter()
            .any(|g| g.id == "session_pip_glow_prod-api"),
        "reduce_motion must freeze warn pip bright with glow even at {off_ms}ms"
    );

    Ok(())
}

#[test]
fn session_cards_render_compact_status_tags_error_red_pip_and_v16_62px_invariance() -> TestResult {
    let mut rail = LeftRailState::with_v16_demo_sessions();
    let mut sessions = rail.sessions().to_vec();
    // Seed all 4 canonical states across distinct tiles:
    // mux-dev -> Running (working), mini-shell -> Idle (idle), hw-lab -> NeedsAttention (attn),
    // prod-api -> Error + disconnected (error, red pip rather than amber warn pip).
    for s in &mut sessions {
        match s.id.as_str() {
            "mux-dev" => {
                s.status = SessionStatus::Running;
                s.link_state = SessionLinkState::Connected;
                s.disconnected = false;
            }
            "mini-shell" => {
                s.status = SessionStatus::Idle;
                s.link_state = SessionLinkState::Connected;
                s.disconnected = false;
            }
            "hw-lab" => {
                s.status = SessionStatus::NeedsAttention;
                s.link_state = SessionLinkState::Connected;
                s.disconnected = false;
            }
            "prod-api" => {
                s.status = SessionStatus::Error;
                s.link_state = SessionLinkState::Disconnected;
                s.disconnected = true;
            }
            _ => {}
        }
    }
    rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));

    let find = |id: &str| rail.sessions().iter().find(|s| s.id == id);
    assert_eq!(
        find("mux-dev").map(|s| (s.status.status_tag(), s.buddy_pose_and_badge())),
        Some(("working", (BuddyPose::Typing, BuddyBadge::None)))
    );
    assert_eq!(
        find("mini-shell").map(|s| (s.status.status_tag(), s.buddy_pose_and_badge())),
        Some(("idle", (BuddyPose::Snoozing, BuddyBadge::SleepZz)))
    );
    assert_eq!(
        find("hw-lab").map(|s| (s.status.status_tag(), s.buddy_pose_and_badge())),
        Some(("attn", (BuddyPose::Waving, BuddyBadge::AlertBang)))
    );
    assert_eq!(
        find("prod-api").map(|s| (s.status.status_tag(), s.buddy_pose_and_badge())),
        Some(("error", (BuddyPose::Alarmed, BuddyBadge::AlarmQuestion)))
    );

    let reg = PaletteRegistry::new();
    let fun_theme = reg.resolve("ancient-temple");
    let boring_theme = reg.resolve("slate-dark");

    let mut fun_scene = RenderScene::new(
        308,
        760,
        1.0,
        fun_theme.tokens.bg,
        "pixel-biome",
        ChromeStyle::Pixel,
    );
    let mut fun_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 740.0),
        &fun_theme,
        LeftRailRenderOptions::new(true).with_clock(100, false),
        &mut fun_scene,
        &mut fun_hits,
    );

    let mut boring_scene = RenderScene::new(
        308,
        760,
        1.0,
        boring_theme.tokens.bg,
        "slate-dark",
        ChromeStyle::Minimal,
    );
    let mut boring_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 740.0),
        &boring_theme,
        LeftRailRenderOptions::new(true).with_clock(100, false),
        &mut boring_scene,
        &mut boring_hits,
    );

    fn geom(r: &owo_ctl::LayoutRect) -> (&str, f64, f64, f64, f64) {
        (r.id.as_str(), r.x, r.y, r.width, r.height)
    }
    let shared_fun_geom: Vec<_> = fun_hits
        .iter()
        .filter(|r| {
            !r.id.starts_with("session_avatar_")
                && (!r.id.starts_with("habitat_") || r.id == "habitat_stage")
        })
        .map(geom)
        .collect();
    let boring_geom: Vec<_> = boring_hits.iter().map(geom).collect();
    assert_eq!(
        shared_fun_geom, boring_geom,
        "§3.4 hit-rect geometry must hold identically across Fun and Boring modes"
    );

    for (sid, expected_tag) in [
        ("mux-dev", "working"),
        ("mini-shell", "idle"),
        ("hw-lab", "attn"),
        ("prod-api", "error"),
    ] {
        let tile = fun_scene
            .quads
            .iter()
            .find(|q| q.id == format!("session_tile_{sid}"))
            .ok_or("missing session tile")?;
        assert!(
            (tile.height - SESSION_TILE_HEIGHT).abs() < f64::EPSILON,
            "tile {sid} height must remain 62px"
        );
        let badge = fun_scene
            .quads
            .iter()
            .find(|q| q.id == format!("session_status_badge_{sid}"))
            .ok_or("missing status badge quad")?;
        let close = fun_scene
            .quads
            .iter()
            .find(|q| q.id == format!("session_close_{sid}"))
            .ok_or("missing close quad")?;
        assert!(
            badge.x + badge.width < close.x,
            "status badge for {sid} must not overlap close button"
        );
        assert!(
            badge.y >= tile.y && badge.y + badge.height <= tile.y + tile.height,
            "status badge for {sid} must sit cleanly inside the 62px tile"
        );

        for scene in [&fun_scene, &boring_scene] {
            let tag = scene
                .texts
                .iter()
                .find(|t| t.id == format!("session_status_tag_{sid}"))
                .ok_or("missing status tag text")?;
            assert_eq!(tag.text, expected_tag);
        }
    }

    // Error + disconnected session (prod-api) must render red err pip color, NOT amber warn glow.
    assert!(
        !fun_scene
            .glows
            .iter()
            .any(|g| g.id == "session_pip_glow_prod-api"),
        "Error status must not render amber warn blink glow even when disconnected"
    );
    let err_tag = fun_scene
        .texts
        .iter()
        .find(|t| t.id == "session_status_tag_prod-api")
        .ok_or("missing prod-api status tag")?;
    assert_eq!(err_tag.color, fun_theme.tokens.err);

    // set_session_live_status updates status & link state cleanly without disturbing active selection.
    assert!(rail.set_session_live_status(
        "mini-shell",
        SessionStatus::Running,
        SessionLinkState::Connected,
        false,
    ));
    assert!(!rail.set_session_live_status(
        "mini-shell",
        SessionStatus::Running,
        SessionLinkState::Connected,
        false,
    ));
    assert_eq!(rail.active_session_id(), "mux-dev");

    Ok(())
}

#[test]
fn ticket_134_left_rail_vertical_scroll_clipping_and_scrollbar() -> TestResult {
    let reg = PaletteRegistry::new();
    let boring_theme = reg.resolve("slate-dark");
    let bounds = Rect::new(14.0, 68.0, 288.0, 620.0);
    let list_rect = LeftRailState::v16_list_rect(bounds);

    // 1. Non-overflowing default rail emits no scrollbar and has max_scroll == 0.
    let small_rail = LeftRailState::default_seeded();
    assert_eq!(small_rail.scroll_offset_px(), 0.0);
    assert_eq!(small_rail.max_scroll_px(list_rect.height), 0.0);
    let mut small_scene = RenderScene::new(
        320,
        720,
        1.0,
        boring_theme.tokens.bg,
        "slate-dark",
        ChromeStyle::Minimal,
    );
    small_rail.append_v16_left_rail_scene(
        bounds,
        &boring_theme,
        LeftRailRenderOptions::new(true),
        &mut small_scene,
        &mut Vec::new(),
    );
    assert!(
        !small_scene
            .quads
            .iter()
            .any(|q| q.id == "left_rail_scrollbar_track" || q.id == "left_rail_scrollbar_thumb"),
        "non-overflowing left rail must not emit scrollbar quads"
    );

    // 2. Overflowing rail with 14 sessions scrolls cleanly and stays strictly clipped above keybar.
    let mut rail = LeftRailState::default_seeded();
    for i in 0..12 {
        let _ = rail.create_live_shell_session(
            Some("Lab"),
            &format!("extra-sess-{i:02}"),
            "mbp",
            "owo-core-v2",
        );
    }
    let last_id = rail
        .sessions()
        .last()
        .map(|s| s.id.clone())
        .ok_or("missing last session")?;
    let first_id = rail
        .sessions()
        .first()
        .map(|s| s.id.clone())
        .ok_or("missing first session")?;

    let max_scroll = rail.max_scroll_px(list_rect.height);
    assert!(
        max_scroll > 100.0,
        "15 sessions must overflow list_rect height ({})",
        list_rect.height
    );

    // At scroll 0: first session visible, last session culled, 6px scrollbar present.
    let mut top_scene = RenderScene::new(
        320,
        720,
        1.0,
        boring_theme.tokens.bg,
        "slate-dark",
        ChromeStyle::Minimal,
    );
    let mut top_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        bounds,
        &boring_theme,
        LeftRailRenderOptions::new(true),
        &mut top_scene,
        &mut top_hits,
    );
    let keybar_border = top_scene
        .quads
        .iter()
        .find(|q| q.id == "keybar_top_border")
        .ok_or("missing keybar_top_border")?;
    assert!(top_scene
        .quads
        .iter()
        .any(|q| q.id == format!("session_tile_{first_id}")));
    assert!(!top_scene
        .quads
        .iter()
        .any(|q| q.id == format!("session_tile_{last_id}")));
    let track = top_scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail_scrollbar_track")
        .ok_or("missing left_rail_scrollbar_track")?;
    let thumb = top_scene
        .quads
        .iter()
        .find(|q| q.id == "left_rail_scrollbar_thumb")
        .ok_or("missing left_rail_scrollbar_thumb")?;
    assert!((track.width - 6.0).abs() < f64::EPSILON);
    assert!((thumb.width - 6.0).abs() < f64::EPSILON);
    assert!(thumb.y >= track.y && thumb.y + thumb.height <= track.y + track.height + 1e-6);

    // Scroll to bottom: clamps to max_scroll, last session visible strictly above keybar, first culled.
    let clamped = rail.scroll_by_px(10_000.0, list_rect.height);
    assert!((clamped - max_scroll).abs() < 1e-6);
    assert!((rail.scroll_offset_px() - max_scroll).abs() < 1e-6);

    let mut bot_scene = RenderScene::new(
        320,
        720,
        1.0,
        boring_theme.tokens.bg,
        "slate-dark",
        ChromeStyle::Minimal,
    );
    let mut bot_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        bounds,
        &boring_theme,
        LeftRailRenderOptions::new(true),
        &mut bot_scene,
        &mut bot_hits,
    );
    assert!(!bot_scene
        .quads
        .iter()
        .any(|q| q.id == format!("session_tile_{first_id}")));
    let last_tile = bot_scene
        .quads
        .iter()
        .find(|q| q.id == format!("session_tile_{last_id}"))
        .ok_or("last session must be visible at max_scroll")?;
    assert!(
        last_tile.y >= list_rect.y - 1e-6 && last_tile.y + last_tile.height <= keybar_border.y,
        "last session tile ({}..{}) must stay clipped inside list_rect ({}..{}) above keybar ({})",
        last_tile.y,
        last_tile.y + last_tile.height,
        list_rect.y,
        list_rect.bottom(),
        keybar_border.y
    );

    // Every emitted session tile and folder header stays strictly clipped inside [list_rect.y, keybar_border.y].
    for quad in bot_scene
        .quads
        .iter()
        .filter(|q| q.kind == "session_item" || q.kind == "folder_header")
    {
        assert!(
            quad.y >= list_rect.y - 1e-6 && quad.y + quad.height <= keybar_border.y,
            "quad '{}' ({}..{}) leaked outside list bounds ({}..{})",
            quad.id,
            quad.y,
            quad.y + quad.height,
            list_rect.y,
            keybar_border.y
        );
    }

    // Scroll back up past 0: clamps cleanly to 0.0.
    let top = rail.scroll_by_px(-10_000.0, list_rect.height);
    assert_eq!(top, 0.0);
    assert_eq!(rail.scroll_offset_px(), 0.0);
    Ok(())
}

#[test]
fn ticket_479_open_session_kind_serde_and_registry_monograms() -> TestResult {
    use owo_ctl::agent_registry::{AgentManifest, AgentRegistry};
    use owo_mux::left_rail::{SessionItem, SessionLinkState, SessionStatus};
    use owo_mux::px_icon::{BuddyAccessory, BuddyHat};

    // 1. Flat-string serde roundtrip + legacy `"open_code"` + unknown future slugs never fail.
    let decoded_open_code: SessionKind = serde_json::from_str("\"open_code\"")?;
    assert_eq!(decoded_open_code, SessionKind::agent("opencode"));
    assert_eq!(serde_json::to_string(&decoded_open_code)?, "\"opencode\"");

    let decoded_future: SessionKind = serde_json::from_str("\"future_coder_9000\"")?;
    assert_eq!(decoded_future, SessionKind::agent("future_coder_9000"));
    assert_eq!(
        serde_json::to_string(&decoded_future)?,
        "\"future_coder_9000\""
    );

    assert_eq!(
        serde_json::from_str::<SessionKind>("\"shell\"")?,
        SessionKind::Shell
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"print\"")?,
        SessionKind::Print
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"kimi\"")?,
        SessionKind::agent("kimi")
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"grok\"")?,
        SessionKind::agent("grok")
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"pi\"")?,
        SessionKind::agent("pi")
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"print:x1c\"")?,
        SessionKind::Print
    );
    // Malformed / secret strings fall back cleanly to Shell so persisted workspaces never fail to load.
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"../evil\\n\"")?,
        SessionKind::Shell
    );
    assert_eq!(
        serde_json::from_str::<SessionKind>("\"sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456\"")?,
        SessionKind::Shell
    );

    // 2. Monograms via AgentRegistry fix `"opencode"` -> `"OPC"` (never `"OPE"`), plus kimi/grok/pi.
    let pi_manifest = AgentManifest {
        schema_version: 1,
        id: "pi".into(),
        name: "Pi Coding Agent".into(),
        short_label: Some("Pi".into()),
        monogram: Some("PI".into()),
        command: Some("pi".into()),
        args: Vec::new(),
        process_aliases: vec!["pi".into()],
        icon: Some("helper".into()),
        auth_provider: None,
        show_in_picker: true,
        effort_args: Default::default(),
        initial_prompt_mode: None,
    };
    let registry = AgentRegistry::from_manifests([pi_manifest]);

    let make_item = |id: &str, agent_type: &str, kind: SessionKind| SessionItem {
        id: id.into(),
        name: id.into(),
        folder: String::new(),
        host: "mbp".into(),
        workspace: "demo".into(),
        agent_type: agent_type.into(),
        kind,
        status: SessionStatus::Running,
        link_state: SessionLinkState::Connected,
        disconnected: false,
        ctx_pct: None,
        buddy_id: "neko".into(),
        hat: BuddyHat::None,
        accessory: BuddyAccessory::None,
        dynamic_title: None,
        title_pinned: false,
    };

    let opc = make_item("s-opc", "opencode", SessionKind::from_agent_type("opencode"));
    let kimi = make_item("s-kim", "kimi", SessionKind::from_agent_type("kimi"));
    let grok = make_item("s-gro", "grok", SessionKind::from_agent_type("grok"));
    let pi = make_item("s-pi", "pi", SessionKind::from_agent_type("pi"));
    let sh = make_item("s-sh", "shell", SessionKind::Shell);
    let prt = make_item("s-prt", "print", SessionKind::Print);

    assert_eq!(opc.monogram_with_registry(&registry), "OPC");
    assert_eq!(opc.monogram(), "OPC");
    assert_eq!(kimi.monogram_with_registry(&registry), "KIM");
    assert_eq!(grok.monogram_with_registry(&registry), "GRO");
    assert_eq!(pi.monogram_with_registry(&registry), "PI");
    assert_eq!(sh.monogram_with_registry(&registry), "SHE");
    assert_eq!(prt.monogram_with_registry(&registry), "PRT");

    // 3. Boring scene renders exact `"OPC"` / `"KIM"` / `"GRO"` / `"PI"` monograms.
    let mut rail = LeftRailState::live_local("shell", "mbp", "demo");
    rail.replace_sessions(
        Vec::new(),
        vec![opc, kimi, grok, pi],
        Some("s-pi"),
    );
    assert!(!rail.set_session_agent_profile("s-pi", "pi"));
    assert_eq!(
        rail.sessions().iter().find(|s| s.id == "s-pi").map(|s| &s.kind),
        Some(&SessionKind::agent("pi"))
    );

    let palettes = PaletteRegistry::new();
    let boring_theme = palettes.resolve("slate-dark");
    let mut boring_scene = RenderScene::new(
        308,
        900,
        1.0,
        boring_theme.tokens.bg,
        "clean-studio",
        ChromeStyle::Minimal,
    );
    let mut boring_hits = Vec::new();
    rail.append_v16_left_rail_scene(
        Rect::new(10.0, 10.0, 288.0, 860.0),
        &boring_theme,
        LeftRailRenderOptions::new(true).with_agent_registry(&registry),
        &mut boring_scene,
        &mut boring_hits,
    );
    for (sid, expected_mono) in [
        ("s-opc", "OPC"),
        ("s-kim", "KIM"),
        ("s-gro", "GRO"),
        ("s-pi", "PI"),
    ] {
        let mono_txt = boring_scene
            .texts
            .iter()
            .find(|t| t.id == format!("session_mono_{sid}"))
            .ok_or_else(|| format!("missing monogram text for {sid}"))?;
        assert_eq!(mono_txt.text, expected_mono);
    }
    Ok(())
}
