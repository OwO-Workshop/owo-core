//! Native macOS AppKit host for `OwO Buddy.app` (`NSStatusItem` monochrome pixel-head glyph,
//! official `AppIcon.icns`, and Variant C pinnable floating Studio window).
//!
//! Uses direct Objective-C runtime FFI matching `crates/owo-mux/src/main.rs` (zero extra Cargo
//! dependencies, zero HTTP/network code, zero `unwrap`/`expect`/`panic`). All Studio mutations
//! route strictly through `owod.sock` via [`OwodStudioClient`].

#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_ctl::{
    wait_ready, ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, PollInterest,
    ServiceInstanceLock, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};

use crate::brain::{BrainKind, BUDDY_SERVICE_ID};
use crate::care::{CareAction, HEARTS_MAX};
use crate::error::BuddyError;
use crate::service::{run_owod_service_loop_with_wake, BuddyService, BuddyServiceConfig};
use crate::studio::{
    display_buddy_root, render_pixel_head_template_rgba, render_studio_heart_rgba,
    should_close_on_status_click, step_studio_sync, BuddyStudioLayout, BuddyStudioPalette,
    BuddyStudioTab, BuddyStudioViewModel, OwodStudioClient, StudioConnectionState,
    StudioControlTransport, StudioRect, StudioSyncOutcome, STUDIO_POLL_TIMEOUT,
};

/// Embedded official OwO Workshop `AppIcon.icns` (self-contained in Option A `owo-buddyd`).
const APP_ICON_ICNS_BYTES: &[u8] = include_bytes!("../assets/AppIcon.icns");

/// Launch configuration for `OwO Buddy.app` / `owo-buddyd --app`.
#[derive(Debug, Clone)]
pub struct BuddyAppLaunchConfig {
    pub socket_path: PathBuf,
    pub buddy_root: PathBuf,
    pub initial_brain: BrainKind,
    pub open_window_on_launch: bool,
    pub embed_service: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

impl NSRect {
    const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            origin: NSPoint { x, y },
            size: NSSize { width, height },
        }
    }

    const fn from_studio(r: StudioRect) -> Self {
        Self::new(r.x, r.y, r.width, r.height)
    }
}

#[repr(C)]
struct ObjcSuper {
    receiver: NonNull<c_void>,
    super_class: NonNull<c_void>,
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
    fn objc_msgSendSuper();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDeviceRGBColorSpace: Option<NonNull<c_void>>;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {}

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
        // SAFETY: Balanced with `objc_autoreleasePoolPop` on drop.
        Self {
            token: unsafe { objc_autoreleasePoolPush() },
        }
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            // SAFETY: Token originated from `objc_autoreleasePoolPush` on this thread.
            unsafe { objc_autoreleasePoolPop(token) };
        }
    }
}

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
        // SAFETY: Releases owned +1 Objective-C object once.
        unsafe { objc_release(self.ptr) };
    }
}

fn get_class(name: &CStr) -> Result<NonNull<c_void>, BuddyError> {
    // SAFETY: NUL-terminated C string.
    unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| BuddyError::Io {
        context: format!("Objective-C class '{}' not found", name.to_string_lossy()),
        source: std::io::Error::other("missing ObjC class"),
    })
}

fn get_sel(name: &CStr) -> Result<NonNull<c_void>, BuddyError> {
    // SAFETY: NUL-terminated C string.
    unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| BuddyError::Io {
        context: format!(
            "Objective-C selector '{}' not found",
            name.to_string_lossy()
        ),
        source: std::io::Error::other("missing ObjC selector"),
    })
}

fn ns_string(text: &str) -> Result<NonNull<c_void>, BuddyError> {
    let cls = get_class(c"NSString")?;
    let sel = get_sel(c"stringWithUTF8String:")?;
    let sanitized = text.replace('\0', " ");
    let cstr =
        CString::new(sanitized).map_err(|_| BuddyError::InvalidParams("interior nul".into()))?;
    // SAFETY: `cstr` is valid NUL-terminated UTF-8; returns autoreleased `NSString*`.
    unsafe { msg_send!(cls, sel, (cstr.as_ptr(), *const c_char) => Option<NonNull<c_void>>) }
        .ok_or_else(|| {
            BuddyError::InvalidParams("NSString stringWithUTF8String: returned nil".into())
        })
}

