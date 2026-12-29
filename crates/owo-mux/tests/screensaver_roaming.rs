//! Integration & Metal offscreen proof tests for `#404`:
//! Buddy Screensaver window roaming, 5 dynamic layout-aware interactions, biome-dictated poof
//! transitions across all 10 Fun biome packs + custom fallback, low-power frame pacing, and
//! strict Fun/Boring + `Reduce Motion` + 0ms wake-to-input invariants.

mod common;

use std::path::PathBuf;

use owo_ctl::{CaptureRequest, InjectBatchParams, InjectEvent};
use owo_mux::{
    audio_queue::MockAudioBackend,
    biome_art,
    clock::{Clock, ManualClock},
    frame_pacing::FunAmbientState,
    left_rail::{SessionLinkState, SessionStatus},
    render_target::{MetalOffscreenTarget, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH},
    runtime_bridge::MuxRuntime,
    screensaver::{ScreensaverPhase, ScreensaverStopReason, ScreensaverTrigger},
    screensaver_roam::{RoamBehavior, RoamPhase, ROAM_BUDDY_SIZE, Z_SCREENSAVER_OVERLAY},
    shell::{compute_v16_layout, ShellInjectOutcome},
};
use owo_packs::HabitatPoofStyle;
use serde_json::Map;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn new_fun_runtime(
    clock: ManualClock,
    biome_id: &str,
) -> Result<
    MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>,
    Box<dyn std::error::Error>,
> {
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new(clock, target, MockAudioBackend::new())?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    rt.shell_mut().set_buddy_enabled(true);
    assert!(
        rt.shell_mut().select_biome(biome_id),
        "failed to select shipped biome '{biome_id}'"
    );
    rt.shell_mut().right_panel_mut().is_open = true;
    // Mark one session as NeedsAttention so PerchSessionCard has an active alert card.
    if let Some(sid) = rt
        .shell()
        .left_rail()
        .sessions()
        .first()
        .map(|s| s.id.clone())
    {
        rt.shell_mut().left_rail_mut().set_session_live_status(
            &sid,
            SessionStatus::NeedsAttention,
            SessionLinkState::default(),
            false,
        );
    }
    Ok(rt)
}

fn inject_events(
    rt: &mut MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>,
    events: Vec<InjectEvent>,
) -> Result<ShellInjectOutcome, Box<dyn std::error::Error>> {
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    };
    let outcome = rt.inject_in_viewport(&batch, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)?;
    Ok(outcome)
}

#[test]
fn all_10_shipped_biomes_register_bespoke_poof_and_custom_pack_falls_back_to_puff() -> TestResult {
    let clock = ManualClock::new(1_000);
    let rt = new_fun_runtime(clock, "ancient-temple")?;

    let expected = [
        ("ancient-temple", HabitatPoofStyle::Embers),
        ("sakura-shrine", HabitatPoofStyle::Petals),
        ("cyber-arcade", HabitatPoofStyle::Glitch),
        ("deep-ocean", HabitatPoofStyle::Bubbles),
        ("space", HabitatPoofStyle::Starlight),
        ("christmas", HabitatPoofStyle::Snowflakes),
        ("halloween", HabitatPoofStyle::Ectoplasm),
        ("cozy-studio", HabitatPoofStyle::Sparks),
        ("enchanted-forest", HabitatPoofStyle::Spores),
        ("fourth-of-july", HabitatPoofStyle::Fireworks),
    ];
    for (biome_id, style) in expected {
        let art = rt.shell().biome_art(biome_id);
        assert_eq!(
            biome_art::biome_poof_style(art),
            style,
            "{biome_id}: poof style mismatch"
        );
        let dur = biome_art::biome_poof_duration_ms(art);
        assert!(
            (280..=360).contains(&dur),
            "{biome_id}: duration_ms {dur} outside 280..=360"
        );
    }

    // Custom/unloaded biome omits poof -> clean palette-tinted Puff fallback.
    assert_eq!(
        biome_art::biome_poof_style(rt.shell().biome_art("custom-pack-no-poof")),
        HabitatPoofStyle::Puff
    );
    assert_eq!(
        biome_art::biome_poof_duration_ms(rt.shell().biome_art("custom-pack-no-poof")),
        biome_art::DEFAULT_POOF_DURATION_MS
    );
    Ok(())
}

