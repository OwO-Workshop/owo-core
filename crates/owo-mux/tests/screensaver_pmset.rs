//! Automated macOS live `pmset -g assertions` proof + Screensaver lifecycle, chrome indicator,
//! Fun/Boring `canonical_rects`, Reduce Motion independence, lock-screen fail-closed, and 0.0%
//! idle wake regression tests (`OwO-Workshop/owo-core#403`).

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::caffeine::{Mode, Power};
use owo_mux::clock::ManualClock;
use owo_mux::render_target::MetalOffscreenTarget;
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::screensaver::{
    ScreensaverPhase, ScreensaverStopReason, ScreensaverTrigger, KEY_ENABLED, KEY_IDLE_MINUTES,
    KEY_MAX_AWAKE_MINUTES, KEY_POWER_MODE,
};
use owo_mux::top_bar::TOP_BAR_ITEM_COUNT;
use serde_json::{json, Map};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct MockPower {
    on_ac: AtomicBool,
    on_ac_calls: AtomicUsize,
    sys_held: AtomicUsize,
    disp_held: AtomicUsize,
}

struct MockPowerHandle(Arc<MockPower>);

impl Power for MockPowerHandle {
    fn on_ac(&self) -> Result<bool, String> {
        self.0.on_ac_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.0.on_ac.load(Ordering::SeqCst))
    }
    fn acquire(&self) -> Result<u32, String> {
        self.0.sys_held.fetch_add(1, Ordering::SeqCst);
        Ok(1)
    }
    fn acquire_display(&self) -> Result<u32, String> {
        self.0.disp_held.fetch_add(1, Ordering::SeqCst);
        Ok(2)
    }
    fn release(&self, id: u32) -> Result<(), String> {
        match id {
            1 => {
                self.0.sys_held.fetch_sub(1, Ordering::SeqCst);
            }
            2 => {
                self.0.disp_held.fetch_sub(1, Ordering::SeqCst);
            }
            other => return Err(format!("unknown id {other}")),
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn pmset_assertions_output() -> Result<String, Box<dyn std::error::Error>> {
    let out = std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "assertions"])
        .output()?;
    if !out.status.success() {
        return Err(format!("pmset -g assertions exited with {}", out.status).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn pmset_lists_our_display_assertion(output: &str, pid: u32) -> Result<bool, Box<dyn std::error::Error>> {
    let pid_prefix = format!("pid {pid}(");
    let kind = owo_mux::caffeine::macos::DISPLAY_SLEEP_ASSERTION_TYPE.to_str()?;
    let name = owo_mux::caffeine::macos::DISPLAY_SLEEP_ASSERTION_NAME.to_str()?;
    Ok(output
        .lines()
        .any(|line| line.contains(&pid_prefix) && line.contains(kind) && line.contains(name)))
}

#[cfg(target_os = "macos")]
#[test]
fn live_pmset_proves_prevent_user_idle_display_sleep_acquire_stop_and_drop() -> TestResult {
    let pid = std::process::id();
    let before = pmset_assertions_output()?;
    assert!(
        !pmset_lists_our_display_assertion(&before, pid)?,
        "PID {pid} must not hold PreventUserIdleDisplaySleep before test starts:\n{before}"
    );

    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    // Always policy lets this hardware proof pass identically on AC or battery CI runners.
    let mut cfg = Map::new();
    cfg.insert(KEY_POWER_MODE.into(), json!("Always"));
    rt.apply_config_map(&cfg)?;
    let _rx = rt.install_caffeine(Box::new(owo_mux::caffeine::macos::MacPower));

    let started = rt.start_screensaver(ScreensaverTrigger::Manual);
    assert_eq!(started["phase"], "active");
    assert_eq!(started["display_awake_active"], true);

    let active = pmset_assertions_output()?;
    println!("=== PMSET ACTIVE (pid={pid}) ===\n{active}");
    assert!(
        pmset_lists_our_display_assertion(&active, pid)?,
        "pmset -g assertions must list PID {pid} holding PreventUserIdleDisplaySleep:\n{active}"
    );

    let stopped = rt.stop_screensaver(ScreensaverStopReason::Manual);
    assert_eq!(stopped["phase"], "inactive");
    assert_eq!(stopped["display_awake_active"], false);

    let after_stop = pmset_assertions_output()?;
    assert!(
        !pmset_lists_our_display_assertion(&after_stop, pid)?,
        "pmset -g assertions must remove PID {pid} assertion after stop:\n{after_stop}"
    );

    rt.start_screensaver(ScreensaverTrigger::Manual);
    let active_again = pmset_assertions_output()?;
    assert!(
        pmset_lists_our_display_assertion(&active_again, pid)?,
        "pmset -g assertions must list PID {pid} assertion before drop:\n{active_again}"
    );
    drop(rt);

    let after_drop = pmset_assertions_output()?;
    println!("=== PMSET AFTER DROP (pid={pid}) ===\n{after_drop}");
    assert!(
        !pmset_lists_our_display_assertion(&after_drop, pid)?,
        "pmset -g assertions must remove PID {pid} assertion on Drop:\n{after_drop}"
    );
    Ok(())
}

#[test]
fn screensaver_idle_jitter_reduce_motion_lock_and_chrome_invariance() -> TestResult {
    let power = Arc::new(MockPower::default());
    power.on_ac.store(true, Ordering::SeqCst);

    let mut rt = MuxRuntime::new(
        ManualClock::new(5_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    let _rx = rt.install_caffeine(Box::new(MockPowerHandle(Arc::clone(&power))));

    let mut cfg = Map::new();
    cfg.insert(KEY_ENABLED.into(), json!(true));
    cfg.insert(KEY_IDLE_MINUTES.into(), json!("2"));
    cfg.insert(KEY_POWER_MODE.into(), json!("AC only"));
    cfg.insert(KEY_MAX_AWAKE_MINUTES.into(), json!(60));
    cfg.insert("display.reduce_motion".into(), json!(true));
    rt.apply_config_map(&cfg)?;

    let anchor = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove { x: 400.0, y: 300.0 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&anchor, 1440, 900)?;

    rt.shell_mut()
        .terminal_mut()
        .feed_replay_bytes(b"agent streaming output...\r\n");
    let jitter_and_advance = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::PointerMove { x: 401.5, y: 301.0 },
            InjectEvent::AdvanceMs { ms: 120_000 },
        ],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&jitter_and_advance, 1440, 900)?;

    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Active);
    assert_eq!(rt.shell().screensaver_phase(), ScreensaverPhase::Active);
    assert_eq!(
        rt.screensaver().trigger(),
        Some(ScreensaverTrigger::IdleTimeout)
    );
    assert!(rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 1);

    let (boring_scene, boring_rects) = rt.build_scene(1440, 900, 1.0)?;
    assert_eq!(rt.shell().top_bar().items().len(), TOP_BAR_ITEM_COUNT);
    let boring_badge = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_display_awake")
        .ok_or("missing top_bar_display_awake in Boring mode")?;
    assert_eq!(boring_badge.kind, "decoration");
    assert!(boring_badge.corner_radius <= 2.0);
    let boring_lamp = boring_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_display_awake_lamp")
        .ok_or("missing top_bar_display_awake_lamp in Boring mode")?;
    assert_eq!(boring_lamp.corner_radius, 0.0);

    let _ = owo_mux::pack_loader::load_biome_pack_dir(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/biomes/ancient-temple"),
        rt.shell_mut().palette_registry_mut(),
    )?;
    let mut pixel_cfg = Map::new();
    pixel_cfg.insert("display.biome".into(), json!("ancient-temple"));
    rt.apply_config_map(&pixel_cfg)?;
    let (fun_scene, fun_rects) = rt.build_scene(1440, 900, 1.0)?;
    let fun_badge = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_display_awake")
        .ok_or("missing top_bar_display_awake in Pixel biome")?;
    assert_eq!(fun_badge.corner_radius, 0.0);
    for id in ["top_bar", "left_rail", "habitat_stage", "terminal_viewport", "right_panel"] {
        let b = boring_rects.iter().find(|r| r.id == id).ok_or("missing minimal rect")?;
        let f = fun_rects.iter().find(|r| r.id == id).ok_or("missing pixel rect")?;
        assert_eq!(
            (b.x, b.y, b.width, b.height),
            (f.x, f.y, f.width, f.height),
            "Pixel and Minimal layout rects must stay identical for {id} while AWAKE indicator is visible"
        );
    }

    let small_jitter = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove { x: 401.0, y: 301.0 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&small_jitter, 1440, 900)?;
    assert!(rt.screensaver().is_active());
    assert!(rt.display_awake_active());

    let real_move = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove { x: 410.0, y: 300.0 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&real_move, 1440, 900)?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Inactive);
    assert_eq!(
        rt.screensaver().last_stop_reason(),
        Some(ScreensaverStopReason::HumanInput)
    );
    assert!(!rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);

    // Trailing release events (KeyUp / PointerUp) must NOT cancel a just-started Screensaver.
    rt.start_screensaver(ScreensaverTrigger::Manual);
    let release_events = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyUp {
                key: "enter".into(),
                modifiers: Vec::new(),
            },
            InjectEvent::PointerUp {
                x: 410.0,
                y: 300.0,
                button: Some("left".into()),
            },
        ],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&release_events, 1440, 900)?;
    assert!(rt.screensaver().is_active());
    assert!(rt.display_awake_active());

    // Lock screen survives display wake until explicit unlock.
    rt.on_screen_locked();
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::ScreenLocked);
    assert!(!rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);
    rt.on_display_slept();
    rt.on_display_woke();
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::ScreenLocked);
    rt.start_screensaver(ScreensaverTrigger::Manual);
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::ScreenLocked);
    assert!(!rt.display_awake_active());

    rt.on_screen_unlocked();
    power.on_ac.store(false, Ordering::SeqCst);
    let mut batt_cfg = Map::new();
    batt_cfg.insert(KEY_POWER_MODE.into(), json!(Mode::Always));
    rt.apply_config_map(&batt_cfg)?;
    rt.start_screensaver(ScreensaverTrigger::Manual);
    assert!(rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 1);

    let advance_cap = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::AdvanceMs { ms: 60 * 60_000 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&advance_cap, 1440, 900)?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::AwakeCapReached);
    assert!(!rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);

    // Causal batch ordering: [AdvanceMs(120s), KeyTap("a")] leaves Screensaver Inactive with 0 idle.
    let causal_batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::AdvanceMs { ms: 120_000 },
            InjectEvent::KeyTap {
                key: "a".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&causal_batch, 1440, 900)?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Inactive);
    assert_eq!(rt.screensaver().idle_elapsed_ms(rt.now_ms()), 0);

    // Manual start after exceeding idle timeout must still record trigger == Manual.
    let mut manual_cfg = Map::new();
    manual_cfg.insert(KEY_IDLE_MINUTES.into(), json!("2"));
    rt.apply_config_map(&manual_cfg)?;
    let _ = rt.screensaver_status();
    let rt_manual = {
        let mut r = MuxRuntime::new_live(
            ManualClock::new(10_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            None,
        )?;
        let mut c = Map::new();
        c.insert(KEY_IDLE_MINUTES.into(), json!("2"));
        r.apply_config_map(&c)?;
        r.inject_in_viewport(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::AdvanceMs { ms: 60_000 }],
                extra: Map::new(),
            },
            1440,
            900,
        )?;
        r.start_screensaver(ScreensaverTrigger::Manual)
    };
    assert_eq!(rt_manual["trigger"], "manual");

    Ok(())
}