fn ns_color_srgb(r: u8, g: u8, b: u8, a: f64) -> Result<NonNull<c_void>, BuddyError> {
    let cls = get_class(c"NSColor")?;
    let sel = get_sel(c"colorWithSRGBRed:green:blue:alpha:")?;
    // SAFETY: Returns autoreleased `NSColor*`.
    unsafe {
        msg_send!(
            cls,
            sel,
            (f64::from(r) / 255.0, f64),
            (f64::from(g) / 255.0, f64),
            (f64::from(b) / 255.0, f64),
            (a, f64) => Option<NonNull<c_void>>
        )
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSColor colorWithSRGBRed: returned nil".into()))
}

fn cg_color_from_ns(ns_color: NonNull<c_void>) -> Result<NonNull<c_void>, BuddyError> {
    let sel = get_sel(c"CGColor")?;
    // SAFETY: `ns_color` is a valid `NSColor*`.
    unsafe { msg_send!(ns_color, sel => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSColor CGColor returned nil".into()))
}

fn load_embedded_app_icon() -> Result<OwnedObjc, BuddyError> {
    if !APP_ICON_ICNS_BYTES.starts_with(b"icns") {
        return Err(BuddyError::InvalidParams(
            "embedded AppIcon.icns missing icns header".into(),
        ));
    }
    let data_cls = get_class(c"NSData")?;
    let sel_data = get_sel(c"dataWithBytes:length:")?;
    // SAFETY: Copies static byte slice into an autoreleased `NSData*`.
    let ns_data = unsafe {
        msg_send!(
            data_cls,
            sel_data,
            (APP_ICON_ICNS_BYTES.as_ptr().cast::<c_void>(), *const c_void),
            (APP_ICON_ICNS_BYTES.len(), usize) => Option<NonNull<c_void>>
        )
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSData init for AppIcon.icns nil".into()))?;

    let image_cls = get_class(c"NSImage")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init_data = get_sel(c"initWithData:")?;
    // SAFETY: Allocates +1 `NSImage*`.
    let image_alloc = unsafe { msg_send!(image_cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSImage alloc nil".into()))?;
    // SAFETY: Consumes `image_alloc` and returns +1 `NSImage*` or nil.
    let image_ptr = unsafe {
        msg_send!(
            image_alloc,
            sel_init_data,
            (ns_data, NonNull<c_void>) => Option<NonNull<c_void>>
        )
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSImage initWithData: nil".into()))?;
    Ok(OwnedObjc::from_owned(image_ptr))
}

/// Builds a crisp RGBA8 `NSImage` at `logical_size` from raw pixel bytes (validates dimensions
/// before allocating any AppKit objects so error paths never leak).
fn build_rgba_ns_image(
    width: usize,
    height: usize,
    rgba: &[u8],
    logical_size: NSSize,
    template: bool,
) -> Result<OwnedObjc, BuddyError> {
    let bytes_per_row = width
        .checked_mul(4)
        .and_then(|v| isize::try_from(v).ok())
        .ok_or_else(|| BuddyError::InvalidParams("bitmap width overflow".into()))?;
    let w_isize = isize::try_from(width)
        .map_err(|_| BuddyError::InvalidParams("bitmap width overflow".into()))?;
    let h_isize = isize::try_from(height)
        .map_err(|_| BuddyError::InvalidParams("bitmap height overflow".into()))?;
    let expected_len = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| BuddyError::InvalidParams("bitmap size overflow".into()))?;
    if rgba.len() != expected_len {
        return Err(BuddyError::InvalidParams(
            "bitmap RGBA buffer length mismatch".into(),
        ));
    }

    let rep_cls = get_class(c"NSBitmapImageRep")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init = get_sel(
        c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:",
    )?;
    // SAFETY: Static AppKit `NSString*` constant.
    let color_space_name = unsafe { NSDeviceRGBColorSpace }
        .ok_or_else(|| BuddyError::InvalidParams("NSDeviceRGBColorSpace symbol was null".into()))?;

    // SAFETY: Allocates +1 `NSBitmapImageRep*`.
    let rep_alloc = unsafe { msg_send!(rep_cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSBitmapImageRep alloc nil".into()))?;
    // SAFETY: Passing NULL planes lets AppKit allocate internal backing storage of exact size.
    let rep_ptr = unsafe {
        msg_send!(
            rep_alloc,
            sel_init,
            (std::ptr::null_mut::<*mut u8>(), *mut *mut u8),
            (w_isize, isize),
            (h_isize, isize),
            (8_isize, isize),
            (4_isize, isize),
            (1_i8, i8),
            (0_i8, i8),
            (color_space_name, NonNull<c_void>),
            (bytes_per_row, isize),
            (32_isize, isize) => Option<NonNull<c_void>>
        )
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSBitmapImageRep init failed".into()))?;
    let rep = OwnedObjc::from_owned(rep_ptr);

    let sel_bitmap_data = get_sel(c"bitmapData")?;
    // SAFETY: Returns pointer to `width * height * 4` bytes owned by `rep`.
    let dst: *mut u8 = unsafe { msg_send!(rep.as_non_null(), sel_bitmap_data => *mut u8) };
    if dst.is_null() {
        return Err(BuddyError::InvalidParams(
            "NSBitmapImageRep bitmapData null".into(),
        ));
    }
    // SAFETY: `rgba.len() == width * height * 4` and `dst` is non-overlapping AppKit buffer.
    unsafe {
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), dst, rgba.len());
    }

    let image_cls = get_class(c"NSImage")?;
    let sel_init_size = get_sel(c"initWithSize:")?;
    let sel_add_rep = get_sel(c"addRepresentation:")?;
    // SAFETY: Allocates +1 `NSImage*`.
    let img_alloc = unsafe { msg_send!(image_cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSImage alloc nil".into()))?;
    // SAFETY: Initializes `NSImage` at requested logical size.
    let img_ptr = unsafe {
        msg_send!(img_alloc, sel_init_size, (logical_size, NSSize) => Option<NonNull<c_void>>)
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSImage initWithSize: nil".into()))?;
    let img = OwnedObjc::from_owned(img_ptr);

    // SAFETY: Attaches bitmap representation and marks template flag when requested.
    unsafe {
        msg_send!(img.as_non_null(), sel_add_rep, (rep.as_non_null(), NonNull<c_void>) => ());
        if template {
            msg_send!(img.as_non_null(), get_sel(c"setTemplate:")?, (1_i8, i8) => ());
        }
    }
    Ok(img)
}

/// Builds a crisp 2× Retina (`32×32` px -> `16×16` pt) monochrome template `NSImage`
/// containing the official OwO Workshop pixel-head silhouette for `NSStatusItem`.
fn build_pixel_head_status_image() -> Result<OwnedObjc, BuddyError> {
    let (width, height, rgba) = render_pixel_head_template_rgba(2);
    build_rgba_ns_image(
        width,
        height,
        &rgba,
        NSSize {
            width: 16.0,
            height: 16.0,
        },
        true,
    )
}

/// Builds a crisp 2× Retina (`54×48` px -> `27×24` pt) biome-styled Minecraft pixel heart `NSImage`.
fn build_biome_heart_image(biome_id: &str, filled: bool) -> Result<OwnedObjc, BuddyError> {
    let (width, height, rgba) = render_studio_heart_rgba(biome_id, filled, 6);
    build_rgba_ns_image(
        width,
        height,
        &rgba,
        NSSize {
            width: 27.0,
            height: 24.0,
        },
        false,
    )
}

fn make_heart_button(
    frame: NSRect,
    biome_id: &str,
    filled: bool,
    tag: isize,
    target: NonNull<c_void>,
    pal: &BuddyStudioPalette,
) -> Result<NonNull<c_void>, BuddyError> {
    let cls = get_class(c"NSButton")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init = get_sel(c"initWithFrame:")?;
    let sel_autorelease = get_sel(c"autorelease")?;
    let alloc = unsafe { msg_send!(cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSButton alloc nil".into()))?;
    let btn = unsafe { msg_send!(alloc, sel_init, (frame, NSRect) => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSButton initWithFrame: nil".into()))?;
    let _ = unsafe { msg_send!(btn, sel_autorelease => Option<NonNull<c_void>>) };
    let img = build_biome_heart_image(biome_id, filled)?;
    let empty_title = ns_string("")?;
    let sel_action = get_sel(c"handleAction:")?;
    unsafe {
        msg_send!(btn, get_sel(c"setTitle:")?, (empty_title, NonNull<c_void>) => ());
        msg_send!(btn, get_sel(c"setImage:")?, (img.as_non_null(), NonNull<c_void>) => ());
        msg_send!(btn, get_sel(c"setBordered:")?, (0_i8, i8) => ());
        msg_send!(btn, get_sel(c"setTag:")?, (tag, isize) => ());
        msg_send!(btn, get_sel(c"setTarget:")?, (target, NonNull<c_void>) => ());
        msg_send!(btn, get_sel(c"setAction:")?, (sel_action, NonNull<c_void>) => ());
    }
    let border = if filled {
        (pal.accent, 1.0)
    } else {
        (pal.border, 1.0)
    };
    set_layer_bg(btn, pal.rail_bg, 1.0, 0.0, Some(border))?;
    Ok(btn)
}

/// Decodes embedded `AppIcon.icns` into an `NSImage` and returns its representation count.
pub fn embedded_app_icon_rep_count() -> Result<usize, BuddyError> {
    let _pool = AutoreleasePool::push();
    let icon = load_embedded_app_icon()?;
    let sel_is_valid = get_sel(c"isValid")?;
    let sel_reps = get_sel(c"representations")?;
    let sel_count = get_sel(c"count")?;
    // SAFETY: `icon` is a valid `NSImage*`.
    let is_valid: i8 = unsafe { msg_send!(icon.as_non_null(), sel_is_valid => i8) };
    if is_valid == 0 {
        return Err(BuddyError::InvalidParams(
            "embedded AppIcon.icns decoded to invalid NSImage".into(),
        ));
    }
    // SAFETY: Returns `NSArray*` of `NSImageRep*`.
    let reps = unsafe { msg_send!(icon.as_non_null(), sel_reps => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSImage representations nil".into()))?;
    // SAFETY: Returns count of representations.
    let count: usize = unsafe { msg_send!(reps, sel_count => usize) };
    Ok(count)
}

/// Verifies that the monochrome menu-bar pixel-head template `NSImage` builds cleanly.
pub fn status_bar_template_image_is_valid() -> Result<bool, BuddyError> {
    let _pool = AutoreleasePool::push();
    let img = build_pixel_head_status_image()?;
    let sel_is_valid = get_sel(c"isValid")?;
    let sel_is_template = get_sel(c"isTemplate")?;
    // SAFETY: `img` is a valid `NSImage*`.
    let valid: i8 = unsafe { msg_send!(img.as_non_null(), sel_is_valid => i8) };
    let tmpl: i8 = unsafe { msg_send!(img.as_non_null(), sel_is_template => i8) };
    Ok(valid != 0 && tmpl != 0)
}

// Button action tag encoding (zero closure allocations or ObjC ivar leaks).
const TAG_NAV_BASE: isize = 100;
const TAG_DOCK_PET: isize = 200;
const TAG_DOCK_RELOAD: isize = 201;
const TAG_PIN: isize = 210;
const TAG_CLOSE: isize = 211;
const TAG_CARE_PET: isize = 300;
const TAG_BRAIN_CODE: isize = 400;
const TAG_BRAIN_LOCAL_LLM: isize = 401;
const TAG_BRAIN_OFF: isize = 402;
const TAG_TOGGLE_ENABLED: isize = 500;
const TAG_TOGGLE_AUDIO: isize = 501;
const TAG_CYCLE_BIOME: isize = 502;
const TAG_MINIMAL_FOCUS: isize = 503;
const TAG_BUDDY_PICK_BASE: isize = 1_000;
const TAG_GEAR_TOGGLE_BASE: isize = 2_000;
const TAG_MENU_OPEN: isize = 9_000;
const TAG_MENU_PIN: isize = 9_001;
const TAG_MENU_PET: isize = 9_002;
const TAG_MENU_QUIT: isize = 9_003;

const NS_EVENT_TYPE_KEY_DOWN: usize = 10;
const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
const NS_EVENT_MODIFIER_FLAG_COMMAND: usize = 1 << 20;
const NS_EVENT_MODIFIER_MASK: usize = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20);
const STUDIO_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const STUDIO_WATCH_IDLE: Duration = Duration::from_secs(3_600);
static UI_HANDLER_PTR: AtomicUsize = AtomicUsize::new(0);

struct SyncSharedState {
    revision: u64,
    latest: Option<StudioSyncOutcome>,
    force_poll: bool,
}

struct SyncCoordinator {
    shared: Mutex<SyncSharedState>,
    wake: Condvar,
    shutdown: Arc<AtomicBool>,
}

impl SyncCoordinator {
    fn new() -> Self {
        Self {
            shared: Mutex::new(SyncSharedState {
                revision: 0,
                latest: None,
                force_poll: false,
            }),
            wake: Condvar::new(),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    fn request_refresh(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.force_poll = true;
            self.wake.notify_all();
        }
    }

    fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(mut guard) = self.shared.lock() {
            guard.force_poll = true;
            self.wake.notify_all();
        }
    }

    fn publish(&self, outcome: StudioSyncOutcome) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.revision = guard.revision.saturating_add(1);
            guard.latest = Some(outcome);
        }
        dispatch_ui_refresh();
    }

    fn take_update(&self, last_seen_rev: &mut u64) -> Option<StudioSyncOutcome> {
        let guard = self.shared.lock().ok()?;
        if guard.revision == *last_seen_rev {
            return None;
        }
        *last_seen_rev = guard.revision;
        guard.latest.clone()
    }

    fn wait_for_next_tick(&self, interval: Duration) {
        let Ok(mut guard) = self.shared.lock() else {
            return;
        };
        if !guard.force_poll && !self.shutdown.load(Ordering::Acquire) {
            if interval >= STUDIO_WATCH_IDLE {
                if let Ok(next_guard) = self.wake.wait(guard) {
                    guard = next_guard;
                } else {
                    return;
                }
            } else if let Ok((next_guard, _)) = self.wake.wait_timeout(guard, interval) {
                guard = next_guard;
            } else {
                return;
            }
        }
        guard.force_poll = false;
    }
}

fn dispatch_ui_refresh() {
    let handler = UI_HANDLER_PTR.load(Ordering::Acquire);
    if handler == 0 {
        return;
    }
    let Some(handler_ptr) = NonNull::new(handler as *mut c_void) else {
        return;
    };
    let Ok(sel) = get_sel(c"performSelectorOnMainThread:withObject:waitUntilDone:") else {
        return;
    };
    let Ok(sel_refresh) = get_sel(c"handlePollTimer:") else {
        return;
    };
    unsafe {
        msg_send!(
            handler_ptr,
            sel,
            (sel_refresh, NonNull<c_void>),
            (None, Option<NonNull<c_void>>),
            (0_i8, i8) => ()
        );
    }
}

struct MainThreadUiState {
    app: NonNull<c_void>,
    handler: NonNull<c_void>,
    status_item: NonNull<c_void>,
    panel: NonNull<c_void>,
    root_view: NonNull<c_void>,
    left_rail: NonNull<c_void>,
    top_header: NonNull<c_void>,
    content_host: NonNull<c_void>,
    brand_label: NonNull<c_void>,
    status_badge: NonNull<c_void>,
    header_title: NonNull<c_void>,
    header_feedback: NonNull<c_void>,
    pin_button: NonNull<c_void>,
    close_button: NonNull<c_void>,
    nav_buttons: [NonNull<c_void>; 3],
    dock_buttons: [NonNull<c_void>; 3],
    layout: BuddyStudioLayout,
    transport: OwodStudioClient,
    vm: BuddyStudioViewModel,
    sync: Arc<SyncCoordinator>,
    last_sync_rev: u64,
}

thread_local! {
    static UI_STATE: RefCell<Option<MainThreadUiState>> = const { RefCell::new(None) };
}

fn set_layer_bg(
    view: NonNull<c_void>,
    rgb: (u8, u8, u8),
    alpha: f64,
    radius: f64,
    border: Option<((u8, u8, u8), f64)>,
) -> Result<(), BuddyError> {
    let sel_wants = get_sel(c"setWantsLayer:")?;
    let sel_layer = get_sel(c"layer")?;
    let sel_bg = get_sel(c"setBackgroundColor:")?;
    let sel_radius = get_sel(c"setCornerRadius:")?;
    // SAFETY: `view` is a valid `NSView*`.
    unsafe { msg_send!(view, sel_wants, (1_i8, i8) => ()) };
    let Some(layer) = (unsafe { msg_send!(view, sel_layer => Option<NonNull<c_void>>) }) else {
        return Ok(());
    };
    let bg = cg_color_from_ns(ns_color_srgb(rgb.0, rgb.1, rgb.2, alpha)?)?;
    // SAFETY: `layer` is a valid `CALayer*` and `bg` is a valid `CGColorRef`.
    unsafe {
        msg_send!(layer, sel_bg, (bg, NonNull<c_void>) => ());
        msg_send!(layer, sel_radius, (radius, f64) => ());
    }
    if let Some((b_rgb, width)) = border {
        let sel_bw = get_sel(c"setBorderWidth:")?;
        let sel_bc = get_sel(c"setBorderColor:")?;
        let bc = cg_color_from_ns(ns_color_srgb(b_rgb.0, b_rgb.1, b_rgb.2, 1.0)?)?;
        // SAFETY: Valid `CALayer*` and `CGColorRef`.
        unsafe {
            msg_send!(layer, sel_bw, (width, f64) => ());
            msg_send!(layer, sel_bc, (bc, NonNull<c_void>) => ());
        }
    }
    Ok(())
}

fn make_flipped_view(cls: NonNull<c_void>, frame: NSRect) -> Result<NonNull<c_void>, BuddyError> {
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init = get_sel(c"initWithFrame:")?;
    let sel_autorelease = get_sel(c"autorelease")?;
    // SAFETY: Allocates and autoreleases an `NSView` subclass instance.
    let alloc = unsafe { msg_send!(cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("view alloc nil".into()))?;
    let view = unsafe { msg_send!(alloc, sel_init, (frame, NSRect) => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("view initWithFrame: nil".into()))?;
    let _ = unsafe { msg_send!(view, sel_autorelease => Option<NonNull<c_void>>) };
    Ok(view)
}

fn make_label(
    frame: NSRect,
    text: &str,
    font_size: f64,
    bold: bool,
    rgb: (u8, u8, u8),
) -> Result<NonNull<c_void>, BuddyError> {
    let cls = get_class(c"NSTextField")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init = get_sel(c"initWithFrame:")?;
    let sel_autorelease = get_sel(c"autorelease")?;
    // SAFETY: Allocates autoreleased `NSTextField*`.
    let alloc = unsafe { msg_send!(cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSTextField alloc nil".into()))?;
    let label =
        unsafe { msg_send!(alloc, sel_init, (frame, NSRect) => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("NSTextField initWithFrame: nil".into()))?;
    let _ = unsafe { msg_send!(label, sel_autorelease => Option<NonNull<c_void>>) };

    let font_cls = get_class(c"NSFont")?;
    let sel_font = if bold {
        get_sel(c"boldSystemFontOfSize:")?
    } else {
        get_sel(c"systemFontOfSize:")?
    };
    let font =
        unsafe { msg_send!(font_cls, sel_font, (font_size, f64) => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("NSFont systemFontOfSize: nil".into()))?;

    let str_obj = ns_string(text)?;
    let color = ns_color_srgb(rgb.0, rgb.1, rgb.2, 1.0)?;

    // SAFETY: Standard read-only label configuration on `NSTextField*`.
    unsafe {
        msg_send!(label, get_sel(c"setStringValue:")?, (str_obj, NonNull<c_void>) => ());
        msg_send!(label, get_sel(c"setFont:")?, (font, NonNull<c_void>) => ());
        msg_send!(label, get_sel(c"setTextColor:")?, (color, NonNull<c_void>) => ());
        msg_send!(label, get_sel(c"setBezeled:")?, (0_i8, i8) => ());
        msg_send!(label, get_sel(c"setDrawsBackground:")?, (0_i8, i8) => ());
        msg_send!(label, get_sel(c"setEditable:")?, (0_i8, i8) => ());
        msg_send!(label, get_sel(c"setSelectable:")?, (0_i8, i8) => ());
    }
    Ok(label)
}

fn make_button(
    frame: NSRect,
    title: &str,
    tag: isize,
    target: NonNull<c_void>,
    active: bool,
    pal: &BuddyStudioPalette,
) -> Result<NonNull<c_void>, BuddyError> {
    let cls = get_class(c"NSButton")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init = get_sel(c"initWithFrame:")?;
    let sel_autorelease = get_sel(c"autorelease")?;
    // SAFETY: Allocates autoreleased `NSButton*`.
    let alloc = unsafe { msg_send!(cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSButton alloc nil".into()))?;
    let btn = unsafe { msg_send!(alloc, sel_init, (frame, NSRect) => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSButton initWithFrame: nil".into()))?;
    let _ = unsafe { msg_send!(btn, sel_autorelease => Option<NonNull<c_void>>) };

    let str_obj = ns_string(title)?;
    let sel_action = get_sel(c"handleAction:")?;
    // SAFETY: Standard `NSButton` target/action/tag wiring.
    unsafe {
        msg_send!(btn, get_sel(c"setTitle:")?, (str_obj, NonNull<c_void>) => ());
        msg_send!(btn, get_sel(c"setBordered:")?, (0_i8, i8) => ());
        msg_send!(btn, get_sel(c"setTag:")?, (tag, isize) => ());
        msg_send!(btn, get_sel(c"setTarget:")?, (target, NonNull<c_void>) => ());
        msg_send!(btn, get_sel(c"setAction:")?, (sel_action, NonNull<c_void>) => ());
    }
    let (bg, border) = if active {
        (pal.active_bg, (pal.accent, 1.0))
    } else {
        (pal.button_bg, (pal.border, 1.0))
    };
    set_layer_bg(btn, bg, 1.0, 6.0, Some(border))?;
    Ok(btn)
}

fn add_subview(parent: NonNull<c_void>, child: NonNull<c_void>) -> Result<(), BuddyError> {
    let sel = get_sel(c"addSubview:")?;
    // SAFETY: Both pointers are valid `NSView*`.
    unsafe { msg_send!(parent, sel, (child, NonNull<c_void>) => ()) };
    Ok(())
}

fn clear_subviews(parent: NonNull<c_void>) -> Result<(), BuddyError> {
    let sel_subviews = get_sel(c"subviews")?;
    let sel_copy = get_sel(c"copy")?;
    let sel_count = get_sel(c"count")?;
    let sel_obj_at = get_sel(c"objectAtIndex:")?;
    let sel_remove = get_sel(c"removeFromSuperview")?;
    let Some(arr) = (unsafe { msg_send!(parent, sel_subviews => Option<NonNull<c_void>>) }) else {
        return Ok(());
    };
    let Some(copy) = (unsafe { msg_send!(arr, sel_copy => Option<NonNull<c_void>>) }) else {
        return Ok(());
    };
    let owned_copy = OwnedObjc::from_owned(copy);
    let count: usize = unsafe { msg_send!(owned_copy.as_non_null(), sel_count => usize) };
    for idx in 0..count {
        if let Some(sub) = unsafe {
            msg_send!(owned_copy.as_non_null(), sel_obj_at, (idx, usize) => Option<NonNull<c_void>>)
        } {
            unsafe { msg_send!(sub, sel_remove => ()) };
        }
    }
    Ok(())
}

fn stop_runloop(app: NonNull<c_void>) {
    if let Ok(sel_stop) = get_sel(c"stop:") {
        // SAFETY: Requests `[NSApp run]` to return so Rust teardown joins background threads.
        unsafe { msg_send!(app, sel_stop, (None, Option<NonNull<c_void>>) => ()) };
    }
    if let (Ok(ev_cls), Ok(sel_other), Ok(sel_post)) = (
        get_class(c"NSEvent"),
        get_sel(
            c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
        ),
        get_sel(c"postEvent:atStart:"),
    ) {
        let zero_pt = NSPoint { x: 0.0, y: 0.0 };
        // SAFETY: Posts a synthetic wake event so `[NSApp run]` exits immediately without waiting
        // for the next user input event.
        unsafe {
            if let Some(ev) = msg_send!(
                ev_cls,
                sel_other,
                (NS_EVENT_TYPE_APPLICATION_DEFINED, usize),
                (zero_pt, NSPoint),
                (0_usize, usize),
                (0.0_f64, f64),
                (0_isize, isize),
                (None, Option<NonNull<c_void>>),
                (0_i16, i16),
                (0_isize, isize),
                (0_isize, isize) => Option<NonNull<c_void>>
            ) {
                msg_send!(app, sel_post, (ev, NonNull<c_void>), (1_i8, i8) => ());
            }
        }
    }
}

fn update_status_bar_tooltip(state: &MainThreadUiState) -> Result<(), BuddyError> {
    let pres = state.vm.status_bar_presentation();
    if let Some(btn) =
        unsafe { msg_send!(state.status_item, get_sel(c"button")? => Option<NonNull<c_void>>) }
    {
        let tip = ns_string(&pres.tooltip())?;
        unsafe { msg_send!(btn, get_sel(c"setToolTip:")?, (tip, NonNull<c_void>) => ()) };
    }
    Ok(())
}

fn render_studio_ui(state: &MainThreadUiState) -> Result<(), BuddyError> {
    let _pool = AutoreleasePool::push();
    let pal = BuddyStudioPalette::for_biome(&state.vm.snapshot.display_biome);

    // Update panel window level (`NSNormalWindowLevel` = 0 vs `NSFloatingWindowLevel` = 3) and
    // match NSAppearance to light vs. dark biome surfaces so button titles stay legible on `paper-light`.
    let level = state.vm.window_level() as isize;
    let appearance_name = if pal.is_light() {
        "NSAppearanceNameAqua"
    } else {
        "NSAppearanceNameDarkAqua"
    };
    let appearance_cls = get_class(c"NSAppearance")?;
    let desired_appearance = unsafe {
        msg_send!(
            appearance_cls,
            get_sel(c"appearanceNamed:")?,
            (ns_string(appearance_name)?, NonNull<c_void>) => Option<NonNull<c_void>>
        )
    };
    // SAFETY: `state.panel` is a valid `NSPanel*`.
    unsafe {
        if let Some(app_appearance) = desired_appearance {
            msg_send!(
                state.panel,
                get_sel(c"setAppearance:")?,
                (app_appearance, NonNull<c_void>) => ()
            );
        }
        msg_send!(state.panel, get_sel(c"setLevel:")?, (level, isize) => ());
    }

    // Apply live biome palette across root chrome containers & dock buttons.
    set_layer_bg(
        state.root_view,
        pal.root_bg,
        1.0,
        10.0,
        Some((pal.border, 1.0)),
    )?;
    set_layer_bg(state.left_rail, pal.rail_bg, 1.0, 0.0, None)?;
    set_layer_bg(state.top_header, pal.rail_bg, 1.0, 0.0, None)?;
    set_layer_bg(state.content_host, pal.root_bg, 1.0, 0.0, None)?;

    // Update menu-bar tooltip.
    update_status_bar_tooltip(state)?;

    // Update header & rail labels.
    let badge_text = state.vm.status_badge_text();
    let feedback_text = state.vm.header_feedback_text();
    let feedback_rgb = if state.vm.last_error.is_some()
        || state.vm.connection_state == StudioConnectionState::Disconnected
    {
        pal.err
    } else {
        pal.muted
    };
    let brand_color = ns_color_srgb(pal.accent.0, pal.accent.1, pal.accent.2, 1.0)?;
    let title_color = ns_color_srgb(pal.text.0, pal.text.1, pal.text.2, 1.0)?;
    let badge_color = ns_color_srgb(pal.muted.0, pal.muted.1, pal.muted.2, 1.0)?;
    let feedback_color = ns_color_srgb(feedback_rgb.0, feedback_rgb.1, feedback_rgb.2, 1.0)?;
    let pin_title = if state.vm.is_pinned { "Pinned" } else { "Pin" };

    // SAFETY: Updating label/button strings on main thread.
    unsafe {
        msg_send!(
            state.brand_label,
            get_sel(c"setTextColor:")?,
            (brand_color, NonNull<c_void>) => ()
        );
        msg_send!(
            state.status_badge,
            get_sel(c"setStringValue:")?,
            (ns_string(&badge_text)?, NonNull<c_void>) => ()
        );
        msg_send!(
            state.status_badge,
            get_sel(c"setTextColor:")?,
            (badge_color, NonNull<c_void>) => ()
        );
        msg_send!(
            state.header_title,
            get_sel(c"setStringValue:")?,
            (ns_string(state.vm.selected_tab.title())?, NonNull<c_void>) => ()
        );
        msg_send!(
            state.header_title,
            get_sel(c"setTextColor:")?,
            (title_color, NonNull<c_void>) => ()
        );
        msg_send!(
            state.header_feedback,
            get_sel(c"setStringValue:")?,
            (ns_string(feedback_text)?, NonNull<c_void>) => ()
        );
        msg_send!(
            state.header_feedback,
            get_sel(c"setTextColor:")?,
            (feedback_color, NonNull<c_void>) => ()
        );
        msg_send!(
            state.pin_button,
            get_sel(c"setTitle:")?,
            (ns_string(pin_title)?, NonNull<c_void>) => ()
        );
    }
    let (pin_bg, pin_border) = if state.vm.is_pinned {
        (pal.active_bg, (pal.accent, 1.0))
    } else {
        (pal.button_bg, (pal.border, 1.0))
    };
    set_layer_bg(state.pin_button, pin_bg, 1.0, 6.0, Some(pin_border))?;
    set_layer_bg(
        state.close_button,
        pal.button_bg,
        1.0,
        6.0,
        Some((pal.border, 1.0)),
    )?;
    for dock_btn in state.dock_buttons {
        set_layer_bg(dock_btn, pal.button_bg, 1.0, 6.0, Some((pal.border, 1.0)))?;
    }

    for (idx, tab) in BuddyStudioTab::ALL.iter().enumerate() {
        let active = *tab == state.vm.selected_tab;
        let (bg, border) = if active {
            (pal.active_bg, (pal.accent, 1.0))
        } else {
            (pal.rail_bg, (pal.rail_bg, 0.0))
        };
        set_layer_bg(state.nav_buttons[idx], bg, 1.0, 6.0, Some(border))?;
    }

    // Rebuild active tab content pane cleanly.
    clear_subviews(state.content_host)?;
    let content_w = state.layout.content_pane().width;
    match state.vm.selected_tab {
        BuddyStudioTab::Buddy => render_buddy_tab(state, content_w, &pal)?,
        BuddyStudioTab::Gear => render_gear_tab(state, content_w, &pal)?,
        BuddyStudioTab::Settings => render_settings_tab(state, content_w, &pal)?,
    }
    Ok(())
}

fn render_buddy_tab(
    state: &MainThreadUiState,
    content_w: f64,
    pal: &BuddyStudioPalette,
) -> Result<(), BuddyError> {
    let snap = &state.vm.snapshot;
    let header_text = state.vm.buddy_header_text();
    let quip_text = state.vm.buddy_subtitle_text();
    let biome_badge = state.vm.display_biome_badge_text();
    let status_line = state.vm.buddy_status_line();

    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 12.0, content_w - 36.0, 22.0),
            &header_text,
            15.0,
            true,
            pal.text,
        )?,
    )?;
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 36.0, content_w - 36.0, 18.0),
            &quip_text,
            12.0,
            false,
            if state.vm.connection_state == StudioConnectionState::Disconnected {
                pal.err
            } else {
                pal.muted
            },
        )?,
    )?;
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 58.0, content_w - 36.0, 16.0),
            &status_line,
            11.0,
            false,
            pal.muted,
        )?,
    )?;

    // Prominent live active `display.biome` pill on main Buddy tab (reflects live biome accent).
    add_subview(
        state.content_host,
        make_button(
            NSRect::new(18.0, 80.0, content_w - 36.0, 26.0),
            &biome_badge,
            TAG_CYCLE_BIOME,
            state.handler,
            true,
            pal,
        )?,
    )?;

    // Buddy picker list routed through `buddy.select`.
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 118.0, content_w - 36.0, 16.0),
            "BUDDY PICKER",
            11.0,
            true,
            pal.accent,
        )?,
    )?;

    if snap.buddies.is_empty() || state.vm.connection_state != StudioConnectionState::Connected {
        let empty_msg = if state.vm.connection_state == StudioConnectionState::Disconnected {
            "Disconnected from owod — waiting to reconnect…"
        } else {
            "Waiting for buddy packs from owod…"
        };
        add_subview(
            state.content_host,
            make_label(
                NSRect::new(18.0, 140.0, content_w - 36.0, 20.0),
                empty_msg,
                12.0,
                false,
                pal.muted,
            )?,
        )?;
    } else {
        // shortcut: caps visible picker rows to fit fixed 462px panel above bottom hearts bar, add NSScrollView if pack counts exceed 6
        for (idx, buddy) in snap.buddies.iter().take(6).enumerate() {
            let y = 140.0 + (idx as f64) * 32.0;
            let title = if buddy.active {
                format!("● {} — {}", buddy.label, buddy.trait_label)
            } else {
                format!("○ {} — {}", buddy.label, buddy.trait_label)
            };
            let tag = TAG_BUDDY_PICK_BASE + isize::try_from(idx).unwrap_or(0);
            add_subview(
                state.content_host,
                make_button(
                    NSRect::new(18.0, y, content_w - 36.0, 26.0),
                    &title,
                    tag,
                    state.handler,
                    buddy.active,
                    pal,
                )?,
            )?;
        }
    }

    // 3 clickable biome-styled Minecraft pixel hearts along the bottom of the Buddy view.
    let filled_hearts = state.vm.hearts();
    let heart_btn_w = 38.0;
    let heart_btn_h = 34.0;
    let heart_gap = 12.0;
    let row_w = heart_btn_w * f64::from(HEARTS_MAX) + heart_gap * f64::from(HEARTS_MAX - 1);
    let row_x0 = ((content_w - row_w) * 0.5).floor();
    let row_y = state.layout.content_pane().height - heart_btn_h - 18.0;
    for idx in 0..HEARTS_MAX {
        let hx = row_x0 + f64::from(idx) * (heart_btn_w + heart_gap);
        let filled = idx < filled_hearts;
        add_subview(
            state.content_host,
            make_heart_button(
                NSRect::new(hx, row_y, heart_btn_w, heart_btn_h),
                &snap.display_biome,
                filled,
                TAG_CARE_PET,
                state.handler,
                pal,
            )?,
        )?;
    }
    Ok(())
}

fn render_gear_tab(
    state: &MainThreadUiState,
    content_w: f64,
    pal: &BuddyStudioPalette,
) -> Result<(), BuddyError> {
    let snap = &state.vm.snapshot;
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 16.0, content_w - 36.0, 18.0),
            "HAT & GEAR PACKS",
            11.0,
            true,
            pal.accent,
        )?,
    )?;

    if state.vm.connection_state != StudioConnectionState::Connected {
        let msg = if state.vm.connection_state == StudioConnectionState::Disconnected {
            "Disconnected from owod — gear packs unavailable until reconnected."
        } else {
            "Connecting to owod for gear packs…"
        };
        add_subview(
            state.content_host,
            make_label(
                NSRect::new(18.0, 46.0, content_w - 36.0, 22.0),
                msg,
                12.0,
                false,
                pal.muted,
            )?,
        )?;
        return Ok(());
    }

    if snap.gear.is_empty() {
        add_subview(
            state.content_host,
            make_label(
                NSRect::new(18.0, 46.0, content_w - 36.0, 22.0),
                "No gear packs loaded yet. Add packs under ~/.owo/buddy/global/gear/.",
                12.0,
                false,
                pal.muted,
            )?,
        )?;
        return Ok(());
    }

    // shortcut: caps visible gear rows to fit fixed 462px panel, add NSScrollView if gear counts exceed 9
    for (idx, gear) in snap.gear.iter().take(9).enumerate() {
        let y = 44.0 + (idx as f64) * 36.0;
        let equipped = snap
            .equipped_gear
            .get(&gear.slot)
            .is_some_and(|eq| eq == &gear.id);
        let title = if equipped {
            format!("✓ {} [{}] — Click to Unequip", gear.label, gear.slot)
        } else {
            format!("+ {} [{}] — Click to Equip", gear.label, gear.slot)
        };
        let tag = TAG_GEAR_TOGGLE_BASE + isize::try_from(idx).unwrap_or(0);
        add_subview(
            state.content_host,
            make_button(
                NSRect::new(18.0, y, content_w - 36.0, 30.0),
                &title,
                tag,
                state.handler,
                equipped,
                pal,
            )?,
        )?;
    }
    Ok(())
}

fn render_settings_tab(
    state: &MainThreadUiState,
    content_w: f64,
    pal: &BuddyStudioPalette,
) -> Result<(), BuddyError> {
    let snap = &state.vm.snapshot;
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 12.0, content_w - 36.0, 18.0),
            "BUDDY BRAIN & LOCAL MODEL",
            11.0,
            true,
            pal.accent,
        )?,
    )?;

    let brains = [
        ("Code Brain", BrainKind::Code, TAG_BRAIN_CODE),
        ("Local LLM", BrainKind::LocalLlm, TAG_BRAIN_LOCAL_LLM),
        ("Off", BrainKind::Off, TAG_BRAIN_OFF),
    ];
    for (idx, (title, kind, tag)) in brains.iter().enumerate() {
        let x = 18.0 + (idx as f64) * 150.0;
        add_subview(
            state.content_host,
            make_button(
                NSRect::new(x, 36.0, 140.0, 28.0),
                title,
                *tag,
                state.handler,
                snap.brain == *kind,
                pal,
            )?,
        )?;
    }

    let model_detail = if snap.model_loaded {
        format!(
            "Local model loaded: {} ({})",
            snap.model_name.as_deref().unwrap_or("gguf"),
            snap.inference_device
        )
    } else if let Some(ref reason) = snap.fallback_reason {
        format!("Model fallback: {reason}")
    } else {
        "Drop GGUF weights into ~/.owo/buddy/models/ for Local LLM.".to_owned()
    };
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 72.0, content_w - 36.0, 18.0),
            &model_detail,
            11.5,
            false,
            pal.muted,
        )?,
    )?;

    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 102.0, content_w - 36.0, 18.0),
            "SETTINGS (BACKED BY ~/.owo/ VIA OWOD)",
            11.0,
            true,
            pal.accent,
        )?,
    )?;

    let enabled_label = if snap.buddy_enabled {
        "Buddy Companion: Enabled (Click to Hide)"
    } else {
        "Buddy Companion: Hidden (Click to Enable)"
    };
    add_subview(
        state.content_host,
        make_button(
            NSRect::new(18.0, 126.0, content_w - 36.0, 30.0),
            enabled_label,
            TAG_TOGGLE_ENABLED,
            state.handler,
            snap.buddy_enabled,
            pal,
        )?,
    )?;

    let audio_label = if snap.display_audio {
        "Buddy Audio Cues: On (Click to Mute)"
    } else {
        "Buddy Audio Cues: Muted (Click to Enable)"
    };
    add_subview(
        state.content_host,
        make_button(
            NSRect::new(18.0, 164.0, content_w - 36.0, 30.0),
            audio_label,
            TAG_TOGGLE_AUDIO,
            state.handler,
            snap.display_audio,
            pal,
        )?,
    )?;

    let biome_label = state.vm.display_biome_label();
    add_subview(
        state.content_host,
        make_button(
            NSRect::new(18.0, 202.0, content_w - 36.0, 30.0),
            &biome_label,
            TAG_CYCLE_BIOME,
            state.handler,
            false,
            pal,
        )?,
    )?;

    // Quick minimal clean focus preset routing through `config.set display.biome=slate-dark` +
    // `buddy.enabled=false` while keeping the Helper brain and Studio UI online.
    add_subview(
        state.content_host,
        make_button(
            NSRect::new(18.0, 240.0, content_w - 36.0, 30.0),
            "Minimal Clean Focus (slate-dark, Hide Buddy)",
            TAG_MINIMAL_FOCUS,
            state.handler,
            false,
            pal,
        )?,
    )?;

    // Compact FleetHealthSummary badge (`owod OK`, version skew, permissions needing action).
    let fleet_color = if state.vm.connection_state == StudioConnectionState::Disconnected {
        pal.err
    } else if snap.fleet_health.needs_attention() {
        pal.warn
    } else {
        pal.ok
    };
    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 282.0, content_w - 36.0, 18.0),
            &state.vm.fleet_health_label(),
            11.5,
            true,
            fleet_color,
        )?,
    )?;

    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 306.0, content_w - 36.0, 18.0),
            &state.vm.habitat_status_label(),
            11.5,
            false,
            if state.vm.connection_state == StudioConnectionState::Disconnected {
                pal.err
            } else {
                pal.muted
            },
        )?,
    )?;

    add_subview(
        state.content_host,
        make_label(
            NSRect::new(18.0, 330.0, content_w - 36.0, 18.0),
            &format!(
                "Buddy Root: {}  ·  Pack Rev: {}",
                state.vm.buddy_root_display, snap.pack_rev
            ),
            11.5,
            false,
            pal.muted,
        )?,
    )?;

    Ok(())
}