#[test]
fn screensaver_roaming_entry_exit_poof_no_duplication_zero_ms_wake_and_fun_boring_parity(
) -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut rt = new_fun_runtime(clock.clone(), "ancient-temple")?;

    // Baseline Minimal canonical_rects for strict parity comparison.
    assert!(rt.shell_mut().select_biome("slate-dark"));
    let (boring_scene, boring_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        !boring_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("screensaver_buddy")),
        "Minimal biome must emit zero screensaver buddy sprites"
    );
    assert!(
        !boring_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof")),
        "Minimal biome must emit zero screensaver poof quads"
    );

    // Switch back to Pixel biome and prime live hit rects.
    assert!(rt.shell_mut().select_biome("ancient-temple"));
    let (idle_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        idle_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Idle Fun scene must show Buddy in habitat diorama"
    );

    // Start Screensaver -> EntryPoof immediately active at 60 Hz burst.
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    assert!(matches!(
        rt.shell().screensaver_roam().phase(),
        RoamPhase::EntryPoof { .. }
    ));
    assert_eq!(
        rt.shell().screensaver_roam_pacing(clock.now_ms()),
        Some(FunAmbientState::ScreensaverBurst)
    );

    // 1. EntryPoof vanish stage (+40ms / 12.5%): smoke puff at habitat while habitat Buddy still visible.
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 40 }])?;
    let (entry_vanish, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        entry_vanish
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_entry_habitat_smoke_")),
        "EntryPoof vanish stage must render crisp smoke-puff cloud at habitat origin"
    );
    assert!(
        entry_vanish
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy remains visible before vanish cutover (25%)"
    );
    assert!(
        !entry_vanish
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "Roaming buddy must not appear during vanish stage (no duplication)"
    );

    // 2. EntryPoof brief hidden beat (+160ms total / 50%): neither habitat nor roaming Buddy visible!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 120 }])?;
    let (entry_hidden, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        !entry_hidden
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy must be hidden during brief hidden beat"
    );
    assert!(
        !entry_hidden
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "Roaming buddy must stay hidden during brief hidden beat (no mid-air flight)"
    );

    // 3. EntryPoof reappear stage (+250ms total / 78%): smoke puff + Buddy materialized at landing!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 90 }])?;
    let (entry_reappear, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        entry_reappear
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_entry_land_smoke_")),
        "EntryPoof reappear stage must render smoke-puff cloud at destination"
    );
    assert!(
        entry_reappear
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite" && s.z_layer == Z_SCREENSAVER_OVERLAY),
        "EntryPoof reappear stage (>= 72%) must draw Buddy on screensaver overlay at destination"
    );
    assert!(
        !entry_reappear
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy must remain hidden when roaming Buddy reappears (no duplication)"
    );

    // Advance past EntryPoof (total 360ms): Buddy is calmly roaming at 20 Hz!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 110 }])?;
    let (roam_scene, roam_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Roaming);
    assert_eq!(
        rt.shell().screensaver_roam_pacing(clock.now_ms()),
        Some(FunAmbientState::ScreensaverRoam)
    );
    assert!(
        roam_scene
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "Roaming scene must draw screensaver_buddy_sprite"
    );
    assert!(
        !roam_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Buddy must never be duplicated in habitat during roaming"
    );
    assert!(
        !roam_scene
            .quads
            .iter()
            .any(|q| q.id == "buddy_ambient_sprite" || q.id == "habitat_buddy_shadow"),
        "Habitat buddy fallback quad and shadow must be hidden during roaming"
    );
    // Strict Fun/Boring layout identity: roaming emits zero hit_rects, canonical_rects match bit-for-bit.
    assert_eq!(
        roam_rects, boring_rects,
        "Fun roaming canonical_rects must match Boring canonical_rects bit-for-bit"
    );

    // Small <= 2px mouse jitter must NOT stop Screensaver or roaming.
    inject_events(
        &mut rt,
        vec![
            InjectEvent::PointerMove { x: 500.0, y: 400.0 },
            InjectEvent::PointerMove { x: 501.4, y: 401.0 },
        ],
    )?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Active);
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Roaming);

    // Cycle through all 5 dynamic layout-aware behaviors via deterministic AdvanceMs.
    let mut saw_walk = false;
    let mut saw_cursor = false;
    let mut saw_card = false;
    let mut saw_right = false;
    let mut saw_antic = false;
    for _ in 0..8 {
        match rt.shell().screensaver_roam().behavior() {
            Some(RoamBehavior::WalkLedge { .. }) => saw_walk = true,
            Some(RoamBehavior::InspectCursor { .. }) => saw_cursor = true,
            Some(RoamBehavior::PerchSessionCard { .. }) => saw_card = true,
            Some(RoamBehavior::PeekRightPanel { .. }) => saw_right = true,
            Some(RoamBehavior::IdleAntic { .. }) => saw_antic = true,
            None => {}
        }
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 5_500 }])?;
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    }
    assert!(
        saw_walk && saw_cursor && saw_card && saw_right && saw_antic,
        "expected all 5 behaviors (walk={saw_walk}, cursor={saw_cursor}, card={saw_card}, right={saw_right}, antic={saw_antic})"
    );

    // 0ms wake on human keypress: input reaches shell immediately AND ExitPoof vanish -> hidden -> reappear starts!
    let wake_outcome = inject_events(
        &mut rt,
        vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::AdvanceMs { ms: 40 },
        ],
    )?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Inactive);
    // Input was NOT blocked (0ms): ⌘K opened Command Palette immediately!
    assert!(
        wake_outcome.command_palette_open,
        "Human keypress must pass through in 0ms without being swallowed by Screensaver"
    );
    assert!(matches!(
        rt.shell().screensaver_roam().phase(),
        RoamPhase::ExitPoof { .. }
    ));
    let (exit_vanish, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        exit_vanish
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_roam_smoke_")),
        "ExitPoof vanish stage must render smoke puff at Buddy's last roaming position"
    );
    assert!(
        !exit_vanish
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy must stay hidden during ExitPoof vanish stage"
    );

    // ExitPoof hidden beat (+160ms total / 50%): zero Buddy sprites visible.
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 120 }])?;
    let (exit_hidden, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        !exit_hidden
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "Roaming buddy must vanish during ExitPoof hidden beat"
    );
    assert!(
        !exit_hidden
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy must stay hidden during ExitPoof hidden beat"
    );

    // ExitPoof reappear stage (+250ms total / 78%): smoke puff + Buddy restored in habitat!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 90 }])?;
    let (exit_reappear, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        exit_reappear
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_habitat_smoke_")),
        "ExitPoof reappear stage must render smoke puff inside habitat diorama"
    );
    assert!(
        exit_reappear
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "ExitPoof reappear stage (>= 72%) must restore Buddy in habitat diorama"
    );
    assert!(
        !exit_reappear
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "Roaming buddy must stay hidden during ExitPoof reappear stage (no duplication)"
    );

    // Finish ExitPoof -> Dormant and Buddy is back inside habitat diorama!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 110 }])?;
    let (done_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Dormant);
    assert!(
        done_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "After ExitPoof finishes, Buddy must be restored in habitat diorama"
    );
    assert!(
        !done_scene
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite"),
        "After ExitPoof finishes, roaming buddy sprite must be gone"
    );

    Ok(())
}

