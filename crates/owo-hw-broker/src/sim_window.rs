//! Live Virtual Hardware Simulator Window (`owo hw sim` / `--sim-window` / `--sim-attach`).
//!
//! Renders the exact `600x450` RGB565 virtual display canvas plus 3 clickable `OwO Pad`
//! hardware buttons (`k1`, `k2`, `k3`) inside a native macOS AppKit `NSWindow` using zero-dep
//! Objective-C / AppKit / CoreGraphics FFI, wired end-to-end through `owod` (`DisplayFrameStream`
//! `stream.open` `shm` for frames + `service.call("hw", "inject")` for keys) with zero timers and
//! strictly reactive main-runloop wakeups.
//!
//! Strictly gated behind explicit `--sim-window` / `--sim-attach` launch so `cargo test` runs
//! 100% headlessly with zero window popup or focus steal.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use owo_ctl::{DrawCmd, FdPollerWaker, LayoutRect};
use serde::{Deserialize, Serialize};

use crate::cobs::PsramAssetCache;
use crate::error::HwError;
use crate::framebuffer::{Rgb565Framebuffer, DISPLAY_HEIGHT, DISPLAY_WIDTH};
use crate::hash::rgb8_to_rgb565;
use crate::usb::PadKey;

/// Simulator window logical width (`600 px` canvas + `20 px` horizontal margins).
pub const SIM_WINDOW_WIDTH: f64 = 640.0;

/// Simulator window logical height (`450 px` canvas + `54 px` buttons + margins).
pub const SIM_WINDOW_HEIGHT: f64 = 560.0;

/// Dark hardware chassis, AMOLED bezel, and tactile keycap color palette (`RGB8` + dimensions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimChassisPalette {
    pub chassis_bg_rgb8: (u8, u8, u8),
    pub amoled_bg_rgb8: (u8, u8, u8),
    pub bezel_border_rgb8: (u8, u8, u8),
    pub bezel_border_width: f64,
    pub keycap_bg_rgb8: (u8, u8, u8),
    pub keycap_border_rgb8: (u8, u8, u8),
    pub keycap_label_rgb8: (u8, u8, u8),
    pub keycap_accent_rgb8: (u8, u8, u8),
}

impl Default for SimChassisPalette {
    fn default() -> Self {
        Self::canonical()
    }
}

impl SimChassisPalette {
    /// Returns the canonical dark OwO Hardware Simulator chassis & tactile keycap palette.
    #[must_use]
    pub const fn canonical() -> Self {
        Self {
            chassis_bg_rgb8: (0x12, 0x0f, 0x0d),
            amoled_bg_rgb8: (0x14, 0x18, 0x20),
            bezel_border_rgb8: (0x5c, 0x49, 0x38),
            bezel_border_width: 2.0,
            keycap_bg_rgb8: (0x1f, 0x19, 0x16),
            keycap_border_rgb8: (0x5c, 0x49, 0x38),
            keycap_label_rgb8: (0xf3, 0xea, 0xdc),
            keycap_accent_rgb8: (0xf5, 0x9e, 0x0b),
        }
    }
}

/// Canonical single-source-of-truth geometry & hit-test layout shared across `hw.capture`
/// `layout_rects`, `hw.inject` `PointerClick`, and the AppKit simulator `NSWindow`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimWindowLayout {
    pub window_width: f64,
    pub window_height: f64,
    pub display_rect: LayoutRect,
    pub k1_rect: LayoutRect,
    pub k2_rect: LayoutRect,
    pub k3_rect: LayoutRect,
}

impl Default for SimWindowLayout {
    fn default() -> Self {
        Self::canonical()
    }
}

impl SimWindowLayout {
    /// Returns the canonical `640x560` simulator geometry (`600x450` screen + `k1..k3` pad keys).
    #[must_use]
    pub fn canonical() -> Self {
        Self {
            window_width: SIM_WINDOW_WIDTH,
            window_height: SIM_WINDOW_HEIGHT,
            display_rect: LayoutRect {
                id: "hw.display".to_owned(),
                x: 20.0,
                y: 20.0,
                width: f64::from(DISPLAY_WIDTH),
                height: f64::from(DISPLAY_HEIGHT),
                kind: Some("display".to_owned()),
                extra: serde_json::Map::new(),
            },
            k1_rect: LayoutRect {
                id: "hw.pad.k1".to_owned(),
                x: 20.0,
                y: 486.0,
                width: 186.0,
                height: 54.0,
                kind: Some("pad_key".to_owned()),
                extra: serde_json::Map::new(),
            },
            k2_rect: LayoutRect {
                id: "hw.pad.k2".to_owned(),
                x: 227.0,
                y: 486.0,
                width: 186.0,
                height: 54.0,
                kind: Some("pad_key".to_owned()),
                extra: serde_json::Map::new(),
            },
            k3_rect: LayoutRect {
                id: "hw.pad.k3".to_owned(),
                x: 434.0,
                y: 486.0,
                width: 186.0,
                height: 54.0,
                kind: Some("pad_key".to_owned()),
                extra: serde_json::Map::new(),
            },
        }
    }

    /// Returns all interactive and display [`LayoutRect`]s in draw order.
    #[must_use]
    pub fn all_rects(&self) -> Vec<LayoutRect> {
        vec![
            self.display_rect.clone(),
            self.k1_rect.clone(),
            self.k2_rect.clone(),
            self.k3_rect.clone(),
        ]
    }

    /// Hit-tests top-left logical coordinates `(x, y)` against the 3 `OwO Pad` buttons.
    #[must_use]
    pub fn hit_test_pad_key(&self, x: f64, y: f64) -> Option<PadKey> {
        if contains(&self.k1_rect, x, y) {
            Some(PadKey::K1)
        } else if contains(&self.k2_rect, x, y) {
            Some(PadKey::K2)
        } else if contains(&self.k3_rect, x, y) {
            Some(PadKey::K3)
        } else {
            None
        }
    }
}

fn contains(rect: &LayoutRect, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= rect.x
        && x < rect.x + rect.width
        && y >= rect.y
        && y < rect.y + rect.height
}

/// Maps a simulator keyboard character (`"1"`, `"2"`, `"3"`) to its corresponding [`PadKey`].
#[must_use]
pub fn map_sim_key_char(chars: &str) -> Option<PadKey> {
    match chars {
        "1" => Some(PadKey::K1),
        "2" => Some(PadKey::K2),
        "3" => Some(PadKey::K3),
        _ => None,
    }
}

/// Cached static `600x450` RGBA8 standby/boot HUD buffer (computed once per process).
pub(crate) fn standby_hud_rgba() -> Arc<[u8]> {
    static STANDBY_HUD: OnceLock<Arc<[u8]>> = OnceLock::new();
    Arc::clone(STANDBY_HUD.get_or_init(|| Arc::from(build_standby_hud_rgba())))
}

/// Renders a crisp dark standby/boot HUD onto a `600x450` RGBA8 buffer so the simulator bezel
/// is never a dead black rectangle before a Tier 0..3 surface lease draws.
#[must_use]
pub fn render_standby_hud_rgba() -> Vec<u8> {
    standby_hud_rgba().to_vec()
}

fn build_standby_hud_rgba() -> Vec<u8> {
    let mut fb = Rgb565Framebuffer::default();
    let mut empty_assets = PsramAssetCache::new(0);

    let bg = rgb8_to_rgb565(0x14, 0x18, 0x20);
    let card = rgb8_to_rgb565(0x1f, 0x19, 0x16);
    let border = rgb8_to_rgb565(0x5c, 0x49, 0x38);
    let amber = rgb8_to_rgb565(0xff, 0x9f, 0x1c);
    let cream = rgb8_to_rgb565(0xf3, 0xea, 0xdc);
    let muted = rgb8_to_rgb565(0xa8, 0x99, 0x84);

    let cmds = [
        DrawCmd::Clear { color_rgb565: bg },
        DrawCmd::FillRect {
            x: 24,
            y: 24,
            width: 552,
            height: 68,
            color_rgb565: card,
        },
        DrawCmd::DrawRect {
            x: 24,
            y: 24,
            width: 552,
            height: 68,
            color_rgb565: amber,
            stroke_px: 2,
        },
        DrawCmd::DrawText {
            x: 42,
            y: 42,
            text: "OWO VIRTUAL TERMINAL".to_owned(),
            color_rgb565: cream,
            scale: Some(2),
        },
        DrawCmd::DrawText {
            x: 42,
            y: 68,
            text: "600X450 AMOLED | STANDBY READY".to_owned(),
            color_rgb565: amber,
            scale: Some(1),
        },
        DrawCmd::FillRect {
            x: 24,
            y: 120,
            width: 552,
            height: 204,
            color_rgb565: card,
        },
        DrawCmd::DrawRect {
            x: 24,
            y: 120,
            width: 552,
            height: 204,
            color_rgb565: border,
            stroke_px: 1,
        },
        DrawCmd::DrawText {
            x: 48,
            y: 164,
            text: "DISPLAY AWAKE - WAITING FOR LEASE".to_owned(),
            color_rgb565: cream,
            scale: Some(2),
        },
        DrawCmd::DrawText {
            x: 48,
            y: 208,
            text: "CLICK K1 / K2 / K3 OR PRESS KEYS 1 / 2 / 3".to_owned(),
            color_rgb565: muted,
            scale: Some(1),
        },
        DrawCmd::DrawText {
            x: 48,
            y: 236,
            text: "SUPPORTS PRESS-HOLD (>=600MS) AND 3-KEY CHORDS".to_owned(),
            color_rgb565: muted,
            scale: Some(1),
        },
        DrawCmd::FillRect {
            x: 24,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: card,
        },
        DrawCmd::DrawRect {
            x: 24,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: amber,
            stroke_px: 1,
        },
        DrawCmd::DrawText {
            x: 40,
            y: 372,
            text: "K1 [1]\nTALK".to_owned(),
            color_rgb565: amber,
            scale: Some(1),
        },
        DrawCmd::FillRect {
            x: 213,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: card,
        },
        DrawCmd::DrawRect {
            x: 213,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: border,
            stroke_px: 1,
        },
        DrawCmd::DrawText {
            x: 229,
            y: 372,
            text: "K2 [2]\nHOP / GAME".to_owned(),
            color_rgb565: cream,
            scale: Some(1),
        },
        DrawCmd::FillRect {
            x: 402,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: card,
        },
        DrawCmd::DrawRect {
            x: 402,
            y: 352,
            width: 174,
            height: 70,
            color_rgb565: border,
            stroke_px: 1,
        },
        DrawCmd::DrawText {
            x: 418,
            y: 372,
            text: "K3 [3]\nPET / OK".to_owned(),
            color_rgb565: cream,
            scale: Some(1),
        },
        DrawCmd::Present,
    ];
    let _ = fb.apply_cmds(&cmds, &mut empty_assets);
    fb.to_rgba8()
}