fn show_or_toggle_panel(state: &mut MainThreadUiState, force_open: bool) {
    let panel_visible = get_sel(c"isVisible")
        .map(|sel| unsafe { msg_send!(state.panel, sel => i8) != 0 })
        .unwrap_or(state.vm.is_visible);
    let app_active = get_sel(c"isActive")
        .map(|sel| unsafe { msg_send!(state.app, sel => i8) != 0 })
        .unwrap_or(false);
    if should_close_on_status_click(force_open, panel_visible, app_active, state.vm.is_pinned) {
        state.vm.is_visible = false;
        // SAFETY: Hides floating Studio panel without releasing it.
        if let Ok(sel_out) = get_sel(c"orderOut:") {
            unsafe {
                msg_send!(state.panel, sel_out, (std::ptr::null::<c_void>(), *const c_void) => ())
            };
        }
        return;
    }

    state.vm.is_visible = true;
    // Render immediately from cached state and trigger non-blocking background sync so opening
    // the popover never stalls the AppKit main thread when `owod` is unreachable.
    let _ = render_studio_ui(state);
    state.sync.request_refresh();
    // SAFETY: Activates app and brings Studio panel forward.
    if let (Ok(sel_act), Ok(sel_front)) = (
        get_sel(c"activateIgnoringOtherApps:"),
        get_sel(c"makeKeyAndOrderFront:"),
    ) {
        unsafe {
            msg_send!(state.app, sel_act, (1_i8, i8) => ());
            msg_send!(state.panel, sel_front, (std::ptr::null::<c_void>(), *const c_void) => ());
        }
    }
}