#[test]
fn streaming_output_keeps_buddy_clear_of_cursor_and_reduce_motion_pauses_roaming_independently(
) -> TestResult {
    let clock = ManualClock::new(20_000);
    let mut rt = new_fun_runtime(clock.clone(), "halloween")?;
    let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;

    // Feed terminal lines so cursor sits near the middle/bottom of the viewport and mark streaming active.
    let mut lines = String::new();
    for i in 0..24 {
        lines.push_str(&format!("agent output line {i:02}\r\n"));
    }
    rt.shell_mut()
        .terminal_mut()
        .feed_framed_bytes(lines.as_bytes())?;
    rt.shell_mut().record_pty_output_activity(clock.now_ms());

    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 350 }])?;
    let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;

    // Keep streaming fresh across behavior transitions and verify InspectCursor stays >= 3 lines clear.
    let layout = compute_v16_layout(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        rt.shell().right_panel().is_open,
    );
    let [cx, cy, cw, ch] = layout.terminal;
    let term_pane = owo_mux::render_target::Rect::new(cx, cy, cw, ch);
    let cursor = rt
        .shell()
        .terminal()
        .surface()
        .cursor_viewport_rect_in_rect(rt.shell().terminal().grid_content_rect(term_pane))
        .ok_or("expected visible terminal cursor rect")?;
    let line_h = rt.shell().terminal().surface().cell_metrics().line_height;

    let mut inspected_safely = false;
    for _ in 0..8 {
        rt.shell_mut().record_pty_output_activity(clock.now_ms());
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
        if let Some(RoamBehavior::InspectCursor {
            target_y,
            safe_streaming_perch,
            ..
        }) = rt.shell().screensaver_roam().behavior()
        {
            assert!(safe_streaming_perch);
            assert!(
                target_y + ROAM_BUDDY_SIZE <= cursor.y - 3.0 * line_h + 0.01,
                "Buddy must clear bottom 3 lines of streaming cursor"
            );
            inspected_safely = true;
            break;
        }
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 5_500 }])?;
    }
    assert!(
        inspected_safely,
        "expected InspectCursor to honor Q8 streaming cursor clearance"
    );

    // Halloween poof must emit bat sprites via `rooms.habitat_diorama.poof.asset`.
    let _ = rt.stop_screensaver(ScreensaverStopReason::Manual);
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 120 }])?;
    let (hw_exit, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        hw_exit
            .sprites
            .iter()
            .any(|s| s.id.starts_with("screensaver_poof_exit_roam_asset_")),
        "Halloween poof must render bat sprites from poof.asset"
    );

    // Reduce Motion drops roaming to 0 fps (`Dormant`) while #403 display assertion stays desired!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 300 }])?;
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 350 }])?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Roaming);
    assert!(rt.screensaver().display_assertion_desired());

    rt.shell_mut().set_reduce_motion(true, clock.now_ms());
    let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Dormant);
    assert_eq!(rt.shell().screensaver_roam_pacing(clock.now_ms()), None);
    assert!(
        rt.screensaver().display_assertion_desired(),
        "Reduce Motion must pause animation to 0 fps without breaking #403 caffeine policy"
    );

    // Host wake ratchet: start_screensaver and stop_screensaver must wake a parked/2Hz live window.
    let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wakes_cb = std::sync::Arc::clone(&wakes);
    rt.set_host_wake_callback(std::sync::Arc::new(move || {
        wakes_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    rt.shell_mut().set_reduce_motion(false, clock.now_ms());
    let _ = rt.stop_screensaver(ScreensaverStopReason::Manual);
    let after_stop = wakes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        after_stop >= 1,
        "stop_screensaver must wake live host for ExitPoof"
    );
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    let after_start = wakes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        after_start > after_stop,
        "start_screensaver must wake live host for EntryPoof"
    );

    Ok(())
}

