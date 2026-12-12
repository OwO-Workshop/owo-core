//! Adapter 3 — Live Virtual Hardware Simulator Window (`owo hw sim` / `--sim-window`).
//!
//! Renders the exact `600x450` RGB565 virtual display canvas plus 3 clickable `OwO Pad`
//! hardware buttons (`k1`, `k2`, `k3`) inside a native macOS AppKit `NSWindow` using zero-dep
//! Objective-C / AppKit / CoreGraphics FFI, wired end-to-end through `owod`.
//!
//! Strictly gated behind explicit `--sim-window` launch so `cargo test` runs 100% headlessly
//! with zero window popup or focus steal.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};

use crate::error::HwError;
use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};
use crate::usb::PadKey;

/// Simulator window logical width (`600 px` canvas + `20 px` horizontal margins).
pub const SIM_WINDOW_WIDTH: f64 = 640.0;

/// Simulator window logical height (`450 px` canvas + `54 px` buttons + margins).
pub const SIM_WINDOW_HEIGHT: f64 = 560.0;

/// Deterministic geometry & hit-test layout for the virtual hardware simulator window.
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
                id: "sim.display".to_owned(),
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

/// Clickable key action emitted from the live simulator window into the broker event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimKeyAction {
    pub key: PadKey,
    pub pressed: bool,
}

/// Lock-light shared state bridging the background `owod` RPC loop and the AppKit UI thread.
#[derive(Debug)]
pub struct SimWindowBridge {
    frame_seq: AtomicU64,
    rgba_frame: Mutex<Vec<u8>>,
    pending_keys: Mutex<VecDeque<SimKeyAction>>,
    shutdown: AtomicBool,
}

impl Default for SimWindowBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl SimWindowBridge {
    /// Creates a bridge initialized with a dark `600x450` RGBA8 canvas.
    #[must_use]
    pub fn new() -> Self {
        let pixel_count = (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize);
        let mut init_rgba = vec![0u8; pixel_count * 4];
        for px in init_rgba.as_chunks_mut::<4>().0 {
            px[0] = 16;
            px[1] = 18;
            px[2] = 24;
            px[3] = 255;
        }
        Self {
            frame_seq: AtomicU64::new(1),
            rgba_frame: Mutex::new(init_rgba),
            pending_keys: Mutex::new(VecDeque::new()),
            shutdown: AtomicBool::new(false),
        }
    }

    /// Publishes a newly rasterized `600x450` RGBA8 frame for the simulator window to present.
    pub fn publish_rgba_frame(&self, rgba: Vec<u8>) {
        let expected = (DISPLAY_WIDTH as usize) * (DISPLAY_HEIGHT as usize) * 4;
        if rgba.len() != expected {
            return;
        }
        if let Ok(mut guard) = self.rgba_frame.lock() {
            *guard = rgba;
            self.frame_seq.fetch_add(1, Ordering::Release);
        }
    }