fn request_quit_now(state: &mut MainThreadUiState) {
    state.vm.request_quit();
    state.sync.request_shutdown();
    stop_runloop(state.app);
}

fn dispatch_tag_action(state: &mut MainThreadUiState, tag: isize) {
    if tag == TAG_MENU_QUIT {
        request_quit_now(state);
        return;
    }

    let requires_owod = !matches!(
        tag,
        t if (TAG_NAV_BASE..TAG_NAV_BASE + 3).contains(&t)
            || t == TAG_PIN
            || t == TAG_MENU_PIN
            || t == TAG_CLOSE
            || t == TAG_MENU_OPEN
    );
    if requires_owod && state.vm.connection_state != StudioConnectionState::Connected {
        if state.vm.last_error.is_none() {
            state.vm.last_error = Some(match state.vm.connection_state {
                StudioConnectionState::Connecting => "Connecting to owod…".to_owned(),
                StudioConnectionState::Disconnected | StudioConnectionState::Connected => {
                    "Disconnected from owod — waiting to reconnect".to_owned()
                }
            });
        }
        state.sync.request_refresh();
        let _ = render_studio_ui(state);
        return;
    }

    match tag {
        t if (TAG_NAV_BASE..TAG_NAV_BASE + 3).contains(&t) => {
            if let Some(tab) = BuddyStudioTab::from_index((t - TAG_NAV_BASE) as usize) {
                state.vm.select_tab(tab);
                state.sync.request_refresh();
            }
        }
        TAG_DOCK_PET | TAG_CARE_PET | TAG_MENU_PET => {
            let _ = state.vm.care(&state.transport, CareAction::Pet);
        }
        TAG_DOCK_RELOAD => {
            let _ = state.vm.pack_reload(&state.transport);
        }
        TAG_PIN | TAG_MENU_PIN => {
            let _ = state.vm.toggle_pin();
        }
        TAG_CLOSE => {
            state.vm.is_visible = false;
            if let Ok(sel_out) = get_sel(c"orderOut:") {
                unsafe {
                    msg_send!(state.panel, sel_out, (std::ptr::null::<c_void>(), *const c_void) => ());
                }
            }
            return;
        }
        TAG_BRAIN_CODE => {
            let _ = state.vm.set_brain(&state.transport, BrainKind::Code);
        }
        TAG_BRAIN_LOCAL_LLM => {
            let _ = state.vm.set_brain(&state.transport, BrainKind::LocalLlm);
        }
        TAG_BRAIN_OFF => {
            let _ = state.vm.set_brain(&state.transport, BrainKind::Off);
        }
        TAG_TOGGLE_ENABLED => {
            let next = !state.vm.snapshot.buddy_enabled;
            let _ = state.vm.set_buddy_enabled(&state.transport, next);
        }
        TAG_TOGGLE_AUDIO => {
            let next = !state.vm.snapshot.display_audio;
            let _ = state.vm.set_display_audio(&state.transport, next);
        }
        TAG_CYCLE_BIOME => {
            let biomes = &state.vm.snapshot.available_biomes;
            if !biomes.is_empty() {
                let cur_idx = biomes
                    .iter()
                    .position(|b| b == &state.vm.snapshot.display_biome)
                    .unwrap_or(0);
                let next_biome = biomes[(cur_idx + 1) % biomes.len()].clone();
                let _ = state.vm.set_display_biome(&state.transport, &next_biome);
            }
        }
        TAG_MINIMAL_FOCUS => {
            let _ = state.vm.set_minimal_focus_mode(&state.transport);
        }
        TAG_MENU_OPEN => {
            show_or_toggle_panel(state, true);
            return;
        }
        t if (TAG_BUDDY_PICK_BASE..TAG_GEAR_TOGGLE_BASE).contains(&t) => {
            let idx = (t - TAG_BUDDY_PICK_BASE) as usize;
            if let Some(id) = state.vm.snapshot.buddies.get(idx).map(|b| b.id.clone()) {
                let _ = state.vm.select_buddy(&state.transport, &id);
            }
        }
        t if (TAG_GEAR_TOGGLE_BASE..TAG_MENU_OPEN).contains(&t) => {
            let idx = (t - TAG_GEAR_TOGGLE_BASE) as usize;
            if let Some(gear) = state.vm.snapshot.gear.get(idx).cloned() {
                let equipped = state
                    .vm
                    .snapshot
                    .equipped_gear
                    .get(&gear.slot)
                    .is_some_and(|cur| cur == &gear.id);
                let target = if equipped {
                    None
                } else {
                    Some(gear.id.as_str())
                };
                let _ = state.vm.equip_gear(&state.transport, &gear.slot, target);
            }
        }
        _ => {}
    }

    let _ = render_studio_ui(state);
}