#[test]
fn screensaver_poof_teleport_has_zero_mid_air_flight_across_entry_relocation_and_exit() -> TestResult
{
    let clock = ManualClock::new(30_000);
    let mut rt = new_fun_runtime(clock, "ancient-temple")?;
    let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;

    let buddy_counts = |scene: &owo_mux::render_target::RenderScene| -> (usize, usize) {
        let hab = scene
            .sprites
            .iter()
            .filter(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite")
            .count();
        let roam = scene
            .sprites
            .iter()
            .filter(|s| s.id == "screensaver_buddy_sprite")
            .count();
        (hab, roam)
    };

    // 1. EntryPoof sampled every 16ms: zero mid-air positions, <= 1 Buddy, vanish -> hidden -> reappear.
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    let RoamPhase::EntryPoof { landing_pos, .. } = rt.shell().screensaver_roam().phase() else {
        return Err("expected EntryPoof after start_screensaver".into());
    };
    let mut saw_entry_vanish = false;
    let mut saw_entry_hidden = false;
    let mut saw_entry_reappear = false;
    for _ in 0..22 {
        let (scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
        let (hab, roam) = buddy_counts(&scene);
        assert!(
            hab + roam <= 1,
            "Buddy duplicated during EntryPoof: hab={hab}, roam={roam}"
        );
        let has_vanish = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_entry_habitat_smoke_"));
        let has_reappear = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_entry_land_smoke_"));
        assert!(
            !(has_vanish && has_reappear),
            "EntryPoof vanish and reappear smoke must not overlap"
        );
        if has_vanish {
            assert!(
                !saw_entry_reappear,
                "EntryPoof vanish must precede reappear"
            );
            saw_entry_vanish = true;
        }
        if hab == 0 && roam == 0 && !has_vanish && !has_reappear {
            assert!(
                saw_entry_vanish && !saw_entry_reappear,
                "EntryPoof hidden beat must sit between vanish and reappear"
            );
            saw_entry_hidden = true;
        }
        if has_reappear {
            assert!(saw_entry_vanish, "EntryPoof reappear must follow vanish");
            saw_entry_reappear = true;
        }
        if let Some(spr) = scene
            .sprites
            .iter()
            .find(|s| s.id == "screensaver_buddy_sprite")
        {
            let dx = (spr.x - landing_pos.0.round()).abs();
            let dy = (spr.y - landing_pos.1.round()).abs();
            assert!(
                dx <= 1.0 && dy <= 1.0,
                "EntryPoof rendered Buddy mid-air at ({}, {}), expected landing {:?}",
                spr.x,
                spr.y,
                landing_pos
            );
        }
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 16 }])?;
    }
    assert!(
        saw_entry_vanish && saw_entry_hidden && saw_entry_reappear,
        "EntryPoof missing stage (vanish={saw_entry_vanish}, hidden={saw_entry_hidden}, reappear={saw_entry_reappear})"
    );
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Roaming);

    // 2. Inter-spot relocation during Roaming: advance to behavior boundary and verify vanish ->
    //    hidden -> reappear with ZERO mid-air flying arc positions!
    let mut saw_move_vanish = false;
    let mut saw_move_hidden = false;
    let mut saw_move_reappear = false;
    let mut observed_move_positions: Vec<(f64, f64)> = Vec::new();
    let mut in_move_window = false;
    // Step in 16ms increments until a spot-to-spot poof teleport completes.
    for _ in 0..420 {
        let (scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
        let (hab, roam) = buddy_counts(&scene);
        assert!(
            hab == 0 && roam <= 1,
            "Buddy duplicated during Roaming: hab={hab}, roam={roam}"
        );
        let has_from = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_move_from_smoke_"));
        let has_to = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_move_to_smoke_"));
        assert!(
            !(has_from && has_to),
            "Inter-spot vanish and reappear smoke must not overlap"
        );
        if has_from {
            in_move_window = true;
            saw_move_vanish = true;
        }
        if in_move_window {
            if roam == 0 && !has_from && !has_to {
                assert!(
                    saw_move_vanish && !saw_move_reappear,
                    "Inter-spot hidden beat must sit between vanish and reappear"
                );
                saw_move_hidden = true;
            } else if let Some(spr) = scene
                .sprites
                .iter()
                .find(|s| s.id == "screensaver_buddy_sprite")
            {
                let pt = (spr.x, spr.y);
                if !observed_move_positions.contains(&pt) {
                    observed_move_positions.push(pt);
                }
            }
            if has_to {
                assert!(saw_move_vanish, "Inter-spot reappear must follow vanish");
                saw_move_reappear = true;
            }
            if saw_move_reappear && !has_to && roam == 1 {
                break;
            }
        }
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 16 }])?;
    }
    assert!(
        saw_move_vanish && saw_move_hidden && saw_move_reappear,
        "Inter-spot relocation missing poof stage (vanish={saw_move_vanish}, hidden={saw_move_hidden}, reappear={saw_move_reappear})"
    );
    assert!(
        observed_move_positions.len() <= 2,
        "Inter-spot relocation must ONLY render Buddy at origin or destination (never mid-air arc); saw {:?}",
        observed_move_positions
    );

    // 3. ExitPoof sampled every 16ms: vanish -> hidden -> reappear in habitat, <= 1 Buddy, zero mid-air.
    let (pre_exit_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    let last_roam_pos = pre_exit_scene
        .sprites
        .iter()
        .find(|s| s.id == "screensaver_buddy_sprite")
        .map(|s| (s.x, s.y))
        .ok_or("expected roaming Buddy before stop_screensaver")?;
    let _ = rt.stop_screensaver(ScreensaverStopReason::Manual);

    let mut saw_exit_vanish = false;
    let mut saw_exit_hidden = false;
    let mut saw_exit_reappear = false;
    for _ in 0..24 {
        let (scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
        let (hab, roam) = buddy_counts(&scene);
        assert!(
            hab + roam <= 1,
            "Buddy duplicated during ExitPoof: hab={hab}, roam={roam}"
        );
        let has_vanish = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_roam_smoke_"));
        let has_reappear = scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_habitat_smoke_"));
        assert!(
            !(has_vanish && has_reappear),
            "ExitPoof vanish and reappear smoke must not overlap"
        );
        if has_vanish {
            assert!(!saw_exit_reappear, "ExitPoof vanish must precede reappear");
            saw_exit_vanish = true;
        }
        if hab == 0 && roam == 0 && !has_vanish && !has_reappear {
            assert!(
                saw_exit_vanish && !saw_exit_reappear,
                "ExitPoof hidden beat must sit between vanish and reappear"
            );
            saw_exit_hidden = true;
        }
        if has_reappear {
            assert!(saw_exit_vanish, "ExitPoof reappear must follow vanish");
            saw_exit_reappear = true;
        }
        if let Some(spr) = scene
            .sprites
            .iter()
            .find(|s| s.id == "screensaver_buddy_sprite")
        {
            assert!(
                (spr.x - last_roam_pos.0).abs() <= 2.0 && (spr.y - last_roam_pos.1).abs() <= 6.0,
                "ExitPoof moved Buddy mid-air to ({}, {}) away from last roam pos {:?}",
                spr.x,
                spr.y,
                last_roam_pos
            );
        }
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 16 }])?;
    }
    assert!(
        saw_exit_vanish && saw_exit_hidden && saw_exit_reappear,
        "ExitPoof missing stage (vanish={saw_exit_vanish}, hidden={saw_exit_hidden}, reappear={saw_exit_reappear})"
    );
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Dormant);
    Ok(())
}