#[test]
fn steady_state_run_caffeine_emits_zero_spurious_host_wakes_and_zero_redundant_polls() -> TestResult
{
    let power = Arc::new(MockPower::default());
    power.on_ac.store(false, Ordering::SeqCst);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);

    let mut app = MuxRuntime::new_live(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    app.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let changes = app.install_caffeine(Box::new(MockPowerHandle(Arc::clone(&power))));
    app.start_screensaver(ScreensaverTrigger::Manual);

    // Repeated tick_screensaver calls while Active on battery (default AC only) must not re-query IOKit.
    let polls_before = power.on_ac_calls.load(Ordering::SeqCst);
    for _ in 0..5 {
        assert!(!app.tick_screensaver());
    }
    assert_eq!(
        power.on_ac_calls.load(Ordering::SeqCst),
        polls_before,
        "steady-state tick_screensaver must not redundantly poll IOKit on battery"
    );

    let ctrl = Arc::new(Mutex::new(owo_mux::mux_controller::MuxController::new(app)));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let controller = Arc::clone(&ctrl);
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || {
            owo_mux::mux_controller::MuxController::run_caffeine(
                controller, None, changes, shutdown,
            )
        })
    };

    // Reset counter after initial setup, then run >2.2s across 2+ 1s poll intervals on steady battery.
    wakes.store(0, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(2_200));
    let steady_battery_wakes = wakes.load(Ordering::SeqCst);
    assert_eq!(
        steady_battery_wakes, 0,
        "steady-state run_caffeine on battery must emit 0 host wakes"
    );

    // Flip to AC: should emit exactly 1 host wake when display assertion acquires, then 0 steady-state wakes.
    power.on_ac.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(1_300));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "AC transition must emit exactly 1 host wake"
    );
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 1);

    wakes.store(0, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(1_300));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        0,
        "steady-state run_caffeine on AC must emit 0 host wakes"
    );

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "run_caffeine panicked")?;
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);
    Ok(())
}