unsafe extern "C" fn imp_always_yes(_self: NonNull<c_void>, _cmd: NonNull<c_void>) -> i8 {
    1
}

fn forward_panel_perform_key_equivalent(
    receiver: NonNull<c_void>,
    cmd: NonNull<c_void>,
    event: Option<NonNull<c_void>>,
) -> i8 {
    let Ok(super_class) = get_class(c"NSPanel") else {
        return 0;
    };
    let mut sup = ObjcSuper {
        receiver,
        super_class,
    };
    // SAFETY: Standard ObjC `objc_msgSendSuper` dispatch to `-[NSPanel performKeyEquivalent:]`.
    unsafe {
        let f: unsafe extern "C" fn(
            *mut ObjcSuper,
            NonNull<c_void>,
            Option<NonNull<c_void>>,
        ) -> i8 = std::mem::transmute(objc_msgSendSuper as *const c_void);
        f(&mut sup, cmd, event)
    }
}

unsafe extern "C" fn imp_panel_perform_key_equivalent(
    this: NonNull<c_void>,
    cmd: NonNull<c_void>,
    event: Option<NonNull<c_void>>,
) -> i8 {
    let Some(ev) = event else {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    };
    let (Ok(sel_type), Ok(sel_mods), Ok(sel_chars), Ok(sel_utf8)) = (
        get_sel(c"type"),
        get_sel(c"modifierFlags"),
        get_sel(c"charactersIgnoringModifiers"),
        get_sel(c"UTF8String"),
    ) else {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    };
    let ev_type: usize = unsafe { msg_send!(ev, sel_type => usize) };
    if ev_type != NS_EVENT_TYPE_KEY_DOWN {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    }
    let mods: usize = unsafe { msg_send!(ev, sel_mods => usize) };
    if (mods & NS_EVENT_MODIFIER_MASK) != NS_EVENT_MODIFIER_FLAG_COMMAND {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    }
    let Some(chars_obj) = (unsafe { msg_send!(ev, sel_chars => Option<NonNull<c_void>>) }) else {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    };
    let utf8_ptr: *const c_char = unsafe { msg_send!(chars_obj, sel_utf8 => *const c_char) };
    if utf8_ptr.is_null() {
        return forward_panel_perform_key_equivalent(this, cmd, event);
    }
    // SAFETY: `UTF8String` returns a NUL-terminated C string valid for the autorelease pool scope.
    let key = unsafe { CStr::from_ptr(utf8_ptr) }.to_string_lossy();
    if key.eq_ignore_ascii_case("q") {
        UI_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    request_quit_now(state);
                }
            }
        });
        return 1;
    }
    forward_panel_perform_key_equivalent(this, cmd, event)
}