#[test]
fn metal_capture_proof_frames_across_biomes_and_boring_mode() -> TestResult {
    let custom_out = std::env::var_os("OWO_PROOF_446_OUT_DIR")
        .or_else(|| std::env::var_os("OWO_PROOF_404_OUT_DIR"))
        .map(PathBuf::from);
    let tmp_dir = if let Some(dir) = custom_out {
        std::fs::create_dir_all(&dir)?;
        (dir, false)
    } else {
        let p = std::env::temp_dir().join(format!("owo-404-proof-{}", std::process::id()));
        std::fs::create_dir_all(&p)?;
        (p, true)
    };
    let out_dir = &tmp_dir.0;
    let isolated_owo_home = out_dir.join("owo-home");

    let capture_to = |rt: &mut MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>,
                      name: &str|
     -> Result<owo_ctl::CaptureResult, Box<dyn std::error::Error>> {
        let out_path = out_dir.join(name);
        let res = rt.capture(&CaptureRequest {
            surface: Some("mux".into()),
            out_path: Some(out_path.to_string_lossy().into_owned()),
            width: Some(DEFAULT_CAPTURE_WIDTH),
            height: Some(DEFAULT_CAPTURE_HEIGHT),
            scale: Some(1.0),
            include_layout_rects: false,
            host_id: None,
            extra: Map::new(),
        })?;
        assert!(
            out_path.is_file(),
            "expected captured PNG at {}",
            out_path.display()
        );
        Ok(res)
    };

    let biomes = [
        ("ancient-temple", "temple"),
        ("sakura-shrine", "sakura"),
        ("cyber-arcade", "arcade"),
        ("halloween", "halloween"),
    ];
    let full_storyboard = std::env::var_os("OWO_PROOF_446_OUT_DIR").is_some();
    for (biome_id, slug) in biomes {
        let clock = ManualClock::new(50_000);
        let mut rt = new_fun_runtime(clock, biome_id)?.with_owo_home(isolated_owo_home.clone());
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let dur = biome_art::biome_poof_duration_ms(rt.shell().biome_art(biome_id));
        let t_vanish = dur * 28 / 100;
        let t_hidden = dur * 50 / 100;
        let t_reappear = dur * 78 / 100;
        let _ = rt.start_screensaver(ScreensaverTrigger::Manual);

        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: t_vanish }])?;
        let entry_vanish_res = capture_to(&mut rt, &format!("446_{slug}_entry_vanish_poof.png"))?;
        assert_eq!(entry_vanish_res.width, DEFAULT_CAPTURE_WIDTH);

        if full_storyboard {
            inject_events(
                &mut rt,
                vec![InjectEvent::AdvanceMs {
                    ms: t_hidden.saturating_sub(t_vanish),
                }],
            )?;
            let entry_hidden_res =
                capture_to(&mut rt, &format!("446_{slug}_entry_hidden_beat.png"))?;
            assert_eq!(entry_hidden_res.width, DEFAULT_CAPTURE_WIDTH);

            inject_events(
                &mut rt,
                vec![InjectEvent::AdvanceMs {
                    ms: t_reappear.saturating_sub(t_hidden),
                }],
            )?;
            let entry_reappear_res =
                capture_to(&mut rt, &format!("446_{slug}_entry_reappear_poof.png"))?;
            assert_eq!(entry_reappear_res.width, DEFAULT_CAPTURE_WIDTH);
            inject_events(
                &mut rt,
                vec![InjectEvent::AdvanceMs {
                    ms: dur.saturating_sub(t_reappear) + 40,
                }],
            )?;
        } else {
            inject_events(
                &mut rt,
                vec![InjectEvent::AdvanceMs {
                    ms: dur.saturating_sub(t_vanish) + 40,
                }],
            )?;
        }

        // Advance into Roaming + next interaction so Buddy is visibly roaming across the canvas!
        if slug == "temple" || slug == "sakura" {
            inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 5_600 }])?;
        }
        let roam_res = capture_to(&mut rt, &format!("446_{slug}_roaming.png"))?;
        assert_eq!(roam_res.width, DEFAULT_CAPTURE_WIDTH);

        let _ = rt.stop_screensaver(ScreensaverStopReason::HumanInput);
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: t_vanish }])?;
        let exit_res = capture_to(&mut rt, &format!("446_{slug}_exit_vanish_poof.png"))?;
        assert_eq!(exit_res.width, DEFAULT_CAPTURE_WIDTH);
        if full_storyboard {
            inject_events(
                &mut rt,
                vec![InjectEvent::AdvanceMs {
                    ms: t_reappear.saturating_sub(t_vanish),
                }],
            )?;
            let exit_reappear_res =
                capture_to(&mut rt, &format!("446_{slug}_exit_reappear_poof.png"))?;
            assert_eq!(exit_reappear_res.width, DEFAULT_CAPTURE_WIDTH);
        }
    }

    // Minimal biome zero-roaming Metal proof capture.
    let clock = ManualClock::new(60_000);
    let mut rt = new_fun_runtime(clock, "ancient-temple")?;
    assert!(rt.shell_mut().select_biome("slate-dark"));
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 400 }])?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Dormant);
    let boring_res = capture_to(&mut rt, "446_boring_zero_roaming.png")?;
    assert_eq!(boring_res.display_mode, "boring");

    if tmp_dir.1 {
        let _ = std::fs::remove_dir_all(out_dir);
    }
    Ok(())
}