    #[must_use]
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq.load(Ordering::Acquire)
    }

    /// Clones the latest `600x450` RGBA8 framebuffer snapshot for AppKit presentation.
    #[must_use]
    pub fn snapshot_rgba(&self) -> Option<Vec<u8>> {
        self.rgba_frame.lock().ok().map(|g| g.clone())
    }

    /// Queues a hardware key press/release triggered by clicking `k1`/`k2`/`k3` in the window.
    pub fn push_key_click(&self, key: PadKey) {
        if let Ok(mut q) = self.pending_keys.lock() {
            if q.len() < 128 {
                q.push_back(SimKeyAction { key, pressed: true });
                q.push_back(SimKeyAction {
                    key,
                    pressed: false,
                });
            }
        }
    }

    /// Drains pending hardware key actions for emission over `owod` `events.emit("hw.input.key")`.
    #[must_use]
    pub fn drain_key_actions(&self) -> Vec<SimKeyAction> {
        self.pending_keys
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

/// Runs the native macOS AppKit live Virtual Hardware Simulator window on the main thread.
///
/// Displays the `600x450` live RGB565 framebuffer and 3 clickable `K1`/`K2`/`K3` buttons wired
/// into `bridge`. Blocks until the window closes or `bridge.request_shutdown()` is called.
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
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use super::{SIM_WINDOW_HEIGHT, SIM_WINDOW_WIDTH, SimWindowBridge};
    use crate::error::HwError;
    use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};
    use crate::usb::PadKey;

    const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
    const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
    const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
    const NS_WINDOW_STYLE_MINIATURIZABLE: usize = 1 << 2;
    const NS_BACKING_STORE_BUFFERED: usize = 2;
    const NS_BEZEL_STYLE_ROUNDED: usize = 1;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_RENDERING_INTENT_DEFAULT: u32 = 0;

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

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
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

    struct ActiveSimUi {
        bridge: Arc<SimWindowBridge>,
        image_view_ptr: usize,
        app_ptr: usize,
        last_seq: AtomicU64,
    }

    static ACTIVE_UI: OnceLock<Mutex<Option<ActiveSimUi>>> = OnceLock::new();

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

    unsafe extern "C" fn release_rgba_buffer(
        _info: Option<NonNull<c_void>>,
        data: *const c_void,
        size: usize,
    ) {
        if !data.is_null() && size > 0 {
            // SAFETY: `data` was allocated via `Vec::into_boxed_slice` + `Box::into_raw` with exact `size`.
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(data.cast_mut().cast::<u8>(), size);
            let _ = unsafe { Box::from_raw(slice_ptr) };
        }
    }

    fn update_image_view(image_view: NonNull<c_void>, rgba: Vec<u8>) {
        let len = rgba.len();
        let boxed: Box<[u8]> = rgba.into_boxed_slice();
        let raw_ptr = Box::into_raw(boxed).cast::<u8>().cast_const().cast::<c_void>();

        // SAFETY: `release_rgba_buffer` reclaims the boxed slice when CoreGraphics releases the provider.
        let Some(provider) = (unsafe {
            CGDataProviderCreateWithData(None, raw_ptr, len, release_rgba_buffer)
        }) else {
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

        let size = NSSize {
            width: f64::from(DISPLAY_WIDTH),
            height: f64::from(DISPLAY_HEIGHT),
        };
        // SAFETY: Allocates and initializes an `NSImage` from `cg_img`, assigns it, then releases both.
        unsafe {
            if let Some(alloc_img) = msg_send!(ns_image_cls, sel_alloc => Option<NonNull<c_void>>) {
                if let Some(ns_img) = msg_send!(
                    alloc_img,
                    sel_init_cg,
                    (cg_img, NonNull<c_void>),
                    (size, NSSize) => Option<NonNull<c_void>>
                ) {
                    msg_send!(image_view, sel_set_image, (ns_img, NonNull<c_void>) => ());
                    objc_release(ns_img);
                }
            }
            CGImageRelease(cg_img);
        }
    }

    unsafe extern "C" fn on_pad_button_click(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        sender: Option<NonNull<c_void>>,
    ) {
        let Some(btn) = sender else {
            return;
        };
        let Ok(sel_tag) = get_sel(c"tag") else {
            return;
        };
        // SAFETY: `sender` is an `NSButton*` responding to `-tag`.
        let tag: isize = unsafe { msg_send!(btn, sel_tag => isize) };
        let Some(key) = u8::try_from(tag).ok().and_then(PadKey::from_index) else {
            return;
        };
        if let Some(slot) = ACTIVE_UI.get() {
            if let Ok(guard) = slot.lock() {
                if let Some(ref ui) = *guard {
                    ui.bridge.push_key_click(key);
                }
            }
        }
    }

    unsafe extern "C" fn on_refresh_timer(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _timer: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let Some(slot) = ACTIVE_UI.get() else {
            return;
        };
        let Ok(guard) = slot.lock() else {
            return;
        };
        let Some(ref ui) = *guard else {
            return;
        };
        if ui.bridge.is_shutdown() {
            if let Some(app) = NonNull::new(ui.app_ptr as *mut c_void) {
                if let Ok(sel_term) = get_sel(c"terminate:") {
                    // SAFETY: Terminates the NSApplication run loop cleanly on shutdown.
                    unsafe { msg_send!(app, sel_term, (None, Option<NonNull<c_void>>) => ()) };
                }
            }
            return;
        }
        let seq = ui.bridge.frame_seq();
        if seq != ui.last_seq.load(Ordering::Acquire) {
            if let Some(rgba) = ui.bridge.snapshot_rgba() {
                if let Some(iv) = NonNull::new(ui.image_view_ptr as *mut c_void) {
                    update_image_view(iv, rgba);
                    ui.last_seq.store(seq, Ordering::Release);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_will_close(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        if let Some(slot) = ACTIVE_UI.get() {
            if let Ok(guard) = slot.lock() {
                if let Some(ref ui) = *guard {
                    ui.bridge.request_shutdown();
                    if let Some(app) = NonNull::new(ui.app_ptr as *mut c_void) {
                        if let Ok(sel_term) = get_sel(c"terminate:") {
                            // SAFETY: Stops NSApplication when user closes the simulator window.
                            unsafe {
                                msg_send!(app, sel_term, (None, Option<NonNull<c_void>>) => ());
                            }
                        }
                    }
                }
            }
        }
    }

    fn ensure_target_class() -> Result<NonNull<c_void>, HwError> {
        let name = c"OwoSimWindowTarget";
        // SAFETY: Checks whether the dynamic class was already registered in this process.
        if let Some(existing) = unsafe { objc_getClass(name.as_ptr()) } {
            return Ok(existing);
        }
        let ns_object = get_class(c"NSObject")?;
        // SAFETY: Registers a fresh `NSObject` subclass for button + timer + window delegate callbacks.
        let cls = unsafe { objc_allocateClassPair(ns_object, name.as_ptr(), 0) }
            .ok_or_else(|| HwError::SimWindow("objc_allocateClassPair failed".into()))?;
        let sel_click = get_sel(c"onPadClick:")?;
        let sel_tick = get_sel(c"onRefreshTick:")?;
        let sel_close = get_sel(c"windowWillClose:")?;
        // SAFETY: Method signatures match `void (*)(id, SEL, id)` (`"v@:@"`).
        unsafe {
            let _ = class_addMethod(
                cls,
                sel_click,
                on_pad_button_click as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                cls,
                sel_tick,
                on_refresh_timer as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                cls,
                sel_close,
                on_window_will_close as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
        }
        Ok(cls)
    }

    pub fn run_live_window(bridge: Arc<SimWindowBridge>) -> Result<(), HwError> {
        let _pool = AutoreleasePool::push();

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
            .ok_or_else(|| HwError::SimWindow("failed to allocate OwoSimWindowTarget".into()))?;
        let target = unsafe { msg_send!(target_alloc, sel_init => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("failed to init OwoSimWindowTarget".into()))?;

        // Create `640x560` NSWindow.
        let ns_window_cls = get_class(c"NSWindow")?;
        let sel_init_win = get_sel(c"initWithContentRect:styleMask:backing:defer:")?;
        let sel_set_title = get_sel(c"setTitle:")?;
        let sel_center = get_sel(c"center")?;
        let sel_set_delegate = get_sel(c"setDelegate:")?;
        let sel_content_view = get_sel(c"contentView")?;
        let sel_make_key = get_sel(c"makeKeyAndOrderFront:")?;

        let win_rect = NSRect {
            origin: NSPoint { x: 120.0, y: 120.0 },
            size: NSSize {
                width: SIM_WINDOW_WIDTH,
                height: SIM_WINDOW_HEIGHT,
            },
        };
        let style = NS_WINDOW_STYLE_TITLED | NS_WINDOW_STYLE_CLOSABLE | NS_WINDOW_STYLE_MINIATURIZABLE;
        let win_alloc = unsafe { msg_send!(ns_window_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSWindow alloc failed".into()))?;
        let window = unsafe {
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

        let title = rust_to_nsstring("OwO Virtual Hardware Simulator (600x450 + Pad)")?;
        // SAFETY: Valid NSWindow and NSString pointers.
        unsafe {
            msg_send!(window, sel_set_title, (title, NonNull<c_void>) => ());
            msg_send!(window, sel_center => ());
            msg_send!(window, sel_set_delegate, (target, NonNull<c_void>) => ());
        }
        let content_view = unsafe { msg_send!(window, sel_content_view => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSWindow contentView nil".into()))?;

        // Create `600x450` NSImageView at top (`y = 90` in AppKit bottom-left coordinates).
        let ns_iv_cls = get_class(c"NSImageView")?;
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let sel_add_subview = get_sel(c"addSubview:")?;
        let screen_rect = NSRect {
            origin: NSPoint { x: 20.0, y: 90.0 },
            size: NSSize {
                width: f64::from(DISPLAY_WIDTH),
                height: f64::from(DISPLAY_HEIGHT),
            },
        };
        let iv_alloc = unsafe { msg_send!(ns_iv_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSImageView alloc failed".into()))?;
        let image_view = unsafe {
            msg_send!(iv_alloc, sel_init_frame, (screen_rect, NSRect) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| HwError::SimWindow("NSImageView initWithFrame failed".into()))?;
        // SAFETY: Adds image view to window's content view.
        unsafe {
            msg_send!(content_view, sel_add_subview, (image_view, NonNull<c_void>) => ());
        }

        // Create 3 clickable `NSButton` controls (`K1`, `K2`, `K3`) along the bottom row.
        let ns_btn_cls = get_class(c"NSButton")?;
        let sel_set_bezel = get_sel(c"setBezelStyle:")?;
        let sel_set_tag = get_sel(c"setTag:")?;
        let sel_set_target = get_sel(c"setTarget:")?;
        let sel_set_action = get_sel(c"setAction:")?;
        let sel_click = get_sel(c"onPadClick:")?;

        let button_specs = [
            ("K1", 0isize, 20.0),
            ("K2", 1isize, 227.0),
            ("K3", 2isize, 434.0),
        ];
        for (label, tag, x) in button_specs {
            let btn_rect = NSRect {
                origin: NSPoint { x, y: 20.0 },
                size: NSSize {
                    width: 186.0,
                    height: 54.0,
                },
            };
            let btn_alloc = unsafe { msg_send!(ns_btn_cls, sel_alloc => Option<NonNull<c_void>>) }
                .ok_or_else(|| HwError::SimWindow("NSButton alloc failed".into()))?;
            let btn = unsafe {
                msg_send!(btn_alloc, sel_init_frame, (btn_rect, NSRect) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| HwError::SimWindow("NSButton initWithFrame failed".into()))?;
            let ns_label = rust_to_nsstring(label)?;
            // SAFETY: Configures button title, bezel, tag, target/action, and adds to content view.
            unsafe {
                msg_send!(btn, sel_set_title, (ns_label, NonNull<c_void>) => ());
                msg_send!(btn, sel_set_bezel, (NS_BEZEL_STYLE_ROUNDED, usize) => ());
                msg_send!(btn, sel_set_tag, (tag, isize) => ());
                msg_send!(btn, sel_set_target, (target, NonNull<c_void>) => ());
                msg_send!(btn, sel_set_action, (sel_click, NonNull<c_void>) => ());
                msg_send!(content_view, sel_add_subview, (btn, NonNull<c_void>) => ());
                objc_release(btn);
            }
        }

        if let Some(initial_rgba) = bridge.snapshot_rgba() {
            update_image_view(image_view, initial_rgba);
        }
        let initial_seq = bridge.frame_seq();
        let ui_slot = ACTIVE_UI.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = ui_slot.lock() {
            *guard = Some(ActiveSimUi {
                bridge: Arc::clone(&bridge),
                image_view_ptr: image_view.as_ptr() as usize,
                app_ptr: app.as_ptr() as usize,
                last_seq: AtomicU64::new(initial_seq),
            });
        }

        // Schedule 60 Hz `NSTimer` polling shared framebuffer dirty flag.
        let ns_timer_cls = get_class(c"NSTimer")?;
        let sel_timer = get_sel(c"scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:")?;
        let sel_tick = get_sel(c"onRefreshTick:")?;
        // SAFETY: Creates repeating main-runloop timer targeting `target`.
        let _timer = unsafe {
            msg_send!(
                ns_timer_cls,
                sel_timer,
                (1.0 / 60.0, f64),
                (target, NonNull<c_void>),
                (sel_tick, NonNull<c_void>),
                (None, Option<NonNull<c_void>>),
                (1i8, i8) => Option<NonNull<c_void>>
            )
        };

        // SAFETY: Brings simulator window forward and enters main AppKit run loop.
        unsafe {
            msg_send!(window, sel_make_key, (None, Option<NonNull<c_void>>) => ());
            msg_send!(app, sel_activate, (1i8, i8) => ());
            msg_send!(app, sel_run => ());
            objc_release(image_view);
            objc_release(window);
            objc_release(target);
        }

        if let Ok(mut guard) = ui_slot.lock() {
            *guard = None;
        }
        bridge.request_shutdown();
        Ok(())
    }
}