unsafe extern "C" fn imp_handle_action(
    _self: NonNull<c_void>,
    _cmd: NonNull<c_void>,
    sender: Option<NonNull<c_void>>,
) {
    let Some(sender) = sender else { return };
    let Ok(sel_tag) = get_sel(c"tag") else { return };
    // SAFETY: `sender` is an `NSControl*` or `NSMenuItem*` responding to `-tag`.
    let tag: isize = unsafe { msg_send!(sender, sel_tag => isize) };
    UI_STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                dispatch_tag_action(state, tag);
            }
        }
    });
}

unsafe extern "C" fn imp_handle_status_click(
    _self: NonNull<c_void>,
    _cmd: NonNull<c_void>,
    sender: Option<NonNull<c_void>>,
) {
    // Extract menu inputs and drop the `UI_STATE` borrow BEFORE calling
    // `popUpMenuPositioningItem:atLocation:inView:`, because AppKit runs a synchronous modal
    // menu tracking loop that invokes `imp_handle_action` before returning.
    let rescue_menu_args: Option<(NonNull<c_void>, [&'static str; 4], NonNull<c_void>)> = UI_STATE
        .with(|cell| {
            let Ok(mut guard) = cell.try_borrow_mut() else {
                return None;
            };
            let state = guard.as_mut()?;

            let mut is_right_click = false;
            if let Ok(sel_ev) = get_sel(c"currentEvent") {
                if let Some(ev) = unsafe { msg_send!(state.app, sel_ev => Option<NonNull<c_void>>) }
                {
                    if let (Ok(sel_type), Ok(sel_mods)) =
                        (get_sel(c"type"), get_sel(c"modifierFlags"))
                    {
                        let ev_type: usize = unsafe { msg_send!(ev, sel_type => usize) };
                        let mods: usize = unsafe { msg_send!(ev, sel_mods => usize) };
                        // NSEventTypeRightMouseUp == 4, NSEventModifierFlagControl == 1 << 18.
                        is_right_click = ev_type == 4 || (mods & (1 << 18)) != 0;
                    }
                }
            }

            if is_right_click {
                let btn = sender?;
                Some((
                    state.handler,
                    state.vm.status_bar_presentation().rescue_menu_titles(),
                    btn,
                ))
            } else {
                show_or_toggle_panel(state, false);
                None
            }
        });

    if let Some((handler, titles, btn)) = rescue_menu_args {
        let _ = pop_up_rescue_menu(handler, titles, btn);
    }
}

unsafe extern "C" fn imp_window_will_close(
    _self: NonNull<c_void>,
    _cmd: NonNull<c_void>,
    _notification: Option<NonNull<c_void>>,
) {
    UI_STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                state.vm.is_visible = false;
            }
        }
    });
}

unsafe extern "C" fn imp_handle_poll_timer(
    _self: NonNull<c_void>,
    _cmd: NonNull<c_void>,
    _timer: Option<NonNull<c_void>>,
) {
    UI_STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if let Some(outcome) = state.sync.take_update(&mut state.last_sync_rev) {
            state.vm.apply_sync_outcome(outcome);
            // Always update the menu-bar tooltip even while the popover is closed.
            let _ = update_status_bar_tooltip(state);
            // Re-render whenever visible, including Disconnected/error states so `last_error`
            // is never hidden behind stale UI.
            if state.vm.is_visible {
                let _ = render_studio_ui(state);
            }
        }
        if state.sync.shutdown.load(Ordering::Acquire) {
            stop_runloop(state.app);
        }
    });
}

