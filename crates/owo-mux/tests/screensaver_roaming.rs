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
    DisplayMode,
};
use owo_packs::HabitatPoofStyle;
use serde_json::Map;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn new_fun_runtime(
    clock: ManualClock,
    biome_id: &str,
) -> Result<MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>, Box<dyn std::error::Error>>
{
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new(clock, target, MockAudioBackend::new(), true)?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    rt.shell_mut().set_display_mode(DisplayMode::Fun);
    rt.shell_mut().set_buddy_enabled(true);
    assert!(
        rt.shell_mut().select_fun_biome(biome_id),
        "failed to select shipped biome '{biome_id}'"
    );
    rt.shell_mut().right_panel_mut().is_open = true;
    // Mark one session as NeedsAttention so PerchSessionCard has an active alert card.
    if let Some(sid) = rt.shell().left_rail().sessions().first().map(|s| s.id.clone()) {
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
    let _rt = new_fun_runtime(clock, "ancient-temple")?;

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
        assert_eq!(
            biome_art::biome_poof_style(biome_id),
            style,
            "{biome_id}: poof style mismatch"
        );
        let dur = biome_art::biome_poof_duration_ms(biome_id);
        assert!(
            (280..=360).contains(&dur),
            "{biome_id}: duration_ms {dur} outside 280..=360"
        );
    }

    // Custom/unloaded biome omits poof -> clean palette-tinted Puff fallback.
    assert_eq!(
        biome_art::biome_poof_style("custom-pack-no-poof"),
        HabitatPoofStyle::Puff
    );
    assert_eq!(
        biome_art::biome_poof_duration_ms("custom-pack-no-poof"),
        biome_art::DEFAULT_POOF_DURATION_MS
    );
    Ok(())
}

#[test]
fn screensaver_roaming_entry_exit_poof_no_duplication_zero_ms_wake_and_fun_boring_parity(
) -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut rt = new_fun_runtime(clock.clone(), "ancient-temple")?;

    // Baseline Boring canonical_rects for strict parity comparison.
    rt.shell_mut().set_display_mode(DisplayMode::Boring);
    let (boring_scene, boring_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        !boring_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("screensaver_buddy")),
        "Boring mode must emit zero screensaver buddy sprites"
    );
    assert!(
        !boring_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof")),
        "Boring mode must emit zero screensaver poof quads"
    );

    // Switch back to Fun mode and prime live hit rects.
    rt.shell_mut().set_display_mode(DisplayMode::Fun);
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

    // Advance halfway through EntryPoof (160ms): poof particles visible & habitat buddy hidden.
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 160 }])?;
    let (entry_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        entry_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_entry_habitat")),
        "EntryPoof must render biome poof particles at habitat origin"
    );
    assert!(
        entry_scene
            .sprites
            .iter()
            .any(|s| s.id == "screensaver_buddy_sprite" && s.z_layer == Z_SCREENSAVER_OVERLAY),
        "EntryPoof past 35% must draw hopping Buddy on screensaver overlay"
    );
    assert!(
        !entry_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"),
        "Habitat buddy must be hidden when roaming Buddy is on canvas (no duplication)"
    );

    // Advance past EntryPoof (total 360ms): Buddy is calmly roaming at 20 Hz!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 200 }])?;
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

    // 0ms wake on human keypress: input reaches shell immediately AND simultaneous ExitPoof starts!
    let wake_outcome = inject_events(
        &mut rt,
        vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::AdvanceMs { ms: 100 },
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
    let (exit_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0)?;
    assert!(
        exit_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_roam")),
        "ExitPoof must animate simultaneously at Buddy's last roaming position"
    );
    assert!(
        exit_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("screensaver_poof_exit_habitat")),
        "ExitPoof must animate simultaneously back inside the habitat diorama"
    );

    // Finish ExitPoof -> Dormant and Buddy is back inside habitat diorama!
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 260 }])?;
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
        .cursor_viewport_rect(term_pane)
        .ok_or("expected visible terminal cursor rect")?;
    let line_h = rt.shell().terminal().cell_metrics().line_height;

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
    assert!(after_stop >= 1, "stop_screensaver must wake live host for ExitPoof");
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    let after_start = wakes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        after_start > after_stop,
        "start_screensaver must wake live host for EntryPoof"
    );

    Ok(())
}

#[test]
fn metal_capture_proof_frames_across_biomes_and_boring_mode() -> TestResult {
    let custom_out = std::env::var_os("OWO_PROOF_404_OUT_DIR").map(PathBuf::from);
    let tmp_dir = if let Some(dir) = custom_out {
        std::fs::create_dir_all(&dir)?;
        (dir, false)
    } else {
        let p = std::env::temp_dir().join(format!("owo-404-proof-{}", std::process::id()));
        std::fs::create_dir_all(&p)?;
        (p, true)
    };
    let out_dir = &tmp_dir.0;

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
        assert!(out_path.is_file(), "expected captured PNG at {}", out_path.display());
        Ok(res)
    };

    let biomes = [
        ("ancient-temple", "temple"),
        ("sakura-shrine", "sakura"),
        ("cyber-arcade", "arcade"),
        ("halloween", "halloween"),
    ];
    for (biome_id, slug) in biomes {
        let clock = ManualClock::new(50_000);
        let mut rt = new_fun_runtime(clock, biome_id)?;
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let _ = rt.start_screensaver(ScreensaverTrigger::Manual);

        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 160 }])?;
        let entry_res = capture_to(&mut rt, &format!("404_{slug}_entry_poof.png"))?;
        assert_eq!(entry_res.width, DEFAULT_CAPTURE_WIDTH);

        // Advance into Roaming + next interaction so Buddy is visibly roaming across the canvas!
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 240 }])?;
        if slug == "temple" || slug == "sakura" {
            inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 5_600 }])?;
        }
        let roam_res = capture_to(&mut rt, &format!("404_{slug}_roaming.png"))?;
        assert_eq!(roam_res.width, DEFAULT_CAPTURE_WIDTH);

        let _ = rt.stop_screensaver(ScreensaverStopReason::HumanInput);
        inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 110 }])?;
        let exit_res = capture_to(&mut rt, &format!("404_{slug}_exit_poof.png"))?;
        assert_eq!(exit_res.width, DEFAULT_CAPTURE_WIDTH);
    }

    // Boring mode zero-roaming Metal proof capture.
    let clock = ManualClock::new(60_000);
    let mut rt = new_fun_runtime(clock, "ancient-temple")?;
    rt.shell_mut().set_display_mode(DisplayMode::Boring);
    let _ = rt.start_screensaver(ScreensaverTrigger::Manual);
    inject_events(&mut rt, vec![InjectEvent::AdvanceMs { ms: 400 }])?;
    assert_eq!(rt.shell().screensaver_roam().phase(), RoamPhase::Dormant);
    let boring_res = capture_to(&mut rt, "404_boring_zero_roaming.png")?;
    assert_eq!(boring_res.display_mode, "boring");

    if tmp_dir.1 {
        let _ = std::fs::remove_dir_all(out_dir);
    }
    Ok(())
}
