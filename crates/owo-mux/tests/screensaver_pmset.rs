//! Automated macOS live `pmset -g assertions` proof + Screensaver lifecycle, chrome indicator,
//! Fun/Boring `canonical_rects`, Reduce Motion independence, and idle pacing integration tests
//! (`OwO-Workshop/owo-core#403`).

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::caffeine::{Mode, Power};
use owo_mux::clock::ManualClock;
use owo_mux::frame_pacing::{ActivityDemand, FramePacer, PresentDriver, PresentWakeContext};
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
    sys_held: AtomicUsize,
    disp_held: AtomicUsize,
}

struct MockPowerHandle(Arc<MockPower>);

impl Power for MockPowerHandle {
    fn on_ac(&self) -> Result<bool, String> {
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
fn pmset_lists_our_display_assertion(output: &str, pid: u32) -> bool {
    let pid_prefix = format!("pid {pid}(");
    output.lines().any(|line| {
        line.contains(&pid_prefix)
            && line.contains(owo_mux::caffeine::macos::DISPLAY_SLEEP_ASSERTION_TYPE)
            && line.contains(owo_mux::caffeine::macos::DISPLAY_SLEEP_ASSERTION_NAME)
    })
}

#[cfg(target_os = "macos")]
#[test]
fn live_pmset_proves_prevent_user_idle_display_sleep_acquire_stop_and_drop() -> TestResult {
    let pid = std::process::id();
    let before = pmset_assertions_output()?;
    assert!(
        !pmset_lists_our_display_assertion(&before, pid),
        "PID {pid} must not hold PreventUserIdleDisplaySleep before test starts:\n{before}"
    );

    let clock = ManualClock::new(1_000);
    let mut rt = MuxRuntime::new_live(
        clock,
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
        None,
    )?;
    // Use Always so this live hardware proof passes identically on AC or battery CI runners.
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
        pmset_lists_our_display_assertion(&active, pid),
        "pmset -g assertions must list PID {pid} holding PreventUserIdleDisplaySleep:\n{active}"
    );

    // Explicit stop releases immediately.
    let stopped = rt.stop_screensaver(ScreensaverStopReason::Manual);
    assert_eq!(stopped["phase"], "inactive");
    assert_eq!(stopped["display_awake_active"], false);

    let after_stop = pmset_assertions_output()?;
    assert!(
        !pmset_lists_our_display_assertion(&after_stop, pid),
        "pmset -g assertions must remove PID {pid} assertion after stop:\n{after_stop}"
    );

    // Re-acquire and prove Drop releases fail-closed without explicit stop.
    rt.start_screensaver(ScreensaverTrigger::Manual);
    let active_again = pmset_assertions_output()?;
    assert!(
        pmset_lists_our_display_assertion(&active_again, pid),
        "pmset -g assertions must list PID {pid} assertion before drop:\n{active_again}"
    );
    drop(rt);

    let after_drop = pmset_assertions_output()?;
    println!("=== PMSET AFTER DROP (pid={pid}) ===\n{after_drop}");
    assert!(
        !pmset_lists_our_display_assertion(&after_drop, pid),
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
        true,
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    let _rx = rt.install_caffeine(Box::new(MockPowerHandle(Arc::clone(&power))));

    // Configure 2-minute idle timeout, AC only, 60m max-awake cap, and Reduce Motion ON (Q4).
    let mut cfg = Map::new();
    cfg.insert(KEY_ENABLED.into(), json!(true));
    cfg.insert(KEY_IDLE_MINUTES.into(), json!("2"));
    cfg.insert(KEY_POWER_MODE.into(), json!("AC only"));
    cfg.insert(KEY_MAX_AWAKE_MINUTES.into(), json!(60));
    cfg.insert("display.reduce_motion".into(), json!(true));
    rt.apply_config_map(&cfg)?;

    // Anchor pointer at (400, 300).
    let anchor = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove { x: 400.0, y: 300.0 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&anchor, 1440, 900)?;

    // Simulate PTY output & <= 2px mouse jitter: NEITHER resets the human-input idle timer.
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

    // Screensaver auto-started and acquired PreventUserIdleDisplaySleep even with Reduce Motion ON!
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::Active);
    assert_eq!(rt.screensaver().trigger(), Some(ScreensaverTrigger::IdleTimeout));
    assert!(rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 1);

    // Chrome indicator renders cleanly in both Boring & Fun with ZERO border-radius: 50%,
    // preserves TOP_BAR_ITEM_COUNT == 3, and keeps canonical_rects bit-for-bit identical!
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

    let mut fun_cfg = Map::new();
    fun_cfg.insert("display.mode".into(), json!("fun"));
    rt.apply_config_map(&fun_cfg)?;
    let (fun_scene, fun_rects) = rt.build_scene(1440, 900, 1.0)?;
    let fun_badge = fun_scene
        .quads
        .iter()
        .find(|q| q.id == "top_bar_display_awake")
        .ok_or("missing top_bar_display_awake in Fun mode")?;
    assert_eq!(fun_badge.corner_radius, 0.0);
    assert_eq!(
        boring_rects, fun_rects,
        "Fun and Boring canonical_rects must stay bit-for-bit identical while AWAKE indicator is visible"
    );

    // Preserve 0.0% idle CPU: FramePacer stays Parked when occluded or idle even while display awake is active.
    let mut pacer = FramePacer::new(120, true);
    let ctx = PresentWakeContext {
        pty_fd_wakeup_armed: true,
        ..PresentWakeContext::default()
    };
    assert_eq!(
        pacer.select_present_driver(1_000_000, ActivityDemand::Idle, ctx),
        PresentDriver::Parked
    );
    pacer.set_occluded(true);
    assert_eq!(
        pacer.select_present_driver(1_000_000, ActivityDemand::DiscreteDirty, ctx),
        PresentDriver::Parked
    );

    // <= 2px mouse jitter does NOT wake Screensaver.
    let small_jitter = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerMove { x: 401.0, y: 301.0 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&small_jitter, 1440, 900)?;
    assert!(rt.screensaver().is_active());
    assert!(rt.display_awake_active());

    // > 2px mouse move wakes Screensaver and releases PreventUserIdleDisplaySleep.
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

    // Re-start and prove screen lock immediately releases display assertion fail-closed.
    rt.start_screensaver(ScreensaverTrigger::Manual);
    assert!(rt.display_awake_active());
    rt.on_screen_locked_or_sleeping();
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::ScreenLocked);
    assert!(!rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);

    // Unlock, start on Battery with Always policy -> holds display awake on battery too!
    rt.on_screen_unlocked_or_woke();
    power.on_ac.store(false, Ordering::SeqCst);
    let mut batt_cfg = Map::new();
    batt_cfg.insert(KEY_POWER_MODE.into(), json!(Mode::Always));
    rt.apply_config_map(&batt_cfg)?;
    rt.start_screensaver(ScreensaverTrigger::Manual);
    assert!(rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 1);

    // Exceed max_awake_minutes (60m) -> fail-closed release without auto-restart.
    let advance_cap = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::AdvanceMs { ms: 60 * 60_000 }],
        extra: Map::new(),
    };
    rt.inject_in_viewport(&advance_cap, 1440, 900)?;
    assert_eq!(rt.screensaver().phase(), ScreensaverPhase::AwakeCapReached);
    assert!(!rt.display_awake_active());
    assert_eq!(power.disp_held.load(Ordering::SeqCst), 0);

    Ok(())
}