fn pop_up_rescue_menu(
    handler: NonNull<c_void>,
    titles: [&'static str; 4],
    anchor: NonNull<c_void>,
) -> Result<(), BuddyError> {
    let menu_cls = get_class(c"NSMenu")?;
    let item_cls = get_class(c"NSMenuItem")?;
    let sel_alloc = get_sel(c"alloc")?;
    let sel_init_title = get_sel(c"initWithTitle:")?;
    let sel_init_item = get_sel(c"initWithTitle:action:keyEquivalent:")?;
    let sel_autorelease = get_sel(c"autorelease")?;
    let sel_add_item = get_sel(c"addItem:")?;
    let sel_action = get_sel(c"handleAction:")?;

    let menu_alloc = unsafe { msg_send!(menu_cls, sel_alloc => Option<NonNull<c_void>>) }
        .ok_or_else(|| BuddyError::InvalidParams("NSMenu alloc nil".into()))?;
    let menu = unsafe {
        msg_send!(menu_alloc, sel_init_title, (ns_string("OwO Buddy")?, NonNull<c_void>) => Option<NonNull<c_void>>)
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSMenu init nil".into()))?;
    let _ = unsafe { msg_send!(menu, sel_autorelease => Option<NonNull<c_void>>) };

    let tags = [TAG_MENU_OPEN, TAG_MENU_PIN, TAG_MENU_PET, TAG_MENU_QUIT];
    let empty_key = ns_string("")?;
    let quit_key = ns_string("q")?;
    for (title, tag) in titles.iter().zip(tags.iter()) {
        let item_alloc = unsafe { msg_send!(item_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("NSMenuItem alloc nil".into()))?;
        let key_eq = if *tag == TAG_MENU_QUIT {
            quit_key
        } else {
            empty_key
        };
        let item = unsafe {
            msg_send!(
                item_alloc,
                sel_init_item,
                (ns_string(title)?, NonNull<c_void>),
                (sel_action, NonNull<c_void>),
                (key_eq, NonNull<c_void>) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| BuddyError::InvalidParams("NSMenuItem init nil".into()))?;
        let _ = unsafe { msg_send!(item, sel_autorelease => Option<NonNull<c_void>>) };
        unsafe {
            msg_send!(item, get_sel(c"setTarget:")?, (handler, NonNull<c_void>) => ());
            msg_send!(item, get_sel(c"setTag:")?, (*tag, isize) => ());
            msg_send!(menu, sel_add_item, (item, NonNull<c_void>) => ());
        }
    }

    let sel_popup = get_sel(c"popUpMenuPositioningItem:atLocation:inView:")?;
    let loc = NSPoint { x: 0.0, y: 24.0 };
    // SAFETY: Displays contextual menu anchored under the status-bar button.
    let _: i8 = unsafe {
        msg_send!(
            menu,
            sel_popup,
            (std::ptr::null::<c_void>(), *const c_void),
            (loc, NSPoint),
            (anchor, NonNull<c_void>) => i8
        )
    };
    Ok(())
}

struct RegisteredObjcClasses {
    panel: NonNull<c_void>,
    flipped: NonNull<c_void>,
    handler: NonNull<c_void>,
}

fn ensure_objc_classes() -> Result<RegisteredObjcClasses, BuddyError> {
    let register_if_missing = |name: &CStr,
                               super_name: &CStr,
                               methods: &[(&CStr, *const c_void, &CStr)]|
     -> Result<NonNull<c_void>, BuddyError> {
        if let Ok(existing) = get_class(name) {
            return Ok(existing);
        }
        let superclass = get_class(super_name)?;
        // SAFETY: Allocates unique runtime ObjC class pair.
        let cls = unsafe { objc_allocateClassPair(superclass, name.as_ptr(), 0) }
            .ok_or_else(|| BuddyError::InvalidParams("objc_allocateClassPair failed".into()))?;
        for (sel_name, imp, types) in methods {
            let sel = get_sel(sel_name)?;
            let ok = unsafe { class_addMethod(cls, sel, *imp, types.as_ptr()) };
            if ok == 0 {
                return Err(BuddyError::InvalidParams("class_addMethod failed".into()));
            }
        }
        unsafe { objc_registerClassPair(cls) };
        Ok(cls)
    };

    let panel_cls = register_if_missing(
        c"OwoBuddyStudioPanel",
        c"NSPanel",
        &[
            (
                c"canBecomeKeyWindow",
                imp_always_yes as *const c_void,
                c"c@:",
            ),
            (
                c"canBecomeMainWindow",
                imp_always_yes as *const c_void,
                c"c@:",
            ),
            (
                c"performKeyEquivalent:",
                imp_panel_perform_key_equivalent as *const c_void,
                c"c@:@",
            ),
        ],
    )?;
    let flipped_cls = register_if_missing(
        c"OwoBuddyFlippedView",
        c"NSView",
        &[(c"isFlipped", imp_always_yes as *const c_void, c"c@:")],
    )?;
    let handler_cls = register_if_missing(
        c"OwoBuddyActionHandler",
        c"NSObject",
        &[
            (
                c"handleAction:",
                imp_handle_action as *const c_void,
                c"v@:@",
            ),
            (
                c"handleStatusClick:",
                imp_handle_status_click as *const c_void,
                c"v@:@",
            ),
            (
                c"handlePollTimer:",
                imp_handle_poll_timer as *const c_void,
                c"v@:@",
            ),
            (
                c"windowWillClose:",
                imp_window_will_close as *const c_void,
                c"v@:@",
            ),
        ],
    )?;
    Ok(RegisteredObjcClasses {
        panel: panel_cls,
        flipped: flipped_cls,
        handler: handler_cls,
    })
}

type EmbeddedBuddyWorker = (Option<owo_ctl::WakePipeWaker>, JoinHandle<()>);

fn ensure_embedded_service(
    config: &BuddyAppLaunchConfig,
    transport: &OwodStudioClient,
    worker: &mut Option<EmbeddedBuddyWorker>,
    shutdown: &Arc<AtomicBool>,
) -> bool {
    if shutdown.load(Ordering::Acquire) {
        return false;
    }
    if let Some((_, handle)) = worker.as_ref() {
        if handle.is_finished() {
            if let Some((_, finished)) = worker.take() {
                let _ = finished.join();
            }
        }
    }

    if !config.embed_service {
        return transport.is_buddy_registered().unwrap_or(false);
    }

    if worker.is_none() {
        let mut svc_cfg = BuddyServiceConfig::new(config.buddy_root.clone());
        svc_cfg.initial_brain = config.initial_brain;
        let Ok(svc) = BuddyService::new_live(svc_cfg) else {
            return false;
        };
        let shared = Arc::new(Mutex::new(svc));
        let sock = config.socket_path.clone();
        let flag = Arc::clone(shutdown);
        let wake_pipe = owo_ctl::WakePipe::new().ok();
        let wake_waker = wake_pipe.as_ref().map(owo_ctl::WakePipe::waker);
        *worker = Some((
            wake_waker,
            thread::spawn(move || {
                let wake_fd = wake_pipe.as_ref().map(owo_ctl::WakePipe::read_fd);
                let _ = run_owod_service_loop_with_wake(&sock, shared, &flag, wake_fd);
            }),
        ));
    }

    // Give the embedded service up to 1s to register `service_id = "buddy"` before fetching,
    // checking `shutdown` every 25ms so Quit never stalls.
    for _ in 0..40 {
        if shutdown.load(Ordering::Acquire) {
            return false;
        }
        if transport.is_buddy_registered().unwrap_or(false) {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

struct SyncWorkerGuard {
    coordinator: Arc<SyncCoordinator>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for SyncWorkerGuard {
    fn drop(&mut self) {
        self.coordinator.request_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct StudioWatch {
    stream: std::os::unix::net::UnixStream,
    max_frame_bytes: usize,
}

impl StudioWatch {
    fn connect(socket_path: &std::path::Path) -> Result<Self, BuddyError> {
        let mut client = CtlClient::connect_with_policy(
            socket_path,
            STUDIO_POLL_TIMEOUT,
            &PeerAuthPolicy::default(),
        )
        .map_err(BuddyError::Ctl)?;
        let pid = std::process::id().max(1);
        client
            .handshake(&HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Client,
                client: ClientIdentity {
                    service_id: None,
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    pid,
                    instance_id: format!("owo-buddy-studio-watch-{pid}"),
                },
                capabilities: vec!["commands".into()],
                features: vec![FEATURE_RPC_CANCEL.into()],
                required_features: Vec::new(),
            })
            .map_err(BuddyError::Ctl)?;
        let mut params = serde_json::Map::new();
        client
            .call("state.watch", params.clone())
            .map_err(BuddyError::Ctl)?;
        params.insert(
            "topics".into(),
            serde_json::Value::Array(vec![serde_json::Value::String("buddy.*".into())]),
        );
        let _ = client.call("events.subscribe", params);
        let max_frame_bytes = client.max_frame_bytes();
        let stream = client.into_inner();
        Ok(Self {
            stream,
            max_frame_bytes,
        })
    }

    fn wait_for_event_or_refresh(&mut self, coordinator: &SyncCoordinator) {
        let fd = self.stream.as_raw_fd();
        loop {
            if coordinator.shutdown.load(Ordering::Acquire) {
                return;
            }
            if let Ok(guard) = coordinator.shared.lock() {
                if guard.force_poll {
                    drop(guard);
                    coordinator.wait_for_next_tick(Duration::from_millis(1));
                    return;
                }
            }
            match wait_ready(fd, PollInterest::Readable, STUDIO_WATCH_IDLE) {
                Ok(ready) if ready.readable || ready.hangup => {
                    let _ = owo_ctl::read_frame(&mut self.stream, self.max_frame_bytes);
                    return;
                }
                Ok(_) => {
                    if coordinator.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

fn spawn_studio_sync_worker(
    config: BuddyAppLaunchConfig,
    coordinator: Arc<SyncCoordinator>,
) -> SyncWorkerGuard {
    let worker_coord = Arc::clone(&coordinator);
    let handle = thread::spawn(move || {
        let poll_transport =
            OwodStudioClient::with_timeout(config.socket_path.clone(), STUDIO_POLL_TIMEOUT);
        let mut embedded_worker: Option<EmbeddedBuddyWorker> = None;

        let mut watch = StudioWatch::connect(&config.socket_path).ok();
        while !worker_coord.shutdown.load(Ordering::Acquire) {
            let outcome = step_studio_sync(&poll_transport, || {
                ensure_embedded_service(
                    &config,
                    &poll_transport,
                    &mut embedded_worker,
                    &worker_coord.shutdown,
                )
            });
            let connected = matches!(outcome, StudioSyncOutcome::Connected(_));
            worker_coord.publish(outcome);
            if connected {
                if let Some(watch_client) = watch.as_mut() {
                    watch_client.wait_for_event_or_refresh(&worker_coord);
                } else {
                    watch = StudioWatch::connect(&config.socket_path).ok();
                    worker_coord.wait_for_next_tick(STUDIO_WATCH_IDLE);
                }
            } else {
                worker_coord.wait_for_next_tick(STUDIO_RECONNECT_BACKOFF);
            }
        }

        if let Some((waker, handle)) = embedded_worker {
            if let Some(w) = waker {
                let _ = w.wake();
            }
            let _ = handle.join();
        }
    });
    SyncWorkerGuard {
        coordinator,
        handle: Some(handle),
    }
}

/// Launches the native macOS `OwO Buddy.app` menu-bar icon & pinnable Studio UI.
///
/// Stays online across all biomes (including minimal clean themes) and routes 100% of Studio
/// reads/mutations through `owod.sock`.
pub fn run_buddy_app(mut config: BuddyAppLaunchConfig) -> Result<(), BuddyError> {
    let instance_lock =
        ServiceInstanceLock::try_acquire_for_socket(&config.socket_path, BUDDY_SERVICE_ID)?;
    config.embed_service = instance_lock.is_some();
    let _instance_lock = instance_lock;
    let coordinator = Arc::new(SyncCoordinator::new());
    let transport = OwodStudioClient::new(config.socket_path.clone());

    let _pool = AutoreleasePool::push();
    let RegisteredObjcClasses {
        panel: panel_cls,
        flipped: flipped_cls,
        handler: handler_cls,
    } = ensure_objc_classes()?;

    let app_cls = get_class(c"NSApplication")?;
    let app =
        unsafe { msg_send!(app_cls, get_sel(c"sharedApplication")? => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                BuddyError::InvalidParams("NSApplication sharedApplication nil".into())
            })?;

    // Accessory policy (`1`) matches `LSUIElement = true` menu-bar apps (`OwO Speak`, `OwO Macros`).
    unsafe {
        let _: i8 = msg_send!(app, get_sel(c"setActivationPolicy:")?, (1_isize, isize) => i8);
    }

    // Apply official OwO Workshop `AppIcon.icns` to `NSApp.applicationIconImage`.
    let app_icon = load_embedded_app_icon()?;
    unsafe {
        msg_send!(
            app,
            get_sel(c"setApplicationIconImage:")?,
            (app_icon.as_non_null(), NonNull<c_void>) => ()
        );
    }

    let handler_alloc =
        unsafe { msg_send!(handler_cls, get_sel(c"alloc")? => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("handler alloc nil".into()))?;
    let handler_ptr =
        unsafe { msg_send!(handler_alloc, get_sel(c"init")? => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("handler init nil".into()))?;
    let _owned_handler = OwnedObjc::from_owned(handler_ptr);

    // Install top menu-bar `NSStatusItem` with monochrome template pixel-head silhouette.
    let status_bar_cls = get_class(c"NSStatusBar")?;
    let system_bar = unsafe {
        msg_send!(status_bar_cls, get_sel(c"systemStatusBar")? => Option<NonNull<c_void>>)
    }
    .ok_or_else(|| BuddyError::InvalidParams("NSStatusBar systemStatusBar nil".into()))?;
    let status_item = unsafe {
        msg_send!(system_bar, get_sel(c"statusItemWithLength:")?, (-2.0_f64, f64) => Option<NonNull<c_void>>)
    }
    .ok_or_else(|| BuddyError::InvalidParams("statusItemWithLength: nil".into()))?;

    let status_glyph = build_pixel_head_status_image()?;
    if let Some(button) =
        unsafe { msg_send!(status_item, get_sel(c"button")? => Option<NonNull<c_void>>) }
    {
        // LeftMouseUp (1 << 2) | RightMouseUp (1 << 4) = 0x14.
        let mask: usize = (1 << 2) | (1 << 4);
        unsafe {
            msg_send!(button, get_sel(c"setImage:")?, (status_glyph.as_non_null(), NonNull<c_void>) => ());
            msg_send!(button, get_sel(c"setTarget:")?, (handler_ptr, NonNull<c_void>) => ());
            msg_send!(button, get_sel(c"setAction:")?, (get_sel(c"handleStatusClick:")?, NonNull<c_void>) => ());
            let _: isize = msg_send!(button, get_sel(c"sendActionOn:")?, (mask, usize) => isize);
            msg_send!(button, get_sel(c"setToolTip:")?, (ns_string("OwO Buddy")?, NonNull<c_void>) => ());
        }
    }

    // Build borderless dark-studio Variant C Pinnable `NSPanel` (`660x462`).
    let layout = BuddyStudioLayout::default();
    let content_rect = NSRect::new(0.0, 0.0, layout.width, layout.height);
    let panel_alloc =
        unsafe { msg_send!(panel_cls, get_sel(c"alloc")? => Option<NonNull<c_void>>) }
            .ok_or_else(|| BuddyError::InvalidParams("panel alloc nil".into()))?;
    let panel_ptr = unsafe {
        msg_send!(
            panel_alloc,
            get_sel(c"initWithContentRect:styleMask:backing:defer:")?,
            (content_rect, NSRect),
            (0_usize, usize),
            (2_usize, usize),
            (0_i8, i8) => Option<NonNull<c_void>>
        )
    }
    .ok_or_else(|| BuddyError::InvalidParams("panel init nil".into()))?;
    let _owned_panel = OwnedObjc::from_owned(panel_ptr);

    let clear_color = ns_color_srgb(0, 0, 0, 0.0)?;
    // Force Dark Aqua appearance so NSButton titles stay legible on dark-studio surfaces even when
    // macOS system appearance is set to Light Mode.
    let appearance_cls = get_class(c"NSAppearance")?;
    let dark_aqua = unsafe {
        msg_send!(
            appearance_cls,
            get_sel(c"appearanceNamed:")?,
            (ns_string("NSAppearanceNameDarkAqua")?, NonNull<c_void>) => Option<NonNull<c_void>>
        )
    };
    // NSWindowCollectionBehaviorMoveToActiveSpace (2) | FullScreenAuxiliary (256)
    let collection_behavior: usize = 2 | 256;
    unsafe {
        if let Some(app_dark) = dark_aqua {
            msg_send!(panel_ptr, get_sel(c"setAppearance:")?, (app_dark, NonNull<c_void>) => ());
        }
        msg_send!(panel_ptr, get_sel(c"setOpaque:")?, (0_i8, i8) => ());
        msg_send!(panel_ptr, get_sel(c"setBackgroundColor:")?, (clear_color, NonNull<c_void>) => ());
        msg_send!(panel_ptr, get_sel(c"setHasShadow:")?, (1_i8, i8) => ());
        msg_send!(panel_ptr, get_sel(c"setMovableByWindowBackground:")?, (1_i8, i8) => ());
        msg_send!(panel_ptr, get_sel(c"setReleasedWhenClosed:")?, (0_i8, i8) => ());
        msg_send!(panel_ptr, get_sel(c"setHidesOnDeactivate:")?, (0_i8, i8) => ());
        msg_send!(panel_ptr, get_sel(c"setDelegate:")?, (handler_ptr, NonNull<c_void>) => ());
        msg_send!(panel_ptr, get_sel(c"setCollectionBehavior:")?, (collection_behavior, usize) => ());
        msg_send!(panel_ptr, get_sel(c"center")? => ());
    }

    struct PanelDelegateCleanup {
        panel: NonNull<c_void>,
        status_item: NonNull<c_void>,
    }
    impl Drop for PanelDelegateCleanup {
        fn drop(&mut self) {
            if let Ok(sel_del) = get_sel(c"setDelegate:") {
                unsafe {
                    msg_send!(self.panel, sel_del, (std::ptr::null::<c_void>(), *const c_void) => ())
                };
            }
            if let Ok(sel_out) = get_sel(c"orderOut:") {
                unsafe {
                    msg_send!(self.panel, sel_out, (std::ptr::null::<c_void>(), *const c_void) => ())
                };
            }
            if let Ok(sel_btn) = get_sel(c"button") {
                if let Some(btn) =
                    unsafe { msg_send!(self.status_item, sel_btn => Option<NonNull<c_void>>) }
                {
                    if let Ok(sel_tgt) = get_sel(c"setTarget:") {
                        unsafe {
                            msg_send!(btn, sel_tgt, (std::ptr::null::<c_void>(), *const c_void) => ())
                        };
                    }
                }
            }
        }
    }
    let _delegate_cleanup = PanelDelegateCleanup {
        panel: panel_ptr,
        status_item,
    };

    let initial_pal = BuddyStudioPalette::for_biome(crate::studio::DEFAULT_STUDIO_BIOME);
    let root_view = make_flipped_view(flipped_cls, content_rect)?;
    let left_rail = make_flipped_view(flipped_cls, NSRect::from_studio(layout.left_rail()))?;
    let top_header = make_flipped_view(flipped_cls, NSRect::from_studio(layout.top_header()))?;
    let content_host = make_flipped_view(flipped_cls, NSRect::from_studio(layout.content_pane()))?;

    let brand_rect = layout.brand_header();
    let brand_label = make_label(
        NSRect::new(brand_rect.x, brand_rect.y, brand_rect.width, 20.0),
        "OWO BUDDY",
        13.5,
        true,
        initial_pal.accent,
    )?;
    let status_badge = make_label(
        NSRect::new(brand_rect.x, brand_rect.y + 21.0, brand_rect.width, 16.0),
        "Connecting…",
        11.0,
        false,
        initial_pal.muted,
    )?;
    add_subview(left_rail, brand_label)?;
    add_subview(left_rail, status_badge)?;

    let nav_rects = layout.nav_items();
    let nav0 = make_button(
        NSRect::from_studio(nav_rects[0]),
        BuddyStudioTab::Buddy.title(),
        TAG_NAV_BASE,
        handler_ptr,
        true,
        &initial_pal,
    )?;
    let nav1 = make_button(
        NSRect::from_studio(nav_rects[1]),
        BuddyStudioTab::Gear.title(),
        TAG_NAV_BASE + 1,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    let nav2 = make_button(
        NSRect::from_studio(nav_rects[2]),
        BuddyStudioTab::Settings.title(),
        TAG_NAV_BASE + 2,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    add_subview(left_rail, nav0)?;
    add_subview(left_rail, nav1)?;
    add_subview(left_rail, nav2)?;

    let dock_pet = make_button(
        NSRect::from_studio(layout.dock_pet_button()),
        "Pet Buddy",
        TAG_DOCK_PET,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    let dock_reload = make_button(
        NSRect::from_studio(layout.dock_reload_button()),
        "Reload Packs",
        TAG_DOCK_RELOAD,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    let dock_quit = make_button(
        NSRect::from_studio(layout.dock_quit_button()),
        "Quit OwO Buddy",
        TAG_MENU_QUIT,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    add_subview(left_rail, dock_pet)?;
    add_subview(left_rail, dock_reload)?;
    add_subview(left_rail, dock_quit)?;

    let header_title = make_label(
        NSRect::new(16.0, 10.0, 160.0, 20.0),
        "Buddy",
        14.0,
        true,
        initial_pal.text,
    )?;
    let header_feedback = make_label(
        NSRect::new(180.0, 12.0, 200.0, 18.0),
        "Synced via owod",
        11.0,
        false,
        initial_pal.muted,
    )?;
    let pin_rect = layout.pin_button();
    let close_rect = layout.close_button();
    let top_x = layout.top_header().x;
    let pin_button = make_button(
        NSRect::new(
            pin_rect.x - top_x,
            pin_rect.y,
            pin_rect.width,
            pin_rect.height,
        ),
        "Pin",
        TAG_PIN,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    let close_button = make_button(
        NSRect::new(
            close_rect.x - top_x,
            close_rect.y,
            close_rect.width,
            close_rect.height,
        ),
        "×",
        TAG_CLOSE,
        handler_ptr,
        false,
        &initial_pal,
    )?;
    add_subview(top_header, header_title)?;
    add_subview(top_header, header_feedback)?;
    add_subview(top_header, pin_button)?;
    add_subview(top_header, close_button)?;

    add_subview(root_view, left_rail)?;
    add_subview(root_view, top_header)?;
    add_subview(root_view, content_host)?;
    unsafe {
        msg_send!(panel_ptr, get_sel(c"setContentView:")?, (root_view, NonNull<c_void>) => ());
    }

    let vm = BuddyStudioViewModel::new(display_buddy_root(&config.buddy_root));

    let mut state = MainThreadUiState {
        app,
        handler: handler_ptr,
        status_item,
        panel: panel_ptr,
        root_view,
        left_rail,
        top_header,
        content_host,
        brand_label,
        status_badge,
        header_title,
        header_feedback,
        pin_button,
        close_button,
        nav_buttons: [nav0, nav1, nav2],
        dock_buttons: [dock_pet, dock_reload, dock_quit],
        layout,
        transport,
        vm,
        sync: Arc::clone(&coordinator),
        last_sync_rev: 0,
    };
    let _ = render_studio_ui(&state);
    if config.open_window_on_launch {
        show_or_toggle_panel(&mut state, true);
    }

    UI_STATE.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });

    UI_HANDLER_PTR.store(handler_ptr.as_ptr() as usize, Ordering::Release);

    // Spawn the background sync worker only after AppKit setup succeeds. UI refresh is
    // dispatched from the worker when published state changes; idle Studio records 0 timer wakeups.
    let _sync_worker = spawn_studio_sync_worker(config, Arc::clone(&coordinator));

    // Enter AppKit run loop until Quit.
    unsafe {
        msg_send!(app, get_sel(c"run")? => ());
    }

    UI_HANDLER_PTR.store(0, Ordering::Release);
    UI_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
    Ok(())
}
