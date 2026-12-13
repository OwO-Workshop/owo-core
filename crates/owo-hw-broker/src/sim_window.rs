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
/// `layout_rects`, `hw.inject` `PointerClick`, and Adapter 3's AppKit `NSWindow`.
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
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use super::{SIM_WINDOW_HEIGHT, SIM_WINDOW_WIDTH, SimChassisPalette, SimWindowBridge};
    use crate::error::HwError;
    use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};
    use crate::usb::PadKey;

    const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
    const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
    const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
    const NS_WINDOW_STYLE_MINIATURIZABLE: usize = 1 << 2;
    const NS_BACKING_STORE_BUFFERED: usize = 2;
    const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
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
    unsafe extern "C" {
        static NSForegroundColorAttributeName: Option<NonNull<c_void>>;
        static NSFontAttributeName: Option<NonNull<c_void>>;
        static NSAppearanceNameDarkAqua: Option<NonNull<c_void>>;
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

    struct ActiveSimUi {
        bridge: Arc<SimWindowBridge>,
        image_view_ptr: usize,
        app_ptr: usize,
        timer_ptr: usize,
        last_seq: AtomicU64,
    }

    static ACTIVE_UI: OnceLock<Mutex<Option<ActiveSimUi>>> = OnceLock::new();
    static TARGET_CLASS: OnceLock<Result<usize, String>> = OnceLock::new();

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
        unsafe { msg_send!(cls, sel, (r, f64), (g, f64), (b, f64), (1.0f64, f64) => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSColor colorWithRed:green:blue:alpha: returned nil".into()))
    }

    fn nscolor_to_cgcolor(ns_color: NonNull<c_void>) -> Result<NonNull<c_void>, HwError> {
        let sel = get_sel(c"CGColor")?;
        // SAFETY: `ns_color` is a valid sRGB `NSColor` responding to `-CGColor`.
        unsafe { msg_send!(ns_color, sel => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSColor CGColor returned nil".into()))
    }

    fn style_keycap_title(label: &str, text_rgb: (u8, u8, u8)) -> Result<OwnedObjc, HwError> {
        let ns_label = rust_to_nsstring(label)?;
        let ns_color = rgb8_to_nscolor(text_rgb)?;
        let font_cls = get_class(c"NSFont")?;
        let sel_bold = get_sel(c"boldSystemFontOfSize:")?;
        // SAFETY: `+[NSFont boldSystemFontOfSize:]` returns an autoreleased `NSFont*`.
        let font = unsafe { msg_send!(font_cls, sel_bold, (15.0f64, f64) => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSFont boldSystemFontOfSize: returned nil".into()))?;

        let dict_cls = get_class(c"NSMutableDictionary")?;
        let sel_dict = get_sel(c"dictionary")?;
        let sel_set_obj = get_sel(c"setObject:forKey:")?;
        // SAFETY: Creates an autoreleased `NSMutableDictionary` and populates font & color keys.
        let attrs = unsafe { msg_send!(dict_cls, sel_dict => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSMutableDictionary dictionary returned nil".into()))?;
        // SAFETY: AppKit global string constants (`NSForegroundColorAttributeName`, `NSFontAttributeName`).
        unsafe {
            if let Some(fg_key) = NSForegroundColorAttributeName {
                msg_send!(attrs, sel_set_obj, (ns_color, NonNull<c_void>), (fg_key, NonNull<c_void>) => ());
            }
            if let Some(font_key) = NSFontAttributeName {
                msg_send!(attrs, sel_set_obj, (font, NonNull<c_void>), (font_key, NonNull<c_void>) => ());
            }
        }

        let attr_cls = get_class(c"NSAttributedString")?;
        let sel_alloc = get_sel(c"alloc")?;
        let sel_init_str = get_sel(c"initWithString:attributes:")?;
        let alloc = unsafe { msg_send!(attr_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| HwError::SimWindow("NSAttributedString alloc failed".into()))?;
        let attr_raw = unsafe {
            msg_send!(
                alloc,
                sel_init_str,
                (ns_label, NonNull<c_void>),
                (attrs, NonNull<c_void>) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| HwError::SimWindow("NSAttributedString initWithString:attributes: failed".into()))?;
        Ok(OwnedObjc::from_owned(attr_raw))
    }

    /// Stops `[NSApp run]` cleanly without calling `exit(0)` and without holding `ACTIVE_UI`.
    fn stop_app_runloop(app: NonNull<c_void>, timer: Option<NonNull<c_void>>) {
        if let Some(t) = timer {
            if let Ok(sel_inv) = get_sel(c"invalidate") {
                // SAFETY: Breaks the timer's strong reference to `target`.
                unsafe { msg_send!(t, sel_inv => ()) };
            }
        }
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
            // SAFETY: `data` was allocated via `Vec::into_boxed_slice` + `Box::into_raw` with exact `size`.
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(data.cast_mut().cast::<u8>(), size);
            let _ = unsafe { Box::from_raw(slice_ptr) };
        }
    }

    fn update_image_view(image_view: NonNull<c_void>, rgba: Vec<u8>) {
        let len = rgba.len();
        let boxed: Box<[u8]> = rgba.into_boxed_slice();
        let raw_ptr = Box::into_raw(boxed)
            .cast::<u8>()
            .cast_const()
            .cast::<c_void>();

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
        let (stop_pair, frame_update) = {
            let Ok(guard) = slot.lock() else {
                return;
            };
            let Some(ref ui) = *guard else {
                return;
            };
            if ui.bridge.is_shutdown() {
                (
                    Some((
                        NonNull::new(ui.app_ptr as *mut c_void),
                        NonNull::new(ui.timer_ptr as *mut c_void),
                    )),
                    None,
                )
            } else {
                let seq = ui.bridge.frame_seq();
                if seq != ui.last_seq.load(Ordering::Acquire) {
                    ui.last_seq.store(seq, Ordering::Release);
                    (
                        None,
                        ui.bridge
                            .snapshot_rgba()
                            .and_then(|rgba| NonNull::new(ui.image_view_ptr as *mut c_void).map(|iv| (iv, rgba))),
                    )
                } else {
                    (None, None)
                }
            }
        };

        // Always invoke AppKit calls AFTER dropping `ACTIVE_UI` mutex to prevent re-entrant deadlocks.
        if let Some((Some(app), timer)) = stop_pair {
            stop_app_runloop(app, timer);
        } else if let Some((iv, rgba)) = frame_update {
            update_image_view(iv, rgba);
        }
    }

    unsafe extern "C" fn on_window_will_close(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let stop_pair = ACTIVE_UI.get().and_then(|slot| {
            let guard = slot.lock().ok()?;
            let ui = guard.as_ref()?;
            ui.bridge.request_shutdown();
            Some((
                NonNull::new(ui.app_ptr as *mut c_void),
                NonNull::new(ui.timer_ptr as *mut c_void),
            ))
        });
        if let Some((Some(app), timer)) = stop_pair {
            stop_app_runloop(app, timer);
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
            // SAFETY: Registers a fresh `NSObject` subclass for button + timer + delegate callbacks.
            let cls = unsafe { objc_allocateClassPair(ns_object, name.as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair failed".to_owned())?;
            let sel_click = get_sel(c"onPadClick:").map_err(|e| e.to_string())?;
            let sel_tick = get_sel(c"onRefreshTick:").map_err(|e| e.to_string())?;
            let sel_close = get_sel(c"windowWillClose:").map_err(|e| e.to_string())?;
            // SAFETY: Method signatures match `void (*)(id, SEL, id)` (`"v@:@"`).
            unsafe {
                if class_addMethod(
                    cls,
                    sel_click,
                    on_pad_button_click as *const c_void,
                    c"v@:@".as_ptr(),
                ) == 0
                    || class_addMethod(
                        cls,
                        sel_tick,
                        on_refresh_timer as *const c_void,
                        c"v@:@".as_ptr(),
                    ) == 0
                    || class_addMethod(
                        cls,
                        sel_close,
                        on_window_will_close as *const c_void,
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
            .ok_or_else(|| HwError::SimWindow("failed to allocate OwoSimWindowTarget".into()))?;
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
        let sel_content_view = get_sel(c"contentView")?;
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
        let title = rust_to_nsstring("OwO Virtual Hardware Simulator (600x450 + Pad)")?;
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
        // SAFETY: Valid NSWindow and NSString pointers; disabling releasedWhenClosed prevents double-free.
        unsafe {
            msg_send!(window.as_non_null(), sel_set_released, (0i8, i8) => ());
            msg_send!(window.as_non_null(), sel_set_title, (title, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_bg, (chassis_bg, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_titlebar_trans, (1i8, i8) => ());
            if let Some(app_dark) = dark_appearance {
                msg_send!(window.as_non_null(), sel_set_appearance, (app_dark, NonNull<c_void>) => ());
            }
            msg_send!(window.as_non_null(), sel_center => ());
            msg_send!(
                window.as_non_null(),
                sel_set_delegate,
                (target.as_non_null(), NonNull<c_void>) => ()
            );
        }
        let content_view =
            unsafe { msg_send!(window.as_non_null(), sel_content_view => Option<NonNull<c_void>>) }
                .ok_or_else(|| HwError::SimWindow("NSWindow contentView nil".into()))?;

        // Create `600x450` NSImageView at top (`y = 90` in AppKit bottom-left coordinates) with dark bezel.
        let ns_iv_cls = get_class(c"NSImageView")?;
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let sel_add_subview = get_sel(c"addSubview:")?;
        let sel_set_wants_layer = get_sel(c"setWantsLayer:")?;
        let sel_layer = get_sel(c"layer")?;
        let sel_set_border_width = get_sel(c"setBorderWidth:")?;
        let sel_set_border_color = get_sel(c"setBorderColor:")?;
        let sel_set_corner_radius = get_sel(c"setCornerRadius:")?;
        let sel_set_masks_to_bounds = get_sel(c"setMasksToBounds:")?;

        let screen_rect = NSRect {
            origin: NSPoint { x: 20.0, y: 90.0 },
            size: NSSize {
                width: f64::from(DISPLAY_WIDTH),
                height: f64::from(DISPLAY_HEIGHT),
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
        // SAFETY: Adds image view to content view and configures its dark bezel CALayer.
        unsafe {
            msg_send!(image_view.as_non_null(), sel_set_wants_layer, (1i8, i8) => ());
            if let Some(layer) = msg_send!(image_view.as_non_null(), sel_layer => Option<NonNull<c_void>>) {
                msg_send!(layer, sel_set_border_width, (palette.bezel_border_width, f64) => ());
                msg_send!(layer, sel_set_border_color, (bezel_cg, NonNull<c_void>) => ());
                msg_send!(layer, sel_set_bg, (amoled_cg, NonNull<c_void>) => ());
                msg_send!(layer, sel_set_corner_radius, (4.0f64, f64) => ());
                msg_send!(layer, sel_set_masks_to_bounds, (1i8, i8) => ());
            }
            msg_send!(
                content_view,
                sel_add_subview,
                (image_view.as_non_null(), NonNull<c_void>) => ()
            );
        }

        // Create 3 clickable tactile `NSButton` keycaps (`K1`, `K2`, `K3`) matching `SimWindowLayout`.
        let ns_btn_cls = get_class(c"NSButton")?;
        let sel_set_bordered = get_sel(c"setBordered:")?;
        let sel_set_attr_title = get_sel(c"setAttributedTitle:")?;
        let sel_set_tag = get_sel(c"setTag:")?;
        let sel_set_target = get_sel(c"setTarget:")?;
        let sel_set_action = get_sel(c"setAction:")?;
        let sel_click = get_sel(c"onPadClick:")?;

        let keycap_bg_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_bg_rgb8)?)?;
        let keycap_border_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_border_rgb8)?)?;
        let keycap_accent_cg = nscolor_to_cgcolor(rgb8_to_nscolor(palette.keycap_accent_rgb8)?)?;

        let button_specs = [
            ("K1", 0isize, 20.0, true),
            ("K2", 1isize, 227.0, false),
            ("K3", 2isize, 434.0, false),
        ];
        for (label, tag, x, is_accent) in button_specs {
            let btn_rect = NSRect {
                origin: NSPoint { x, y: 20.0 },
                size: NSSize {
                    width: 186.0,
                    height: 54.0,
                },
            };
            let btn_alloc = unsafe { msg_send!(ns_btn_cls, sel_alloc => Option<NonNull<c_void>>) }
                .ok_or_else(|| HwError::SimWindow("NSButton alloc failed".into()))?;
            let btn_raw = unsafe {
                msg_send!(btn_alloc, sel_init_frame, (btn_rect, NSRect) => Option<NonNull<c_void>>)
            }
            .ok_or_else(|| HwError::SimWindow("NSButton initWithFrame failed".into()))?;
            let btn = OwnedObjc::from_owned(btn_raw);
            let ns_label = rust_to_nsstring(label)?;
            let attr_title = style_keycap_title(
                label,
                if is_accent {
                    palette.keycap_accent_rgb8
                } else {
                    palette.keycap_label_rgb8
                },
            )?;
            let border_cg = if is_accent {
                keycap_accent_cg
            } else {
                keycap_border_cg
            };
            // SAFETY: Configures tactile dark keycap styling, attributed title, tag, and action.
            unsafe {
                msg_send!(btn.as_non_null(), sel_set_title, (ns_label, NonNull<c_void>) => ());
                msg_send!(
                    btn.as_non_null(),
                    sel_set_attr_title,
                    (attr_title.as_non_null(), NonNull<c_void>) => ()
                );
                msg_send!(btn.as_non_null(), sel_set_bordered, (0i8, i8) => ());
                msg_send!(btn.as_non_null(), sel_set_wants_layer, (1i8, i8) => ());
                if let Some(layer) = msg_send!(btn.as_non_null(), sel_layer => Option<NonNull<c_void>>) {
                    msg_send!(layer, sel_set_bg, (keycap_bg_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_color, (border_cg, NonNull<c_void>) => ());
                    msg_send!(layer, sel_set_border_width, (1.5f64, f64) => ());
                    msg_send!(layer, sel_set_corner_radius, (8.0f64, f64) => ());
                    msg_send!(layer, sel_set_masks_to_bounds, (1i8, i8) => ());
                }
                msg_send!(btn.as_non_null(), sel_set_tag, (tag, isize) => ());
                msg_send!(
                    btn.as_non_null(),
                    sel_set_target,
                    (target.as_non_null(), NonNull<c_void>) => ()
                );
                msg_send!(btn.as_non_null(), sel_set_action, (sel_click, NonNull<c_void>) => ());
                msg_send!(
                    content_view,
                    sel_add_subview,
                    (btn.as_non_null(), NonNull<c_void>) => ()
                );
            }
        }

        if let Some(initial_rgba) = bridge.snapshot_rgba() {
            update_image_view(image_view.as_non_null(), initial_rgba);
        }

        // Schedule 60 Hz `NSTimer` polling shared framebuffer dirty flag.
        let ns_timer_cls = get_class(c"NSTimer")?;
        let sel_timer =
            get_sel(c"scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:")?;
        let sel_tick = get_sel(c"onRefreshTick:")?;
        // SAFETY: Creates repeating main-runloop timer targeting `target`.
        let timer = unsafe {
            msg_send!(
                ns_timer_cls,
                sel_timer,
                (1.0 / 60.0, f64),
                (target.as_non_null(), NonNull<c_void>),
                (sel_tick, NonNull<c_void>),
                (None, Option<NonNull<c_void>>),
                (1i8, i8) => Option<NonNull<c_void>>
            )
        };

        let initial_seq = bridge.frame_seq();
        let ui_slot = ACTIVE_UI.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = ui_slot.lock() {
            *guard = Some(ActiveSimUi {
                bridge: Arc::clone(&bridge),
                image_view_ptr: image_view.as_non_null().as_ptr() as usize,
                app_ptr: app.as_ptr() as usize,
                timer_ptr: timer.map_or(0, |t| t.as_ptr() as usize),
                last_seq: AtomicU64::new(initial_seq),
            });
        }

        // SAFETY: Brings simulator window forward and enters main AppKit run loop until stopped.
        unsafe {
            msg_send!(window.as_non_null(), sel_make_key, (None, Option<NonNull<c_void>>) => ());
            msg_send!(app, sel_activate, (1i8, i8) => ());
            msg_send!(app, sel_run => ());
            // Clear delegate & invalidate timer cleanly before OwnedObjc drops.
            msg_send!(
                window.as_non_null(),
                sel_set_delegate,
                (None, Option<NonNull<c_void>>) => ()
            );
            if let Some(t) = timer {
                if let Ok(sel_inv) = get_sel(c"invalidate") {
                    msg_send!(t, sel_inv => ());
                }
            }
        }

        if let Ok(mut guard) = ui_slot.lock() {
            *guard = None;
        }
        bridge.request_shutdown();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