/// Clickable key action emitted from the live simulator window into the broker event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimKeyAction {
    pub key: PadKey,
    pub pressed: bool,
}

#[derive(Debug)]
struct FrameState {
    seq: u64,
    rgba: Arc<[u8]>,
}

type UiWaker = Arc<dyn Fn() + Send + Sync>;

/// Lock-light reactive shared state bridging the `--sim-attach` `EventReactor` worker and the
/// AppKit UI thread (`0 Hz` idle; wakes strictly on frame, availability, key, or shutdown changes).
pub struct SimWindowBridge {
    frame_seq: AtomicU64,
    frame_state: Mutex<FrameState>,
    pending_keys: Mutex<VecDeque<SimKeyAction>>,
    pressed_mask: AtomicU8,
    available: AtomicBool,
    shutdown: AtomicBool,
    worker_waker: Mutex<Option<FdPollerWaker>>,
    ui_waker: Mutex<Option<UiWaker>>,
}

impl fmt::Debug for SimWindowBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimWindowBridge")
            .field("frame_seq", &self.frame_seq())
            .field("pressed_mask", &self.pressed_mask())
            .field("available", &self.is_available())
            .field("shutdown", &self.is_shutdown())
            .finish_non_exhaustive()
    }
}

impl Default for SimWindowBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl SimWindowBridge {
    /// Creates a bridge initialized with a crisp dark `600x450` standby/boot HUD RGBA8 canvas.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frame_seq: AtomicU64::new(1),
            frame_state: Mutex::new(FrameState {
                seq: 1,
                rgba: standby_hud_rgba(),
            }),
            pending_keys: Mutex::new(VecDeque::new()),
            pressed_mask: AtomicU8::new(0),
            available: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
            worker_waker: Mutex::new(None),
            ui_waker: Mutex::new(None),
        }
    }

    /// A shipped simulator window accepts input only after attaching to `hw` over `owod`.
    #[must_use]
    pub fn new_client() -> Self {
        Self {
            available: AtomicBool::new(false),
            ..Self::new()
        }
    }

    #[must_use]
    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    pub(crate) fn set_available(&self, available: bool) {
        let changed = if let Ok(mut q) = self.pending_keys.lock() {
            let prev = self.available.swap(available, Ordering::AcqRel);
            if !available {
                q.clear();
                self.pressed_mask.store(0, Ordering::Release);
            }
            prev != available
        } else {
            false
        };
        if changed {
            self.wake_ui();
        }
    }

    /// Publishes a newly rasterized `600x450` RGBA8 frame for the simulator window to present.
    pub fn publish_rgba_frame(&self, rgba: Vec<u8>) {
        self.publish_rgba_arc(Arc::from(rgba));
    }

    /// Zero-copy shared-buffer frame publication used by the SHM consumer hot path.
    pub(crate) fn publish_rgba_arc(&self, rgba: Arc<[u8]>) {
        let expected = (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize) * 4;
        if rgba.len() != expected {
            return;
        }
        if let Ok(mut guard) = self.frame_state.lock() {
            let next_seq = guard.seq.saturating_add(1);
            guard.seq = next_seq;
            guard.rgba = rgba;
            self.frame_seq.store(next_seq, Ordering::Release);
        }
        self.wake_ui();
    }

    #[must_use]
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq.load(Ordering::Acquire)
    }

    /// Atomically clones the latest `(frame_seq, Arc<[u8]>)` handle without copying `1.08 MB`
    /// under `frame_state`.
    #[must_use]
    pub(crate) fn snapshot_arc_with_seq(&self) -> Option<(u64, Arc<[u8]>)> {
        self.frame_state
            .lock()
            .ok()
            .map(|g| (g.seq, Arc::clone(&g.rgba)))
    }

    /// Atomically clones the latest `(frame_seq, rgba8)` snapshot for callers needing owned bytes.
    #[must_use]
    pub fn snapshot_with_seq(&self) -> Option<(u64, Vec<u8>)> {
        self.snapshot_arc_with_seq()
            .map(|(seq, rgba)| (seq, rgba.to_vec()))
    }

    /// Clones the latest `600x450` RGBA8 framebuffer snapshot.
    #[must_use]
    pub fn snapshot_rgba(&self) -> Option<Vec<u8>> {
        self.snapshot_with_seq().map(|(_, rgba)| rgba)
    }

    /// Returns the bitmask of currently held simulator keys (`bit 0 = K1`, `bit 1 = K2`, `bit 2 = K3`).
    #[must_use]
    pub fn pressed_mask(&self) -> u8 {
        self.pressed_mask.load(Ordering::Acquire)
    }

    /// Returns whether `key` is currently held down in the simulator window.
    #[must_use]
    pub fn is_key_pressed(&self, key: PadKey) -> bool {
        (self.pressed_mask() & key.bit()) != 0
    }

    /// Queues a real-time press or release edge for `key`, updating `pressed_mask` and
    /// suppressing redundant repeat press/release edges. Returns `true` if state changed.
    pub fn push_key_event(&self, key: PadKey, pressed: bool) -> bool {
        let pushed = {
            let Ok(mut q) = self.pending_keys.lock() else {
                return false;
            };
            if !self.is_available() || q.len() >= 128 {
                return false;
            }
            let bit = key.bit();
            let changed = if pressed {
                (self.pressed_mask.fetch_or(bit, Ordering::AcqRel) & bit) == 0
            } else {
                (self.pressed_mask.fetch_and(!bit, Ordering::AcqRel) & bit) != 0
            };
            if !changed {
                return false;
            }
            q.push_back(SimKeyAction { key, pressed });
            true
        };
        if pushed {
            self.wake_worker();
            self.wake_ui();
        }
        pushed
    }

    /// Queues a synthetic press/release pair for `key` (retained for click helper & tests).
    pub fn push_key_click(&self, key: PadKey) {
        self.pressed_mask.fetch_and(!key.bit(), Ordering::AcqRel);
        let pushed = if let Ok(mut q) = self.pending_keys.lock() {
            if self.is_available() && q.len() <= 126 {
                q.push_back(SimKeyAction { key, pressed: true });
                q.push_back(SimKeyAction {
                    key,
                    pressed: false,
                });
                true
            } else {
                false
            }
        } else {
            false
        };
        if pushed {
            self.wake_worker();
            self.wake_ui();
        }
    }

    /// Returns whether the simulator has queued pad edges waiting for the broker.
    #[must_use]
    pub fn has_pending_keys(&self) -> bool {
        self.pending_keys
            .lock()
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    /// Drains pending hardware key actions for forwarding via `service.call("hw", "inject")`.
    #[must_use]
    pub fn drain_key_actions(&self) -> Vec<SimKeyAction> {
        self.pending_keys
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    /// Installs or clears the reactive [`FdPollerWaker`] that wakes the `--sim-attach` reactor
    /// immediately on key input or shutdown (`0 Hz` idle when quiet).
    pub(crate) fn set_worker_waker(&self, waker: Option<FdPollerWaker>) {
        if let Ok(mut slot) = self.worker_waker.lock() {
            *slot = waker;
        }
    }

    /// Installs or clears the reactive UI wakeup callback triggered strictly when frame,
    /// availability, keycap, or shutdown state changes.
    pub(crate) fn set_ui_waker(&self, waker: Option<UiWaker>) {
        if let Ok(mut slot) = self.ui_waker.lock() {
            *slot = waker;
        }
    }

    fn wake_worker(&self) {
        let waker = self.worker_waker.lock().ok().and_then(|g| g.clone());
        if let Some(w) = waker {
            let _ = w.wake();
        }
    }

    fn wake_ui(&self) {
        // Pair with `UI_WAKE_PENDING.store(false, Ordering::SeqCst)` in `on_refresh_ui` so
        // Apple Silicon Store-Load reordering cannot hide a newly published frame/state flip.
        fence(Ordering::SeqCst);
        let waker = self.ui_waker.lock().ok().and_then(|g| g.clone());
        if let Some(w) = waker {
            w();
        }
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.wake_worker();
        self.wake_ui();
    }

    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

/// Runs the native macOS AppKit live Virtual Hardware Simulator window on the main thread.
///
/// Displays the `600x450` live RGB565 framebuffer and 3 clickable `K1`/`K2`/`K3` buttons wired
/// into `bridge`. Returns cleanly when the window closes or `bridge.request_shutdown()` is called.
#[cfg(target_os = "macos")]
pub fn run_sim_window(bridge: Arc<SimWindowBridge>) -> Result<(), HwError> {
    macos_appkit::run_live_window(bridge)
}

#[cfg(not(target_os = "macos"))]
pub fn run_sim_window(_bridge: Arc<SimWindowBridge>) -> Result<(), HwError> {
    Err(HwError::SimWindow(
        "live virtual hardware simulator window requires macOS AppKit".into(),
    ))
}

#[cfg(target_os = "macos")]
mod macos_appkit {
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use super::{
        map_sim_key_char, SimChassisPalette, SimWindowBridge, SimWindowLayout, SIM_WINDOW_HEIGHT,
        SIM_WINDOW_WIDTH,
    };
    use crate::error::HwError;
    use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};
    use crate::usb::PadKey;

    const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
    const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
    const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
    const NS_WINDOW_STYLE_MINIATURIZABLE: usize = 1 << 2;
    const NS_BACKING_STORE_BUFFERED: usize = 2;
    const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
    const NS_EVENT_MODIFIER_FLAG_COMMAND: usize = 1 << 20;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_RENDERING_INTENT_DEFAULT: u32 = 0;

    #[cfg(target_arch = "x86_64")]
    const NS_TEXT_ALIGNMENT_CENTER: isize = 2;
    #[cfg(not(target_arch = "x86_64"))]
    const NS_TEXT_ALIGNMENT_CENTER: isize = 1;

    const KEYCAP_PRESSED_BG_RGB8: (u8, u8, u8) = (0x3d, 0x28, 0x10);
    const KEYCAP_PRESSED_BORDER_RGB8: (u8, u8, u8) = (0xff, 0x9f, 0x1c);
    const KEYCAP_SUBLABEL_RGB8: (u8, u8, u8) = (0xb5, 0xa6, 0x95);
    const KEYCAP_PRESS_OFFSET_Y: f64 = 2.0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSRect {
        origin: NSPoint,
        size: NSSize,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> Option<NonNull<c_void>>;
        fn objc_autoreleasePoolPop(pool: NonNull<c_void>);
        fn objc_release(obj: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_allocateClassPair(
            superclass: NonNull<c_void>,
            name: *const c_char,
            extra_bytes: usize,
        ) -> Option<NonNull<c_void>>;
        fn objc_registerClassPair(cls: NonNull<c_void>);
        fn class_addMethod(
            cls: NonNull<c_void>,
            name: NonNull<c_void>,
            imp: *const c_void,
            types: *const c_char,
        ) -> i8;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSAppearanceNameDarkAqua: Option<NonNull<c_void>>;
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSRunLoopCommonModes: Option<NonNull<c_void>>;
    }

    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> Option<NonNull<c_void>>;
        fn CGColorSpaceRelease(space: NonNull<c_void>);
        fn CGDataProviderCreateWithData(
            info: Option<NonNull<c_void>>,
            data: *const c_void,
            size: usize,
            release_data: unsafe extern "C" fn(Option<NonNull<c_void>>, *const c_void, usize),
        ) -> Option<NonNull<c_void>>;
        fn CGDataProviderRelease(provider: NonNull<c_void>);
        fn CGImageCreate(
            width: usize,
            height: usize,
            bits_per_component: usize,
            bits_per_pixel: usize,
            bytes_per_row: usize,
            space: NonNull<c_void>,
            bitmap_info: u32,
            provider: NonNull<c_void>,
            decode: Option<NonNull<f64>>,
            should_interpolate: bool,
            intent: u32,
        ) -> Option<NonNull<c_void>>;
        fn CGImageRelease(image: NonNull<c_void>);
    }

    macro_rules! msg_send {
        ($target:expr, $sel:expr $(, ($arg:expr, $arg_ty:ty))* => $ret:ty) => {{
            let f: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>
                $(, $arg_ty)*
            ) -> $ret = std::mem::transmute(objc_msgSend as *const c_void);
            f($target, $sel $(, $arg)*)
        }};
    }

    struct AutoreleasePool {
        token: Option<NonNull<c_void>>,
    }

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Paired with `objc_autoreleasePoolPop` on drop.
            Self {
                token: unsafe { objc_autoreleasePoolPush() },
            }
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` came from `objc_autoreleasePoolPush` on this thread.
                unsafe { objc_autoreleasePoolPop(token) };
            }
        }
    }

    /// RAII owner for +1 retained Objective-C objects so early `?` returns never leak.
    struct OwnedObjc {
        ptr: NonNull<c_void>,
    }

    impl OwnedObjc {
        const fn from_owned(ptr: NonNull<c_void>) -> Self {
            Self { ptr }
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.ptr
        }
    }

    impl Drop for OwnedObjc {
        fn drop(&mut self) {
            // SAFETY: Releases the +1 owned Objective-C retain count exactly once.
            unsafe { objc_release(self.ptr) };
        }
    }

    #[derive(Clone, Copy)]
    struct KeycapUiSlot {
        view_ptr: usize,
        base_x: f64,
        base_y: f64,
        is_accent: bool,
    }

    fn window_title(available: bool) -> &'static str {
        if available {
            "OwO Virtual Hardware Simulator (600x450 + Pad)"
        } else {
            "OwO Simulator — Hardware unavailable · Retrying…"
        }
    }

    struct ActiveSimUi {
        window_ptr: usize,
        target_ptr: usize,
        available: bool,
        bridge: Arc<SimWindowBridge>,
        content_view_ptr: usize,
        image_view_ptr: usize,
        keycaps: [KeycapUiSlot; 3],
        app_ptr: usize,
        last_seq: AtomicU64,
        mouse_mask: u8,
        keyboard_mask: u8,
        rendered_pressed_mask: u8,
    }

    static ACTIVE_UI: OnceLock<Mutex<Option<ActiveSimUi>>> = OnceLock::new();
    static UI_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
    static TARGET_CLASS: OnceLock<Result<usize, String>> = OnceLock::new();
    static CONTENT_VIEW_CLASS: OnceLock<Result<usize, String>> = OnceLock::new();
    static PASSTHROUGH_VIEW_CLASS: OnceLock<Result<usize, String>> = OnceLock::new();

    fn get_class(name: &CStr) -> Result<NonNull<c_void>, HwError> {
        // SAFETY: `name` is NUL-terminated.
        unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| {
            HwError::SimWindow(format!(
                "Objective-C class '{}' not found",
                name.to_string_lossy()
            ))
        })
    }

    fn get_sel(name: &CStr) -> Result<NonNull<c_void>, HwError> {
        // SAFETY: `name` is NUL-terminated.
        unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| {
            HwError::SimWindow(format!(
                "Objective-C selector '{}' registration failed",
                name.to_string_lossy()
            ))
        })
    }

    fn rust_to_nsstring(text: &str) -> Result<NonNull<c_void>, HwError> {
        let c_text = CString::new(text)
            .map_err(|_| HwError::SimWindow("string contains interior NUL byte".into()))?;
        let cls = get_class(c"NSString")?;
        let sel = get_sel(c"stringWithUTF8String:")?;
        // SAFETY: `NSString` class and NUL-terminated UTF-8 pointer.
        unsafe { msg_send!(cls, sel, (c_text.as_ptr(), *const c_char) => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSString stringWithUTF8String: returned nil".into()))
    }

    fn rgb8_to_nscolor(rgb: (u8, u8, u8)) -> Result<NonNull<c_void>, HwError> {
        let cls = get_class(c"NSColor")?;
        let sel = get_sel(c"colorWithRed:green:blue:alpha:")?;
        let r = f64::from(rgb.0) / 255.0;
        let g = f64::from(rgb.1) / 255.0;
        let b = f64::from(rgb.2) / 255.0;
        // SAFETY: `+[NSColor colorWithRed:green:blue:alpha:]` returns an autoreleased sRGB NSColor.
        unsafe {
            msg_send!(cls, sel, (r, f64), (g, f64), (b, f64), (1.0f64, f64) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| {
            HwError::SimWindow("NSColor colorWithRed:green:blue:alpha: returned nil".into())
        })
    }

    fn nscolor_to_cgcolor(ns_color: NonNull<c_void>) -> Result<NonNull<c_void>, HwError> {
        let sel = get_sel(c"CGColor")?;
        // SAFETY: `ns_color` is a valid sRGB `NSColor` responding to `-CGColor`.
        unsafe { msg_send!(ns_color, sel => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSColor CGColor returned nil".into()))
    }

    fn make_label(
        text: &str,
        frame: NSRect,
        font_size: f64,
        bold: bool,
        text_rgb: (u8, u8, u8),
    ) -> Result<OwnedObjc, HwError> {
        let tf_cls = get_class(c"NSTextField")?;
        let sel_alloc = get_sel(c"alloc")?;
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let sel_set_string = get_sel(c"setStringValue:")?;
        let sel_set_editable = get_sel(c"setEditable:")?;
        let sel_set_selectable = get_sel(c"setSelectable:")?;
        let sel_set_bezeled = get_sel(c"setBezeled:")?;
        let sel_set_draws_bg = get_sel(c"setDrawsBackground:")?;
        let sel_set_color = get_sel(c"setTextColor:")?;
        let sel_set_font = get_sel(c"setFont:")?;
        let sel_set_align = get_sel(c"setAlignment:")?;

        let alloc = unsafe { msg_send!(tf_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSTextField alloc failed".into()))?;
        let raw =
            unsafe { msg_send!(alloc, sel_init_frame, (frame, NSRect) => Option<NonNull<c_void>>) }
                .ok_or_else(|| HwError::SimWindow("NSTextField initWithFrame: failed".into()))?;
        let tf = OwnedObjc::from_owned(raw);

        let ns_text = rust_to_nsstring(text)?;
        let ns_color = rgb8_to_nscolor(text_rgb)?;
        let font_cls = get_class(c"NSFont")?;
        let font_sel = if bold {
            get_sel(c"boldSystemFontOfSize:")?
        } else {
            get_sel(c"systemFontOfSize:")?
        };
        let font =
            unsafe { msg_send!(font_cls, font_sel, (font_size, f64) => Option<NonNull<c_void>>) }
                .ok_or_else(|| HwError::SimWindow("NSFont creation returned nil".into()))?;

        // SAFETY: Configures non-editable, transparent, centered AppKit label.
        unsafe {
            msg_send!(tf.as_non_null(), sel_set_string, (ns_text, NonNull<c_void>) => ());
            msg_send!(tf.as_non_null(), sel_set_editable, (0i8, i8) => ());
            msg_send!(tf.as_non_null(), sel_set_selectable, (0i8, i8) => ());
            msg_send!(tf.as_non_null(), sel_set_bezeled, (0i8, i8) => ());
            msg_send!(tf.as_non_null(), sel_set_draws_bg, (0i8, i8) => ());
            msg_send!(tf.as_non_null(), sel_set_color, (ns_color, NonNull<c_void>) => ());
            msg_send!(tf.as_non_null(), sel_set_font, (font, NonNull<c_void>) => ());
            msg_send!(tf.as_non_null(), sel_set_align, (NS_TEXT_ALIGNMENT_CENTER, isize) => ());
        }
        Ok(tf)
    }

    fn apply_keycap_visuals(content_view_ptr: usize, keycaps: [KeycapUiSlot; 3], pressed_mask: u8) {
        let palette = SimChassisPalette::canonical();
        let Ok(sel_layer) = get_sel(c"layer") else {
            return;
        };
        let Ok(sel_set_bg) = get_sel(c"setBackgroundColor:") else {
            return;
        };
        let Ok(sel_set_border_color) = get_sel(c"setBorderColor:") else {
            return;
        };
        let Ok(sel_set_border_width) = get_sel(c"setBorderWidth:") else {
            return;
        };
        let Ok(sel_set_origin) = get_sel(c"setFrameOrigin:") else {
            return;
        };
        let Ok(sel_set_needs_display) = get_sel(c"setNeedsDisplay:") else {
            return;
        };

        let Ok(rest_bg) = rgb8_to_nscolor(palette.keycap_bg_rgb8).and_then(nscolor_to_cgcolor)
        else {
            return;
        };
        let Ok(rest_border) =
            rgb8_to_nscolor(palette.keycap_border_rgb8).and_then(nscolor_to_cgcolor)
        else {
            return;
        };
        let Ok(accent_border) =
            rgb8_to_nscolor(palette.keycap_accent_rgb8).and_then(nscolor_to_cgcolor)
        else {
            return;
        };
        let Ok(pressed_bg) = rgb8_to_nscolor(KEYCAP_PRESSED_BG_RGB8).and_then(nscolor_to_cgcolor)
        else {
            return;
        };
        let Ok(pressed_border) =
            rgb8_to_nscolor(KEYCAP_PRESSED_BORDER_RGB8).and_then(nscolor_to_cgcolor)
        else {
            return;
        };

        for (idx, slot) in keycaps.iter().enumerate() {
            let Some(view) = NonNull::new(slot.view_ptr as *mut c_void) else {
                continue;
            };
            let pressed = (pressed_mask & (1u8 << idx)) != 0;
            let (bg_cg, border_cg, border_w, dy) = if pressed {
                (pressed_bg, pressed_border, 2.5f64, KEYCAP_PRESS_OFFSET_Y)
            } else {
                let border = if slot.is_accent {
                    accent_border
                } else {
                    rest_border
                };
                (rest_bg, border, 1.5f64, 0.0f64)
            };
            let origin = NSPoint {
                x: slot.base_x,
                y: slot.base_y + dy,
            };
            // SAFETY: Valid main-thread NSView and CALayer owned for the lifetime of the runloop.
            unsafe {
                msg_send!(view, sel_set_origin, (origin, NSPoint) => ());
                if let Some(layer) = msg_send!(view, sel_layer => Option<NonNull<c_void>>) {
                    msg_send!(layer, sel_set_bg, (bg_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_color, (border_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_width, (border_w, f64) => ());
                }
                msg_send!(view, sel_set_needs_display, (1i8, i8) => ());
            }
        }
        if let Some(cv) = NonNull::new(content_view_ptr as *mut c_void) {
            // SAFETY: Triggers immediate repaint of the content view after keycap state change.
            unsafe {
                msg_send!(cv, sel_set_needs_display, (1i8, i8) => ());
            }
        }
    }

    fn sync_input_masks_and_redraw(update: impl FnOnce(&mut ActiveSimUi)) {
        let Some(slot) = ACTIVE_UI.get() else {
            return;
        };
        let pending = {
            let Ok(mut guard) = slot.lock() else {
                return;
            };
            let Some(ref mut ui) = *guard else {
                return;
            };
            if !ui.available || !ui.bridge.is_available() {
                return;
            }
            // A disconnect and reconnect can both occur between reactive UI wakeups.
            // Never synthesize an old held key from cached mouse or keyboard state.
            let held = ui.bridge.pressed_mask();
            ui.mouse_mask &= held;
            ui.keyboard_mask &= held;
            update(ui);
            let combined = ui.mouse_mask | ui.keyboard_mask;
            let visual_update = if combined != ui.rendered_pressed_mask {
                ui.rendered_pressed_mask = combined;
                Some((ui.content_view_ptr, ui.keycaps, combined))
            } else {
                None
            };
            (Arc::clone(&ui.bridge), combined, visual_update)
        };
        // Always invoke `SimWindowBridge` mutators AFTER dropping `ACTIVE_UI` so `wake_ui()`
        // -> `schedule_main_thread_refresh()` never re-enters `ACTIVE_UI` on the main thread.
        let (bridge, combined, visual_update) = pending;
        for key in [PadKey::K1, PadKey::K2, PadKey::K3] {
            let want_pressed = (combined & key.bit()) != 0;
            let _ = bridge.push_key_event(key, want_pressed);
        }
        if let Some((cv_ptr, keycaps, mask)) = visual_update {
            apply_keycap_visuals(cv_ptr, keycaps, mask);
        }
    }

    fn release_all_held_keys() {
        sync_input_masks_and_redraw(|ui| {
            ui.mouse_mask = 0;
            ui.keyboard_mask = 0;
        });
    }

    /// Stops `[NSApp run]` cleanly without calling `exit(0)` and without holding `ACTIVE_UI`.
    fn stop_app_runloop(app: NonNull<c_void>) {
        if let Ok(sel_stop) = get_sel(c"stop:") {
            // SAFETY: Requests `[NSApp run]` to return cleanly on next event loop iteration.
            unsafe { msg_send!(app, sel_stop, (None, Option<NonNull<c_void>>) => ()) };
        }
        // Post a synthetic application-defined event so `[NSApp run]` wakes and exits immediately.
        if let (Ok(ev_cls), Ok(sel_other), Ok(sel_post)) = (
            get_class(c"NSEvent"),
            get_sel(
                c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
            ),
            get_sel(c"postEvent:atStart:"),
        ) {
            let zero_pt = NSPoint { x: 0.0, y: 0.0 };
            // SAFETY: Allocates an autoreleased wakeup `NSEvent` and posts it to `app`.
            unsafe {
                if let Some(ev) = msg_send!(
                    ev_cls,
                    sel_other,
                    (NS_EVENT_TYPE_APPLICATION_DEFINED, usize),
                    (zero_pt, NSPoint),
                    (0usize, usize),
                    (0.0f64, f64),
                    (0isize, isize),
                    (None, Option<NonNull<c_void>>),
                    (0i16, i16),
                    (0isize, isize),
                    (0isize, isize) => Option<NonNull<c_void>>
                ) {
                    msg_send!(app, sel_post, (ev, NonNull<c_void>), (1i8, i8) => ());
                }
            }
        }
    }

    unsafe extern "C" fn release_rgba_buffer(
        _info: Option<NonNull<c_void>>,
        data: *const c_void,
        size: usize,
    ) {
        if !data.is_null() && size > 0 {
            // SAFETY: `data` and `size` came from `Arc::into_raw` on an `Arc<[u8]>` slice.
            let slice_ptr = std::ptr::slice_from_raw_parts(data.cast::<u8>(), size);
            let _ = unsafe { Arc::from_raw(slice_ptr) };
        }
    }

    fn update_image_view(image_view: NonNull<c_void>, rgba: Arc<[u8]>) {
        let len = rgba.len();
        let raw_ptr = Arc::into_raw(rgba).cast::<u8>().cast::<c_void>();

        // SAFETY: `release_rgba_buffer` reclaims the boxed slice when CoreGraphics releases the provider.
        let Some(provider) =
            (unsafe { CGDataProviderCreateWithData(None, raw_ptr, len, release_rgba_buffer) })
        else {
            unsafe { release_rgba_buffer(None, raw_ptr, len) };
            return;
        };
        // SAFETY: Standard device RGB color space.
        let Some(space) = (unsafe { CGColorSpaceCreateDeviceRGB() }) else {
            unsafe { CGDataProviderRelease(provider) };
            return;
        };
        let bytes_per_row = (DISPLAY_WIDTH as usize) * 4;
        // SAFETY: `provider` holds `DISPLAY_WIDTH * DISPLAY_HEIGHT * 4` RGBA8 bytes.
        let cg_image = unsafe {
            CGImageCreate(
                DISPLAY_WIDTH as usize,
                DISPLAY_HEIGHT as usize,
                8,
                32,
                bytes_per_row,
                space,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
                provider,
                None,
                false,
                K_CG_RENDERING_INTENT_DEFAULT,
            )
        };
        unsafe {
            CGColorSpaceRelease(space);
            CGDataProviderRelease(provider);
        }
        let Some(cg_img) = cg_image else {
            return;
        };

        let Ok(ns_image_cls) = get_class(c"NSImage") else {
            unsafe { CGImageRelease(cg_img) };
            return;
        };
        let Ok(sel_alloc) = get_sel(c"alloc") else {
            unsafe { CGImageRelease(cg_img) };
            return;
        };
        let Ok(sel_init_cg) = get_sel(c"initWithCGImage:size:") else {
            unsafe { CGImageRelease(cg_img) };
            return;
        };
        let Ok(sel_set_image) = get_sel(c"setImage:") else {
            unsafe { CGImageRelease(cg_img) };
            return;
        };
        let Ok(sel_set_needs_display) = get_sel(c"setNeedsDisplay:") else {
            unsafe { CGImageRelease(cg_img) };
            return;
        };

        let size = NSSize {
            width: f64::from(DISPLAY_WIDTH),
            height: f64::from(DISPLAY_HEIGHT),
        };
        // SAFETY: Allocates and initializes an `NSImage` from `cg_img`, assigns it, forces redraw, then releases both.
        unsafe {
            if let Some(alloc_img) = msg_send!(ns_image_cls, sel_alloc => Option<NonNull<c_void>>) {
                if let Some(ns_img) = msg_send!(
                    alloc_img,
                    sel_init_cg,
                    (cg_img, NonNull<c_void>),
                    (size, NSSize) => Option<NonNull<c_void>>
                ) {
                    msg_send!(image_view, sel_set_image, (ns_img, NonNull<c_void>) => ());
                    msg_send!(image_view, sel_set_needs_display, (1i8, i8) => ());
                    objc_release(ns_img);
                }
            }
            CGImageRelease(cg_img);
        }
    }

    fn hit_test_event_in_view(view: NonNull<c_void>, event: NonNull<c_void>) -> Option<PadKey> {
        let sel_loc = get_sel(c"locationInWindow").ok()?;
        let sel_convert = get_sel(c"convertPoint:fromView:").ok()?;
        // SAFETY: Both `-locationInWindow` and `-convertPoint:fromView:` return 16-byte `NSPoint`
        // in registers on both arm64 and x86_64; `OwoSimContentView` is flipped (top-left origin).
        let local_pt: NSPoint = unsafe {
            let win_pt: NSPoint = msg_send!(event, sel_loc => NSPoint);
            msg_send!(view, sel_convert, (win_pt, NSPoint), (None, Option<NonNull<c_void>>) => NSPoint)
        };
        SimWindowLayout::canonical().hit_test_pad_key(local_pt.x, local_pt.y)
    }

    fn event_key_pad(event: NonNull<c_void>) -> Option<PadKey> {
        let sel_chars = get_sel(c"charactersIgnoringModifiers").ok()?;
        let sel_utf8 = get_sel(c"UTF8String").ok()?;
        // SAFETY: Reads UTF-8 key text from autoreleased `NSString*`.
        let ns_chars = unsafe { msg_send!(event, sel_chars => Option<NonNull<c_void>>) }?;
        let c_ptr = unsafe { msg_send!(ns_chars, sel_utf8 => *const c_char) };
        if c_ptr.is_null() {
            return None;
        }
        // SAFETY: `UTF8String` returns a valid NUL-terminated UTF-8 buffer for the autorelease pool's life.
        let s = unsafe { CStr::from_ptr(c_ptr) }.to_str().ok()?;
        map_sim_key_char(s)
    }

    unsafe extern "C" fn content_view_is_flipped(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> i8 {
        1
    }

    unsafe extern "C" fn content_view_accepts_first_responder(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> i8 {
        1
    }

    unsafe extern "C" fn content_view_mouse_down(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let Some(ev) = event else {
            return;
        };
        let hit = hit_test_event_in_view(this, ev);
        sync_input_masks_and_redraw(|ui| {
            ui.mouse_mask = hit.map_or(0, PadKey::bit);
        });
    }

    unsafe extern "C" fn content_view_mouse_dragged(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let Some(ev) = event else {
            return;
        };
        let hit = hit_test_event_in_view(this, ev);
        sync_input_masks_and_redraw(|ui| {
            ui.mouse_mask = hit.map_or(0, PadKey::bit);
        });
    }

    unsafe extern "C" fn content_view_mouse_up(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _event: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        sync_input_masks_and_redraw(|ui| {
            ui.mouse_mask = 0;
        });
    }

    unsafe extern "C" fn content_view_key_down(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let Some(ev) = event else {
            return;
        };
        if let Ok(sel_mods) = get_sel(c"modifierFlags") {
            // SAFETY: `-[NSEvent modifierFlags]` returns `NSEventModifierFlags` (`usize`).
            let mods: usize = unsafe { msg_send!(ev, sel_mods => usize) };
            if (mods & NS_EVENT_MODIFIER_FLAG_COMMAND) != 0 {
                return;
            }
        }
        if let Ok(sel_repeat) = get_sel(c"isARepeat") {
            // SAFETY: `-[NSEvent isARepeat]` returns BOOL (`i8`).
            let is_repeat: i8 = unsafe { msg_send!(ev, sel_repeat => i8) };
            if is_repeat != 0 {
                return;
            }
        }
        if let Some(key) = event_key_pad(ev) {
            sync_input_masks_and_redraw(|ui| {
                ui.keyboard_mask |= key.bit();
            });
        }
    }

    unsafe extern "C" fn content_view_key_up(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let Some(ev) = event else {
            return;
        };
        if let Some(key) = event_key_pad(ev) {
            sync_input_masks_and_redraw(|ui| {
                ui.keyboard_mask &= !key.bit();
            });
        }
    }

    unsafe extern "C" fn passthrough_view_hit_test(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _point: NSPoint,
    ) -> Option<NonNull<c_void>> {
        None
    }

    /// Coalesced main-runloop wakeup invoked strictly when [`SimWindowBridge`] publishes a new
    /// frame, flips availability, updates keycap state, or requests shutdown (`0 Hz` idle).
    fn schedule_main_thread_refresh() {
        if UI_WAKE_PENDING.swap(true, Ordering::SeqCst) {
            return;
        }
        let _pool = AutoreleasePool::push();
        let Some(slot) = ACTIVE_UI.get() else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
            return;
        };
        let Ok(guard) = slot.lock() else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
            return;
        };
        let Some(ref ui) = *guard else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
            return;
        };
        let Some(target) = NonNull::new(ui.target_ptr as *mut c_void) else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
            return;
        };
        let Ok(sel_refresh) = get_sel(c"onRefreshUI:") else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
            return;
        };

        // Call `performSelectorOnMainThread:` while holding `ACTIVE_UI` so Objective-C retains
        // `target` before `run_live_window` teardown can release it (`waitUntilDone: NO` never
        // re-enters `onRefreshUI:` synchronously).
        // SAFETY: `NSRunLoopCommonModes` is a constant Foundation `NSString*`; `NSArray` creates
        // an autoreleased single-element array inside `_pool`.
        let modes = unsafe {
            NSRunLoopCommonModes.and_then(|common_mode| {
                let arr_cls = get_class(c"NSArray").ok()?;
                let sel_arr = get_sel(c"arrayWithObject:").ok()?;
                msg_send!(
                    arr_cls,
                    sel_arr,
                    (common_mode, NonNull<c_void>) => Option<NonNull<c_void>>
                )
            })
        };
        if let (Some(modes_arr), Ok(sel_perf_modes)) = (
            modes,
            get_sel(c"performSelectorOnMainThread:withObject:waitUntilDone:modes:"),
        ) {
            // SAFETY: `target` is live under `ACTIVE_UI`; `modes_arr` is an autoreleased NSArray.
            unsafe {
                msg_send!(
                    target,
                    sel_perf_modes,
                    (sel_refresh, NonNull<c_void>),
                    (None, Option<NonNull<c_void>>),
                    (0_i8, i8),
                    (modes_arr, NonNull<c_void>) => ()
                );
            }
        } else if let Ok(sel_perf) =
            get_sel(c"performSelectorOnMainThread:withObject:waitUntilDone:")
        {
            // SAFETY: `target` is live under `ACTIVE_UI`.
            unsafe {
                msg_send!(
                    target,
                    sel_perf,
                    (sel_refresh, NonNull<c_void>),
                    (None, Option<NonNull<c_void>>),
                    (0_i8, i8) => ()
                );
            }
        } else {
            UI_WAKE_PENDING.store(false, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn on_refresh_ui(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _sender: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        // Clear pending flag with `SeqCst` BEFORE inspecting bridge state so concurrent ARM64
        // updates never lose a wakeup.
        UI_WAKE_PENDING.store(false, Ordering::SeqCst);
        let Some(slot) = ACTIVE_UI.get() else {
            return;
        };
        let mut title_update = None;
        let (stop_app, frame_update, keycap_update) = {
            let Ok(mut guard) = slot.lock() else {
                return;
            };
            let Some(ref mut ui) = *guard else {
                return;
            };
            if ui.bridge.is_shutdown() {
                (NonNull::new(ui.app_ptr as *mut c_void), None, None)
            } else {
                let available = ui.bridge.is_available();
                if ui.available != available {
                    ui.available = available;
                    ui.mouse_mask = 0;
                    ui.keyboard_mask = 0;
                    title_update = Some((ui.window_ptr, available));
                }
                let frame_update = if ui.bridge.frame_seq() != ui.last_seq.load(Ordering::Acquire) {
                    ui.bridge.snapshot_arc_with_seq().and_then(|(seq, rgba)| {
                        ui.last_seq.store(seq, Ordering::Release);
                        NonNull::new(ui.image_view_ptr as *mut c_void).map(|iv| (iv, rgba))
                    })
                } else {
                    None
                };
                let live_mask = ui.bridge.pressed_mask();
                let keycap_update = if live_mask != ui.rendered_pressed_mask {
                    ui.rendered_pressed_mask = live_mask;
                    Some((ui.content_view_ptr, ui.keycaps, live_mask))
                } else {
                    None
                };
                (None, frame_update, keycap_update)
            }
        };

        // Always invoke AppKit calls AFTER dropping `ACTIVE_UI` mutex to prevent re-entrant deadlocks.
        if let Some(app) = stop_app {
            stop_app_runloop(app);
        } else {
            if let Some((ptr, available)) = title_update {
                if let (Some(window), Ok(selector), Ok(title)) = (
                    NonNull::new(ptr as *mut c_void),
                    get_sel(c"setTitle:"),
                    rust_to_nsstring(window_title(available)),
                ) {
                    // SAFETY: The live window runs this reactive callback on the AppKit main thread.
                    unsafe { msg_send!(window, selector, (title, NonNull<c_void>) => ()) };
                }
            }
            if let Some((iv, rgba)) = frame_update {
                update_image_view(iv, rgba);
            }
            if let Some((cv_ptr, keycaps, mask)) = keycap_update {
                apply_keycap_visuals(cv_ptr, keycaps, mask);
            }
        }
    }

    unsafe extern "C" fn on_window_did_resign_key(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        release_all_held_keys();
    }

    unsafe extern "C" fn on_window_will_close(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        release_all_held_keys();
        let close_info = ACTIVE_UI.get().and_then(|slot| {
            let guard = slot.lock().ok()?;
            let ui = guard.as_ref()?;
            Some((Arc::clone(&ui.bridge), NonNull::new(ui.app_ptr as *mut c_void)))
        });
        // Drop `ACTIVE_UI` before `bridge.request_shutdown()` so `wake_ui()` never self-deadlocks.
        if let Some((bridge, maybe_app)) = close_info {
            bridge.request_shutdown();
            if let Some(app) = maybe_app {
                stop_app_runloop(app);
            }
        }
    }

    fn ensure_target_class() -> Result<NonNull<c_void>, HwError> {
        let cached = TARGET_CLASS.get_or_init(|| {
            let name = c"OwoSimWindowTarget";
            // SAFETY: Checks whether the dynamic class was already registered in this process.
            if let Some(existing) = unsafe { objc_getClass(name.as_ptr()) } {
                return Ok(existing.as_ptr() as usize);
            }
            let ns_object = get_class(c"NSObject").map_err(|e| e.to_string())?;
            // SAFETY: Registers a fresh `NSObject` subclass for reactive UI + window delegate callbacks.
            let cls = unsafe { objc_allocateClassPair(ns_object, name.as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair failed".to_owned())?;
            let sel_refresh = get_sel(c"onRefreshUI:").map_err(|e| e.to_string())?;
            let sel_close = get_sel(c"windowWillClose:").map_err(|e| e.to_string())?;
            let sel_resign = get_sel(c"windowDidResignKey:").map_err(|e| e.to_string())?;
            // SAFETY: Method signatures match `void (*)(id, SEL, id)` (`"v@:@"`).
            unsafe {
                if class_addMethod(
                    cls,
                    sel_refresh,
                    on_refresh_ui as *const c_void,
                    c"v@:@".as_ptr(),
                ) == 0
                    || class_addMethod(
                        cls,
                        sel_close,
                        on_window_will_close as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_resign,
                        on_window_did_resign_key as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                {
                    return Err("class_addMethod failed on OwoSimWindowTarget".to_owned());
                }
                objc_registerClassPair(cls);
            }
            Ok(cls.as_ptr() as usize)
        });

        match cached {
            Ok(addr) => NonNull::new(*addr as *mut c_void)
                .ok_or_else(|| HwError::SimWindow("invalid OwoSimWindowTarget class ptr".into())),
            Err(msg) => Err(HwError::SimWindow(msg.clone())),
        }
    }

    fn ensure_content_view_class() -> Result<NonNull<c_void>, HwError> {
        let cached = CONTENT_VIEW_CLASS.get_or_init(|| {
            let name = c"OwoSimContentView";
            // SAFETY: Checks whether `OwoSimContentView` was already registered in this process.
            if let Some(existing) = unsafe { objc_getClass(name.as_ptr()) } {
                return Ok(existing.as_ptr() as usize);
            }
            let ns_view = get_class(c"NSView").map_err(|e| e.to_string())?;
            let cls = unsafe { objc_allocateClassPair(ns_view, name.as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair failed for OwoSimContentView".to_owned())?;
            let sel_flipped = get_sel(c"isFlipped").map_err(|e| e.to_string())?;
            let sel_accepts = get_sel(c"acceptsFirstResponder").map_err(|e| e.to_string())?;
            let sel_mouse_down = get_sel(c"mouseDown:").map_err(|e| e.to_string())?;
            let sel_mouse_drag = get_sel(c"mouseDragged:").map_err(|e| e.to_string())?;
            let sel_mouse_up = get_sel(c"mouseUp:").map_err(|e| e.to_string())?;
            let sel_key_down = get_sel(c"keyDown:").map_err(|e| e.to_string())?;
            let sel_key_up = get_sel(c"keyUp:").map_err(|e| e.to_string())?;
            // SAFETY: Signatures match AppKit `NSView` responder methods.
            unsafe {
                if class_addMethod(
                    cls,
                    sel_flipped,
                    content_view_is_flipped as *const c_void,
                    c"c@:".as_ptr(),
                ) == 0
                    || class_addMethod(
                        cls,
                        sel_accepts,
                        content_view_accepts_first_responder as *const c_void,
                        c"c@:".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_mouse_down,
                        content_view_mouse_down as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_mouse_drag,
                        content_view_mouse_dragged as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_mouse_up,
                        content_view_mouse_up as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_key_down,
                        content_view_key_down as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_key_up,
                        content_view_key_up as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                {
                    return Err("class_addMethod failed on OwoSimContentView".to_owned());
                }
                objc_registerClassPair(cls);
            }
            Ok(cls.as_ptr() as usize)
        });

        match cached {
            Ok(addr) => NonNull::new(*addr as *mut c_void)
                .ok_or_else(|| HwError::SimWindow("invalid OwoSimContentView class ptr".into())),
            Err(msg) => Err(HwError::SimWindow(msg.clone())),
        }
    }

    fn ensure_passthrough_view_class() -> Result<NonNull<c_void>, HwError> {
        let cached = PASSTHROUGH_VIEW_CLASS.get_or_init(|| {
            let name = c"OwoSimPassthroughView";
            if let Some(existing) = unsafe { objc_getClass(name.as_ptr()) } {
                return Ok(existing.as_ptr() as usize);
            }
            let ns_view = get_class(c"NSView").map_err(|e| e.to_string())?;
            let cls =
                unsafe { objc_allocateClassPair(ns_view, name.as_ptr(), 0) }.ok_or_else(|| {
                    "objc_allocateClassPair failed for OwoSimPassthroughView".to_owned()
                })?;
            let sel_hit = get_sel(c"hitTest:").map_err(|e| e.to_string())?;
            // SAFETY: Signature matches `-(NSView *)hitTest:(NSPoint)point`.
            unsafe {
                if class_addMethod(
                    cls,
                    sel_hit,
                    passthrough_view_hit_test as *const c_void,
                    c"@@:{CGPoint=dd}".as_ptr(),
                ) == 0
                {
                    return Err("class_addMethod failed on OwoSimPassthroughView".to_owned());
                }
                objc_registerClassPair(cls);
            }
            Ok(cls.as_ptr() as usize)
        });

        match cached {
            Ok(addr) => NonNull::new(*addr as *mut c_void).ok_or_else(|| {
                HwError::SimWindow("invalid OwoSimPassthroughView class ptr".into())
            }),
            Err(msg) => Err(HwError::SimWindow(msg.clone())),
        }
    }

    pub fn run_live_window(bridge: Arc<SimWindowBridge>) -> Result<(), HwError> {
        let _pool = AutoreleasePool::push();

        // AppKit requires main-thread execution.
        let ns_thread_cls = get_class(c"NSThread")?;
        let sel_is_main = get_sel(c"isMainThread")?;
        // SAFETY: `+[NSThread isMainThread]` is thread-safe and returns BOOL (`i8`).
        let is_main: i8 = unsafe { msg_send!(ns_thread_cls, sel_is_main => i8) };
        if is_main == 0 {
            return Err(HwError::SimWindow(
                "run_sim_window must be called on the main thread".into(),
            ));
        }

        let ns_app_cls = get_class(c"NSApplication")?;
        let sel_shared = get_sel(c"sharedApplication")?;
        let sel_set_policy = get_sel(c"setActivationPolicy:")?;
        let sel_activate = get_sel(c"activateIgnoringOtherApps:")?;
        let sel_run = get_sel(c"run")?;
        let sel_alloc = get_sel(c"alloc")?;
        let sel_init = get_sel(c"init")?;

        // SAFETY: Retrieves singleton `NSApplication*`.
        let app = unsafe { msg_send!(ns_app_cls, sel_shared => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSApplication.sharedApplication nil".into()))?;
        // SAFETY: Enables regular foreground window policy for the explicit live simulator.
        let _: i8 = unsafe {
            msg_send!(app, sel_set_policy, (NS_APPLICATION_ACTIVATION_POLICY_REGULAR, isize) => i8)
        };

        let target_cls = ensure_target_class()?;
        let target_alloc = unsafe { msg_send!(target_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
            HwError::SimWindow("failed to allocate OwoSimWindowTarget".into())
        })?;
        let target_raw = unsafe { msg_send!(target_alloc, sel_init => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("failed to init OwoSimWindowTarget".into()))?;
        let target = OwnedObjc::from_owned(target_raw);

        // Create `640x560` NSWindow with `setReleasedWhenClosed:NO` for safe RAII drop.
        let ns_window_cls = get_class(c"NSWindow")?;
        let sel_init_win = get_sel(c"initWithContentRect:styleMask:backing:defer:")?;
        let sel_set_released = get_sel(c"setReleasedWhenClosed:")?;
        let sel_set_title = get_sel(c"setTitle:")?;
        let sel_center = get_sel(c"center")?;
        let sel_set_delegate = get_sel(c"setDelegate:")?;
        let sel_set_content_view = get_sel(c"setContentView:")?;
        let sel_make_first_responder = get_sel(c"makeFirstResponder:")?;
        let sel_make_key = get_sel(c"makeKeyAndOrderFront:")?;

        let win_rect = NSRect {
            origin: NSPoint { x: 120.0, y: 120.0 },
            size: NSSize {
                width: SIM_WINDOW_WIDTH,
                height: SIM_WINDOW_HEIGHT,
            },
        };
        let style =
            NS_WINDOW_STYLE_TITLED | NS_WINDOW_STYLE_CLOSABLE | NS_WINDOW_STYLE_MINIATURIZABLE;
        let win_alloc = unsafe { msg_send!(ns_window_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSWindow alloc failed".into()))?;
        let win_raw = unsafe {
            msg_send!(
                win_alloc,
                sel_init_win,
                (win_rect, NSRect),
                (style, usize),
                (NS_BACKING_STORE_BUFFERED, usize),
                (0i8, i8) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| HwError::SimWindow("NSWindow init failed".into()))?;
        let window = OwnedObjc::from_owned(win_raw);

        let palette = SimChassisPalette::canonical();
        let layout = SimWindowLayout::canonical();
        let available = bridge.is_available();
        let title = rust_to_nsstring(window_title(available))?;
        let chassis_bg = rgb8_to_nscolor(palette.chassis_bg_rgb8)?;
        let sel_set_bg = get_sel(c"setBackgroundColor:")?;
        let sel_set_titlebar_trans = get_sel(c"setTitlebarAppearsTransparent:")?;
        let sel_set_appearance = get_sel(c"setAppearance:")?;
        let dark_appearance = unsafe {
            NSAppearanceNameDarkAqua.and_then(|name| {
                let cls = get_class(c"NSAppearance").ok()?;
                let sel = get_sel(c"appearanceNamed:").ok()?;
                msg_send!(cls, sel, (name, NonNull<c_void>) => Option<NonNull<c_void>>)
            })
        };

        // Install interactive flipped `OwoSimContentView` as the window's contentView.
        let cv_cls = ensure_content_view_class()?;
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let cv_rect = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: SIM_WINDOW_WIDTH,
                height: SIM_WINDOW_HEIGHT,
            },
        };
        let cv_alloc = unsafe { msg_send!(cv_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("OwoSimContentView alloc failed".into()))?;
        let cv_raw = unsafe {
            msg_send!(cv_alloc, sel_init_frame, (cv_rect, NSRect) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| HwError::SimWindow("OwoSimContentView initWithFrame: failed".into()))?;
        let content_view = OwnedObjc::from_owned(cv_raw);

        // SAFETY: Valid NSWindow and NSString pointers; disabling releasedWhenClosed prevents double-free.
        unsafe {
            msg_send!(window.as_non_null(), sel_set_released, (0i8, i8) => ());
            msg_send!(window.as_non_null(), sel_set_title, (title, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_bg, (chassis_bg, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_titlebar_trans, (1i8, i8) => ());
            if let Some(app_dark) = dark_appearance {
                msg_send!(window.as_non_null(), sel_set_appearance, (app_dark, NonNull<c_void>) => ());
            }
            msg_send!(
                window.as_non_null(),
                sel_set_content_view,
                (content_view.as_non_null(), NonNull<c_void>) => ()
            );
            msg_send!(window.as_non_null(), sel_center => ());
            msg_send!(
                window.as_non_null(),
                sel_set_delegate,
                (target.as_non_null(), NonNull<c_void>) => ()
            );
        }

        // Create `600x450` NSImageView at canonical top-left `display_rect` with dark bezel.
        let ns_iv_cls = get_class(c"NSImageView")?;
        let sel_add_subview = get_sel(c"addSubview:")?;
        let sel_set_wants_layer = get_sel(c"setWantsLayer:")?;
        let sel_layer = get_sel(c"layer")?;
        let sel_set_border_width = get_sel(c"setBorderWidth:")?;
        let sel_set_border_color = get_sel(c"setBorderColor:")?;
        let sel_set_corner_radius = get_sel(c"setCornerRadius:")?;
        let sel_set_masks_to_bounds = get_sel(c"setMasksToBounds:")?;

        let screen_rect = NSRect {
            origin: NSPoint {
                x: layout.display_rect.x,
                y: layout.display_rect.y,
            },
            size: NSSize {
                width: layout.display_rect.width,
                height: layout.display_rect.height,
            },
        };
        let iv_alloc = unsafe { msg_send!(ns_iv_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSImageView alloc failed".into()))?;
        let iv_raw = unsafe {
            msg_send!(iv_alloc, sel_init_frame, (screen_rect, NSRect) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| HwError::SimWindow("NSImageView initWithFrame failed".into()))?;
        let image_view = OwnedObjc::from_owned(iv_raw);
        let bezel_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.bezel_border_rgb8)?)?;
        let amoled_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.amoled_bg_rgb8)?)?;
        // SAFETY: Adds image view to flipped content view and configures its dark bezel CALayer.
        unsafe {
            msg_send!(image_view.as_non_null(), sel_set_wants_layer, (1i8, i8) => ());
            if let Some(layer) =
                msg_send!(image_view.as_non_null(), sel_layer => Option<NonNull<c_void>>)
            {
                msg_send!(layer, sel_set_border_width, (palette.bezel_border_width, f64) => ());
                msg_send!(layer, sel_set_border_color, (bezel_cg, NonNull<c_void>) => ());
                msg_send!(layer, sel_set_bg, (amoled_cg, NonNull<c_void>) => ());
                msg_send!(layer, sel_set_corner_radius, (4.0f64, f64) => ());
                msg_send!(layer, sel_set_masks_to_bounds, (1i8, i8) => ());
            }
            msg_send!(
                content_view.as_non_null(),
                sel_add_subview,
                (image_view.as_non_null(), NonNull<c_void>) => ()
            );
        }

        // Create 3 tactile passthrough keycap views (`K1`, `K2`, `K3`) matching `SimWindowLayout`
        // so `OwoSimContentView` owns true mouseDown/mouseDragged/mouseUp + keyDown/keyUp tracking.
        let passthrough_cls = ensure_passthrough_view_class()?;
        let keycap_bg_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_bg_rgb8)?)?;
        let keycap_border_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_border_rgb8)?)?;
        let keycap_accent_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_accent_rgb8)?)?;

        let specs = [
            ("K1", "TALK", &layout.k1_rect, true),
            ("K2", "HOP / GAME", &layout.k2_rect, false),
            ("K3", "PET / OK", &layout.k3_rect, false),
        ];
        let mut owned_keycaps: Vec<OwnedObjc> = Vec::with_capacity(3);
        let mut keycap_slots = [KeycapUiSlot {
            view_ptr: 0,
            base_x: 0.0,
            base_y: 0.0,
            is_accent: false,
        }; 3];

        for (idx, (title_txt, sub_txt, rect, is_accent)) in specs.iter().enumerate() {
            let cap_rect = NSRect {
                origin: NSPoint {
                    x: rect.x,
                    y: rect.y,
                },
                size: NSSize {
                    width: rect.width,
                    height: rect.height,
                },
            };
            let cap_alloc =
                unsafe { msg_send!(passthrough_cls, sel_alloc => Option<NonNull<c_void>>) }
                    .ok_or_else(|| {
                        HwError::SimWindow("OwoSimPassthroughView alloc failed".into())
                    })?;
            let cap_raw = unsafe {
                msg_send!(cap_alloc, sel_init_frame, (cap_rect, NSRect) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| {
                HwError::SimWindow("OwoSimPassthroughView initWithFrame: failed".into())
            })?;
            let cap = OwnedObjc::from_owned(cap_raw);

            let primary_lbl = make_label(
                title_txt,
                NSRect {
                    origin: NSPoint { x: 0.0, y: 24.0 },
                    size: NSSize {
                        width: rect.width,
                        height: 22.0,
                    },
                },
                15.0,
                true,
                if *is_accent {
                    palette.keycap_accent_rgb8
                } else {
                    palette.keycap_label_rgb8
                },
            )?;
            let sub_lbl = make_label(
                sub_txt,
                NSRect {
                    origin: NSPoint { x: 0.0, y: 7.0 },
                    size: NSSize {
                        width: rect.width,
                        height: 16.0,
                    },
                },
                10.5,
                false,
                KEYCAP_SUBLABEL_RGB8,
            )?;

            let border_cg = if *is_accent {
                keycap_accent_cg
            } else {
                keycap_border_cg
            };
            // SAFETY: Configures tactile dark keycap CALayer and attaches labels + subview.
            unsafe {
                msg_send!(cap.as_non_null(), sel_set_wants_layer, (1i8, i8) => ());
                if let Some(layer) =
                    msg_send!(cap.as_non_null(), sel_layer => Option<NonNull<c_void>>)
                {
                    msg_send!(layer, sel_set_bg, (keycap_bg_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_color, (border_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_width, (1.5f64, f64) => ());
                    msg_send!(layer, sel_set_corner_radius, (8.0f64, f64) => ());
                    msg_send!(layer, sel_set_masks_to_bounds, (1i8, i8) => ());
                }
                msg_send!(
                    cap.as_non_null(),
                    sel_add_subview,
                    (primary_lbl.as_non_null(), NonNull<c_void>) => ()
                );
                msg_send!(
                    cap.as_non_null(),
                    sel_add_subview,
                    (sub_lbl.as_non_null(), NonNull<c_void>) => ()
                );
                msg_send!(
                    content_view.as_non_null(),
                    sel_add_subview,
                    (cap.as_non_null(), NonNull<c_void>) => ()
                );
            }
            keycap_slots[idx] = KeycapUiSlot {
                view_ptr: cap.as_non_null().as_ptr() as usize,
                base_x: rect.x,
                base_y: rect.y,
                is_accent: *is_accent,
            };
            owned_keycaps.push(cap);
        }

        // Snapshot `(seq, Arc<[u8]>)` atomically before initializing `last_seq` so no boot frame drops.
        let initial_seq = if let Some((seq, initial_rgba)) = bridge.snapshot_arc_with_seq() {
            update_image_view(image_view.as_non_null(), initial_rgba);
            seq
        } else {
            bridge.frame_seq()
        };

        UI_WAKE_PENDING.store(false, Ordering::SeqCst);
        let ui_slot = ACTIVE_UI.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = ui_slot.lock() {
            *guard = Some(ActiveSimUi {
                window_ptr: window.as_non_null().as_ptr() as usize,
                target_ptr: target.as_non_null().as_ptr() as usize,
                available,
                bridge: Arc::clone(&bridge),
                content_view_ptr: content_view.as_non_null().as_ptr() as usize,
                image_view_ptr: image_view.as_non_null().as_ptr() as usize,
                keycaps: keycap_slots,
                app_ptr: app.as_ptr() as usize,
                last_seq: AtomicU64::new(initial_seq),
                mouse_mask: 0,
                keyboard_mask: 0,
                rendered_pressed_mask: 0,
            });
        }
        bridge.set_ui_waker(Some(Arc::new(schedule_main_thread_refresh)));
        // Catch any frame, availability, or shutdown change that arrived before `set_ui_waker`.
        if bridge.is_shutdown()
            || bridge.frame_seq() != initial_seq
            || bridge.is_available() != available
        {
            schedule_main_thread_refresh();
        }

        // SAFETY: Makes interactive content view first responder, brings window forward, runs loop.
        unsafe {
            let _: i8 = msg_send!(
                window.as_non_null(),
                sel_make_first_responder,
                (content_view.as_non_null(), NonNull<c_void>) => i8
            );
            msg_send!(window.as_non_null(), sel_make_key, (None, Option<NonNull<c_void>>) => ());
            msg_send!(app, sel_activate, (1i8, i8) => ());
            msg_send!(app, sel_run => ());
            // Clear delegate cleanly before OwnedObjc drops.
            msg_send!(
                window.as_non_null(),
                sel_set_delegate,
                (None, Option<NonNull<c_void>>) => ()
            );
        }

        bridge.set_ui_waker(None);
        if let Ok(mut guard) = ui_slot.lock() {
            *guard = None;
        }
        UI_WAKE_PENDING.store(false, Ordering::SeqCst);
        drop(owned_keycaps);
        bridge.request_shutdown();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::EventReactor;
    use std::time::Duration;

    #[test]
    fn sim_chassis_palette_and_canonical_layout_match_spec() {
        let palette = SimChassisPalette::default();
        assert_eq!(palette.chassis_bg_rgb8, (0x12, 0x0f, 0x0d));
        assert_eq!(palette.bezel_border_rgb8, (0x5c, 0x49, 0x38));
        assert!((palette.bezel_border_width - 2.0).abs() < f64::EPSILON);
        assert_eq!(palette.keycap_label_rgb8, (0xf3, 0xea, 0xdc));
        assert_eq!(palette.keycap_accent_rgb8, (0xf5, 0x9e, 0x0b));

        let layout = SimWindowLayout::canonical();
        assert_eq!(layout.display_rect.width, 600.0);
        assert_eq!(layout.display_rect.height, 450.0);
        assert_eq!(layout.hit_test_pad_key(30.0, 500.0), Some(PadKey::K1));
        assert_eq!(layout.hit_test_pad_key(240.0, 500.0), Some(PadKey::K2));
        assert_eq!(layout.hit_test_pad_key(450.0, 500.0), Some(PadKey::K3));
    }

    #[test]
    fn sim_window_bridge_reactive_ui_and_worker_wakers_fire_only_on_changes()
    -> Result<(), HwError> {
        let bridge = SimWindowBridge::new_client();
        let ui_wakes = Arc::new(AtomicU64::new(0));
        let ui_wakes_cb = Arc::clone(&ui_wakes);
        bridge.set_ui_waker(Some(Arc::new(move || {
            ui_wakes_cb.fetch_add(1, Ordering::AcqRel);
        })));

        let mut reactor = EventReactor::new()?;
        bridge.set_worker_waker(Some(reactor.waker()));

        // No-op availability change (false -> false) triggers 0 UI wakes.
        bridge.set_available(false);
        assert_eq!(ui_wakes.load(Ordering::Acquire), 0);

        // Availability flip (false -> true) triggers 1 UI wake.
        bridge.set_available(true);
        assert_eq!(ui_wakes.load(Ordering::Acquire), 1);
        bridge.set_available(true);
        assert_eq!(ui_wakes.load(Ordering::Acquire), 1);

        // Frame publish triggers 1 UI wake.
        bridge.publish_rgba_frame(vec![0u8; (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize) * 4]);
        assert_eq!(ui_wakes.load(Ordering::Acquire), 2);

        // Key press wakes both UI and worker reactor; duplicate press wakes neither.
        assert!(bridge.push_key_event(PadKey::K1, true));
        assert_eq!(ui_wakes.load(Ordering::Acquire), 3);
        let mut events = Vec::new();
        let n = reactor.wait(&mut events, Some(Duration::from_millis(50)))?;
        assert!(n >= 1);
        assert!(events.iter().any(|ev| ev.wake));

        assert!(!bridge.push_key_event(PadKey::K1, true));
        assert_eq!(ui_wakes.load(Ordering::Acquire), 3);

        // Shutdown wakes both UI and worker reactor.
        bridge.request_shutdown();
        assert_eq!(ui_wakes.load(Ordering::Acquire), 4);
        events.clear();
        let n_shut = reactor.wait(&mut events, Some(Duration::from_millis(50)))?;
        assert!(n_shut >= 1);
        assert!(events.iter().any(|ev| ev.wake));
        Ok(())
    }

    #[test]
    fn ui_waker_locking_ui_mutex_never_deadlocks_on_key_or_shutdown_transitions()
    -> Result<(), HwError> {
        // Ratchet for the ACTIVE_UI re-entrancy rule: bridge mutations must run AFTER dropping
        // the UI mutex so a `ui_waker` acquiring that same non-reentrant mutex never deadlocks.
        let ui_mutex = Arc::new(Mutex::new(0u64));
        let bridge = Arc::new(SimWindowBridge::new());
        let waker_mutex = Arc::clone(&ui_mutex);
        bridge.set_ui_waker(Some(Arc::new(move || {
            if let Ok(mut count) = waker_mutex.lock() {
                *count += 1;
            }
        })));

        // Mirror `sync_input_masks_and_redraw`: compute under mutex, drop guard, then push keys.
        let cloned_bridge = {
            let _guard = ui_mutex
                .lock()
                .map_err(|_| HwError::SimWindow("lock poisoned".into()))?;
            Arc::clone(&bridge)
        };
        assert!(cloned_bridge.push_key_event(PadKey::K1, true));
        assert!(cloned_bridge.push_key_event(PadKey::K1, false));

        // Mirror `on_window_will_close`: clone bridge under mutex, drop guard, then shutdown.
        let close_bridge = {
            let _guard = ui_mutex
                .lock()
                .map_err(|_| HwError::SimWindow("lock poisoned".into()))?;
            Arc::clone(&bridge)
        };
        close_bridge.request_shutdown();

        let wakes = *ui_mutex
            .lock()
            .map_err(|_| HwError::SimWindow("lock poisoned".into()))?;
        assert_eq!(wakes, 3);
        Ok(())
    }
}
