//! `owo-mux` binary entrypoint wiring [`MetalSceneRenderer`], [`SceneRasterTarget`],
//! [`MuxSlotBridge`], [`MuxSkin`], [`MuxAudioEngine`], [`FramePacer`], [`BoringShell`], and
//! interactive macOS [`OwoMuxView`] for both headless (`--headless`, `--headless-capture`) and
//! windowed (`--window`) execution (`OwO-Workshop/owo-core-v2#12`, `#65`, `#137`, `CHARTER.md`
//! §§5, 9, 10).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_ctl::{resolve_socket_path, CaptureRequest, Clock, RunnerExit, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::headless::{resolve_owo_home, CaptureModal, CapturePopover, HeadlessCaptureState};
use owo_mux::live_data::{resolve_release_current_binary, BinaryWatch};
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{MuxRenderTarget, RenderError, RenderScene, RenderedFrame};
use owo_mux::runtime_bridge::{run_owod_mux_reconnecting_loop, MuxRuntime};
use owo_mux::TARGET_REFRESH_HZ;
use serde_json::{Map, Value};

/// Maximum mean absolute channel difference (0..255) allowed by `--verify-parity`
/// (matches `tests/metal_renderer.rs` full-frame Fun Ancient Temple parity budget).
const PARITY_MAX_MEAN_ABS_DIFF: f64 = 3.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RendererPreference {
    #[default]
    Auto,
    Metal,
    Raster,
}

impl RendererPreference {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "metal" => Ok(Self::Metal),
            "raster" | "cpu" => Ok(Self::Raster),
            other => Err(format!(
                "invalid --renderer '{other}' (expected auto | metal | raster | cpu)"
            )),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    headless_capture: Option<Option<String>>,
    headless: bool,
    window: bool,
    renderer: RendererPreference,
    verify_parity: bool,
    socket: Option<PathBuf>,
    owo_home: Option<PathBuf>,
    show_fps_overlay: bool,
    capture_state: HeadlessCaptureState,
    show_version: bool,
    show_help: bool,
}

#[cfg(test)]
fn parse_args(args: &[String]) -> Result<CliOpts, String> {
    parse_args_with_env(args, None)
}

#[cfg(test)]
fn parse_args_with_env(args: &[String], show_fps_env: Option<&str>) -> Result<CliOpts, String> {
    parse_args_with_context(None, args, show_fps_env)
}

fn is_app_bundle_argv0(argv0: Option<&str>) -> bool {
    argv0.is_some_and(|p| p.contains(".app/Contents/MacOS/"))
}

fn parse_args_with_context(
    argv0: Option<&str>,
    args: &[String],
    show_fps_env: Option<&str>,
) -> Result<CliOpts, String> {
    let mut opts = CliOpts {
        show_fps_overlay: show_fps_env.map(str::trim) == Some("1"),
        ..CliOpts::default()
    };
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--help" | "-h" => {
                opts.show_help = true;
                idx += 1;
            }
            "--version" | "-V" => {
                opts.show_version = true;
                idx += 1;
            }
            "--headless" => {
                opts.headless = true;
                idx += 1;
            }
            "--window" => {
                opts.window = true;
                idx += 1;
            }
            "--fps-overlay" => {
                opts.show_fps_overlay = true;
                idx += 1;
            }
            "--biome" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--biome requires a biome id argument".to_owned());
                };
                opts.capture_state.biome = Some(HeadlessCaptureState::validate_biome(val)?);
                idx += 2;
            }
            "--palette" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--palette requires a palette id argument".to_owned());
                };
                opts.capture_state.palette = Some(HeadlessCaptureState::validate_palette(val)?);
                idx += 2;
            }
            "--popover" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--popover requires auth | biome".to_owned());
                };
                opts.capture_state.popover = Some(CapturePopover::parse(val)?);
                idx += 2;
            }
            "--modal" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--modal requires a modal name argument".to_owned());
                };
                opts.capture_state.modal = Some(CaptureModal::parse(val)?);
                idx += 2;
            }
            "--tab" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--tab requires tickets | speak | files".to_owned());
                };
                opts.capture_state.tab = Some(HeadlessCaptureState::parse_tab(val)?);
                idx += 2;
            }
            "--collapse-right" => {
                opts.capture_state.collapse_right = true;
                idx += 1;
            }
            "--socket" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--socket requires a path argument".to_owned());
                };
                opts.socket = Some(PathBuf::from(val));
                idx += 2;
            }
            "--owo-home" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--owo-home requires a path argument".to_owned());
                };
                opts.owo_home = Some(PathBuf::from(val));
                idx += 2;
            }
            "--headless-capture" => {
                let next_val = args.get(idx + 1).filter(|s| !s.starts_with('-')).cloned();
                idx += if next_val.is_some() { 2 } else { 1 };
                opts.headless_capture = Some(next_val);
            }
            "--renderer" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--renderer requires auto | metal | raster | cpu".to_owned());
                };
                opts.renderer = RendererPreference::parse(val)?;
                idx += 2;
            }
            "--verify-parity" => {
                opts.verify_parity = true;
                idx += 1;
            }
            other => {
                if other.starts_with("-psn_") {
                    // macOS LaunchServices passes `-psn_*` process serial arguments to `.app` bundles.
                    idx += 1;
                } else if let Some(val) = other.strip_prefix("--renderer=") {
                    opts.renderer = RendererPreference::parse(val)?;
                    idx += 1;
                } else {
                    return Err(format!("unknown argument '{other}' (try --help)"));
                }
            }
        }
    }
    if opts.headless && opts.window {
        return Err("--headless and --window cannot be combined".to_owned());
    }
    if is_app_bundle_argv0(argv0)
        && !opts.headless
        && opts.headless_capture.is_none()
        && !opts.show_help
        && !opts.show_version
    {
        opts.window = true;
    }
    if opts.verify_parity {
        if opts.headless_capture.is_none() {
            return Err("--verify-parity requires --headless-capture".to_owned());
        }
        if opts.renderer == RendererPreference::Raster {
            return Err(
                "--verify-parity requires Metal GPU (cannot combine with --renderer raster/cpu)"
                    .to_owned(),
            );
        }
    }
    Ok(opts)
}

const USAGE: &str = "\
owo-mux — 120Hz Apple Silicon Variant #16 display viewer (service_id = \"mux\")

Usage:
  owo-mux [OPTIONS]

Options:
  --headless                    Connect to owod.sock headlessly with MetalSceneRenderer (CPU fallback) + MuxSlotBridge
  --window                      Launch interactive macOS AppKit OwoMuxView NSWindow host
  --headless-capture [out.png]  Render one offscreen Variant #16 PNG via MetalSceneRenderer (CPU fallback)
  --renderer <mode>             Headless renderer backend: auto (default), metal, raster (or cpu)
  --verify-parity               With --headless-capture, verify Metal GPU vs CPU raster parity (MAD <= 3.0)
  --biome <id>                  Select any biome (slate-dark, graphite, paper-light, nord-clean, ancient-temple, ...)
  --palette <id>                Alias for --biome selecting a minimal biome (slate-dark, graphite, paper-light, nord-clean)
  --popover <auth|biome>        Open top-bar Auth or Biome popover before capture
  --modal <name>                Open modal (palette|helper|picker|sysmon|wire|settings|buddy|ticket)
  --tab <tickets|speak|files>   Select Right Panel tab before capture
  --collapse-right              Collapse the 316px Right Panel before capture
  --socket <path>               Path to owod.sock (defaults to resolved owo-ctl socket)
  --owo-home <path>             Override $OWO_HOME for captures & buddy assets
  --fps-overlay                 Show floating bottom-right FPS/CPU/RAM/GPU HUD overlay (or OWO_SHOW_FPS=1)
  -V, --version                 Print version and protocol metadata
  -h, --help                    Print this help message";

#[cfg(target_os = "macos")]
mod macos_window {
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
    use owo_mux::atlas_cache::{BuddyCatalog, BuddyPose};
    use owo_mux::audio_queue::CoreAudioBackend;
    use owo_mux::drop_stage::{
        cleanup_promise_dir, is_transient_screenshot_path, prepare_promise_dir,
        stage_dropped_paths, stage_image_bytes, stage_promised_file, DropRetentionConfig,
        DEFAULT_MAX_DROP_FILE_BYTES,
    };
    use owo_mux::fps_overlay::{append_fps_overlay_with_usage, FpsHistory, ProcessUsageSampler};
    use owo_mux::frame_pacing::{
        compute_frame_demand, ActivityDemand, FrameAction, FunAmbientState, PresentDriver,
        PresentWakeContext, PtyFdWakeup, WindowOcclusionState, PROMOTION_MAX_HZ, PTY_BURST_HOLD_MS,
        STANDARD_REFRESH_HZ,
    };
    use owo_mux::headless::resolve_owo_home;
    use owo_mux::left_rail::KeybarKeyId;
    use owo_mux::live_data::BinaryWatch;
    use owo_mux::metal_renderer::{
        MetalSceneRenderer, SharedMetalRenderTarget, MAX_METAL_DRAWABLE_COUNT,
        MTL_PIXEL_FORMAT_BGRA8_UNORM,
    };
    use owo_mux::monitor_wire::MuxFrameStats;
    use owo_mux::mux_controller::{HostEffect, MuxController};
    use owo_mux::pty_pool::PtyWorkerPool;
    use owo_mux::render_target::{
        Rect, RenderError, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
    };
    use owo_mux::runtime_bridge::MuxRuntime;
    use owo_mux::shell::{MuxCursorKind, PanelFocus, RefreshRequest, ShellInjectOutcome};
    use owo_mux::text_editor::{
        extract_file_url_paths, format_dropped_payload, resolve_dropped_payload, DroppedPayload,
    };
    use serde_json::Map;

    /// Capture target for `--window` mode sharing the single `Arc<Mutex<MetalSceneRenderer>>`
    /// with [`AppKitWindowSurface`] so `mux.capture` never allocates a second GPU renderer.
    pub(super) type WindowCaptureTarget = SharedMetalRenderTarget;

    /// Reason the live macOS AppKit window event loop exited.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum WindowExit {
        Quit,
        ReloadBinary(PathBuf),
    }

    const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
    const NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;
    const NS_WINDOW_STYLE_TITLED: usize = 1 << 0;
    const NS_WINDOW_STYLE_CLOSABLE: usize = 1 << 1;
    const NS_WINDOW_STYLE_MINIATURIZABLE: usize = 1 << 2;
    const NS_WINDOW_STYLE_RESIZABLE: usize = 1 << 3;
    const NS_WINDOW_STYLE_FULL_SCREEN: usize = 1 << 14;
    const NS_BACKING_STORE_BUFFERED: usize = 2;
    const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;

    const NS_EVENT_MODIFIER_SHIFT: usize = 1 << 17;
    const NS_EVENT_MODIFIER_CONTROL: usize = 1 << 18;
    const NS_EVENT_MODIFIER_OPTION: usize = 1 << 19;
    const NS_EVENT_MODIFIER_COMMAND: usize = 1 << 20;
    /// macOS `NX_DEVICELALTKEYMASK` (`1 << 5`) — Left Option key bit in `NSEvent.modifierFlags`.
    pub(super) const NX_DEVICE_LALT_KEY_MASK: usize = 0x0000_0020;
    /// macOS `NX_DEVICERALTKEYMASK` (`1 << 6`) — Right Option key bit in `NSEvent.modifierFlags`.
    pub(super) const NX_DEVICE_RALT_KEY_MASK: usize = 0x0000_0040;

    const NS_TRACKING_MOUSE_ENTERED_AND_EXITED: usize = 0x01;
    const NS_TRACKING_MOUSE_MOVED: usize = 0x02;
    const NS_TRACKING_CURSOR_UPDATE: usize = 0x04;
    const NS_TRACKING_ACTIVE_ALWAYS: usize = 0x80;
    const NS_TRACKING_IN_VISIBLE_RECT: usize = 0x200;

    const NS_DRAG_OPERATION_NONE: usize = 0;
    const NS_DRAG_OPERATION_COPY: usize = 1;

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
    struct NSRange {
        location: usize,
        length: usize,
    }

    const NS_NOT_FOUND: usize = usize::MAX;
    const RESIZE_DEBOUNCE_MS: u64 = 50;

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
        fn objc_retain(obj: NonNull<c_void>) -> Option<NonNull<c_void>>;
        fn objc_release(obj: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_getProtocol(name: *const c_char) -> Option<NonNull<c_void>>;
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
        fn class_addProtocol(cls: NonNull<c_void>, protocol: NonNull<c_void>) -> i8;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        #[cfg(test)]
        fn class_getMethodImplementation(
            cls: NonNull<c_void>,
            name: NonNull<c_void>,
        ) -> *const c_void;
        fn objc_msgSend();
        #[cfg(target_arch = "x86_64")]
        fn objc_msgSend_stret();
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSRunLoopCommonModes: Option<NonNull<c_void>>;
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {}

    type CvDisplayLinkOutputCallback = unsafe extern "C" fn(
        display_link: *mut c_void,
        in_now: *const c_void,
        in_output_time: *const c_void,
        flags_in: u64,
        flags_out: *mut u64,
        user_info: *mut c_void,
    ) -> i32;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVDisplayLinkCreateWithActiveCGDisplays(display_link_out: *mut *mut c_void) -> i32;
        fn CVDisplayLinkSetOutputCallback(
            display_link: NonNull<c_void>,
            callback: CvDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> i32;
        fn CVDisplayLinkSetCurrentCGDisplay(display_link: NonNull<c_void>, display_id: u32) -> i32;
        fn CVDisplayLinkStart(display_link: NonNull<c_void>) -> i32;
        fn CVDisplayLinkStop(display_link: NonNull<c_void>) -> i32;
        fn CVDisplayLinkIsRunning(display_link: NonNull<c_void>) -> u8;
        fn CVDisplayLinkRelease(display_link: NonNull<c_void>);
    }

    unsafe extern "C" {
        static mut _dispatch_main_q: c_void;
        static _dispatch_source_type_memorypressure: c_void;
        fn dispatch_async_f(
            queue: *mut c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        fn dispatch_source_create(
            source_type: *const c_void,
            handle: usize,
            mask: usize,
            queue: *mut c_void,
        ) -> *mut c_void;
        fn dispatch_source_set_event_handler_f(
            source: *mut c_void,
            handler: unsafe extern "C" fn(*mut c_void),
        );
        fn dispatch_source_get_data(source: *mut c_void) -> usize;
        fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
        fn dispatch_resume(object: *mut c_void);
        fn dispatch_source_cancel(source: *mut c_void);
        fn dispatch_release(object: *mut c_void);
        static _NSConcreteStackBlock: c_void;
        #[cfg(test)]
        fn _Block_copy(block: *const c_void) -> *mut c_void;
        #[cfg(test)]
        fn _Block_release(block: *const c_void);
    }

    const DISPATCH_MEMORYPRESSURE_WARN: usize = 0x02;
    const DISPATCH_MEMORYPRESSURE_CRITICAL: usize = 0x04;

    pub(super) struct MemoryPressureGuard {
        source: NonNull<c_void>,
    }

    impl Drop for MemoryPressureGuard {
        fn drop(&mut self) {
            // SAFETY: Valid `dispatch_source_t` created by `dispatch_source_create`.
            unsafe {
                dispatch_source_cancel(self.source.as_ptr());
                dispatch_release(self.source.as_ptr());
            }
        }
    }

    pub(super) fn register_memory_pressure_source() -> Result<MemoryPressureGuard, RenderError> {
        let mask = DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL;
        // SAFETY: Creates a `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` source on `_dispatch_main_q`.
        let raw = unsafe {
            dispatch_source_create(
                std::ptr::addr_of!(_dispatch_source_type_memorypressure),
                0,
                mask,
                std::ptr::addr_of_mut!(_dispatch_main_q),
            )
        };
        let source = NonNull::new(raw).ok_or_else(|| {
            RenderError::CommandExecution(
                "dispatch_source_create(DISPATCH_SOURCE_TYPE_MEMORYPRESSURE) returned nil".into(),
            )
        })?;
        // SAFETY: Stores `source` as context for `dispatch_source_get_data` and resumes dispatch.
        unsafe {
            dispatch_set_context(source.as_ptr(), source.as_ptr());
            dispatch_source_set_event_handler_f(source.as_ptr(), on_memory_pressure_event);
            dispatch_resume(source.as_ptr());
        }
        Ok(MemoryPressureGuard { source })
    }

    unsafe extern "C" fn on_memory_pressure_event(ctx: *mut c_void) {
        let flags = if ctx.is_null() {
            0
        } else {
            // SAFETY: `ctx` is the live `dispatch_source_t` firing on `_dispatch_main_q`.
            unsafe { dispatch_source_get_data(ctx) }
        };
        if flags & (DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL) == 0 {
            return;
        }
        let _pool = AutoreleasePool::push();
        handle_memory_pressure_on_main_thread();
    }

    fn handle_memory_pressure_on_main_thread() {
        let _ = BuddyCatalog::global().purge_decoded_frames();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(rt) = ui.runtime.lock() {
                        let _ = rt.purge_decoded_buddy_frames();
                        let _ = rt.bridge().purge_atlas();
                    }
                    // Keep purged atlases `Empty` until the next organic frame; the last
                    // presented drawable stays composited by WindowServer without re-faulting.
                    ui.surface.purge_gpu_caches();
                }
            }
        }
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

    /// Queries `-[NSView bounds]` using the architecture-appropriate `objc_msgSend` ABI.
    unsafe fn query_view_bounds(view: NonNull<c_void>, sel_bounds: NonNull<c_void>) -> NSRect {
        #[cfg(target_arch = "x86_64")]
        {
            let mut out = NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: NSSize {
                    width: 0.0,
                    height: 0.0,
                },
            };
            let f: unsafe extern "C" fn(*mut NSRect, NonNull<c_void>, NonNull<c_void>) =
                unsafe { std::mem::transmute(objc_msgSend_stret as *const c_void) };
            unsafe { f(&raw mut out, view, sel_bounds) };
            out
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            unsafe { msg_send!(view, sel_bounds => NSRect) }
        }
    }

    fn add_objc_method(
        cls: NonNull<c_void>,
        sel_name: &CStr,
        imp: *const c_void,
        types: &CStr,
    ) -> Result<(), String> {
        let sel = get_sel(sel_name).map_err(|e| e.to_string())?;
        // SAFETY: Valid un-registered ObjC class pair, selector, function pointer, and type encoding.
        let ok = unsafe { class_addMethod(cls, sel, imp, types.as_ptr()) };
        if ok == 0 {
            return Err(format!(
                "class_addMethod('{}') failed",
                sel_name.to_string_lossy()
            ));
        }
        Ok(())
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

    struct OwnedObjc {
        ptr: NonNull<c_void>,
    }

    // SAFETY: `OwnedObjc` instances stored in `ACTIVE_MUX_UI` (such as one-shot `NSTimer*`) are
    // created, invalidated, and released exclusively on the AppKit main thread under the mutex.
    unsafe impl Send for OwnedObjc {}

    impl OwnedObjc {
        const fn from_owned(ptr: NonNull<c_void>) -> Self {
            Self { ptr }
        }

        fn retain(ptr: NonNull<c_void>) -> Option<Self> {
            // SAFETY: Valid ObjC object pointer; increments retain count by +1.
            unsafe { objc_retain(ptr) }.map(Self::from_owned)
        }

        const fn as_non_null(&self) -> NonNull<c_void> {
            self.ptr
        }
    }

    impl Drop for OwnedObjc {
        fn drop(&mut self) {
            // SAFETY: Releases +1 retained Objective-C object once.
            unsafe { objc_release(self.ptr) };
        }
    }

    fn get_class(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: Valid NUL-terminated C string.
        unsafe { objc_getClass(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C class '{}' not found",
                name.to_string_lossy()
            ))
        })
    }

    fn get_sel(name: &CStr) -> Result<NonNull<c_void>, RenderError> {
        // SAFETY: Valid NUL-terminated C string.
        unsafe { sel_registerName(name.as_ptr()) }.ok_or_else(|| {
            RenderError::MetalUnavailable(format!(
                "Objective-C selector '{}' failed",
                name.to_string_lossy()
            ))
        })
    }

    fn rust_to_nsstring(text: &str) -> Result<NonNull<c_void>, RenderError> {
        let c_text = CString::new(text)
            .map_err(|_| RenderError::CommandExecution("string contains NUL".into()))?;
        let cls = get_class(c"NSString")?;
        let sel = get_sel(c"stringWithUTF8String:")?;
        // SAFETY: Valid NSString class + UTF-8 CString.
        unsafe { msg_send!(cls, sel, (c_text.as_ptr(), *const c_char) => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("NSString init returned nil".into()))
    }

    fn nsstring_to_rust(ns_str: NonNull<c_void>) -> Option<String> {
        let sel_utf8 = get_sel(c"UTF8String").ok()?;
        // SAFETY: `ns_str` is a valid `NSString*`.
        let c_ptr = unsafe { msg_send!(ns_str, sel_utf8 => *const c_char) };
        if c_ptr.is_null() {
            return None;
        }
        // SAFETY: `UTF8String` returns a NUL-terminated UTF-8 string alive for the pool lifetime.
        Some(
            unsafe { CStr::from_ptr(c_ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn read_clipboard_string() -> Option<String> {
        let pb_cls = get_class(c"NSPasteboard").ok()?;
        let sel_gen = get_sel(c"generalPasteboard").ok()?;
        let sel_str = get_sel(c"stringForType:").ok()?;
        let pb_type = rust_to_nsstring("public.utf8-plain-text").ok()?;
        // SAFETY: Standard AppKit pasteboard read on main thread.
        let pb = unsafe { msg_send!(pb_cls, sel_gen => Option<NonNull<c_void>>) }?;
        let ns = unsafe {
            msg_send!(pb, sel_str, (pb_type, NonNull<c_void>) => Option<NonNull<c_void>>)
        }?;
        nsstring_to_rust(ns)
    }

    fn write_clipboard_string(text: &str) -> bool {
        let (Ok(pb_cls), Ok(sel_gen), Ok(sel_clear), Ok(sel_set), Ok(pb_type), Ok(ns_str)) = (
            get_class(c"NSPasteboard"),
            get_sel(c"generalPasteboard"),
            get_sel(c"clearContents"),
            get_sel(c"setString:forType:"),
            rust_to_nsstring("public.utf8-plain-text"),
            rust_to_nsstring(text),
        ) else {
            return false;
        };
        // SAFETY: Standard AppKit general pasteboard write on main thread.
        let Some(pb) = (unsafe { msg_send!(pb_cls, sel_gen => Option<NonNull<c_void>>) }) else {
            return false;
        };
        let _change_count: isize = unsafe { msg_send!(pb, sel_clear => isize) };
        let ok: i8 = unsafe {
            msg_send!(
                pb,
                sel_set,
                (ns_str, NonNull<c_void>),
                (pb_type, NonNull<c_void>) => i8
            )
        };
        ok != 0
    }

    fn query_window_display_max_hz(window: NonNull<c_void>) -> u32 {
        let Ok(sel_screen) = get_sel(c"screen") else {
            return STANDARD_REFRESH_HZ;
        };
        let Ok(sel_max_fps) = get_sel(c"maximumFramesPerSecond") else {
            return STANDARD_REFRESH_HZ;
        };
        let Ok(sel_responds) = get_sel(c"respondsToSelector:") else {
            return STANDARD_REFRESH_HZ;
        };
        // SAFETY: Main-thread query on valid retained `NSWindow*` / `NSScreen*`.
        let screen =
            unsafe { msg_send!(window, sel_screen => Option<NonNull<c_void>>) }.or_else(|| {
                let cls = get_class(c"NSScreen").ok()?;
                let sel_main = get_sel(c"mainScreen").ok()?;
                unsafe { msg_send!(cls, sel_main => Option<NonNull<c_void>>) }
            });
        let Some(scr) = screen else {
            return STANDARD_REFRESH_HZ;
        };
        let responds: i8 =
            unsafe { msg_send!(scr, sel_responds, (sel_max_fps, NonNull<c_void>) => i8) };
        if responds == 0 {
            return STANDARD_REFRESH_HZ;
        }
        let raw_fps: isize = unsafe { msg_send!(scr, sel_max_fps => isize) };
        if raw_fps <= 0 {
            return STANDARD_REFRESH_HZ;
        }
        u32::try_from(raw_fps)
            .unwrap_or(STANDARD_REFRESH_HZ)
            .clamp(STANDARD_REFRESH_HZ, PROMOTION_MAX_HZ)
    }

    fn sync_metal_layer_drawable(
        metal_layer: NonNull<c_void>,
        phys_w: u32,
        phys_h: u32,
        scale: f64,
    ) {
        if let (Ok(sel_scale), Ok(sel_drawable_size)) =
            (get_sel(c"setContentsScale:"), get_sel(c"setDrawableSize:"))
        {
            let size = NSSize {
                width: f64::from(phys_w),
                height: f64::from(phys_h),
            };
            // SAFETY: Main-thread configuration on valid retained `CAMetalLayer*`.
            unsafe {
                msg_send!(metal_layer, sel_scale, (scale, f64) => ());
                msg_send!(metal_layer, sel_drawable_size, (size, NSSize) => ());
            }
        }
    }

    /// Live macOS AppKit `OwoMuxView` Metal surface presenting directly via Apple Silicon
    /// `CAMetalLayer` (`BGRA8Unorm`, zero `SceneRasterTarget` fallback).
    struct AppKitWindowSurface {
        renderer: Arc<Mutex<MetalSceneRenderer>>,
        /// Retained (+1) `CAMetalLayer*` attached to `OwoMuxView` (released in `Drop`).
        metal_layer_ptr: usize,
        drawable_w: u32,
        drawable_h: u32,
        drawable_scale: f64,
        view_ptr: usize,
        window_ptr: usize,
        render_rollup: owo_ctl::metrics::MetricRollup,
        ewma_render_us: f64,
        last_title_update: Instant,
        show_fps_overlay: bool,
        fps_history: FpsHistory,
        process_usage: ProcessUsageSampler,
        last_frame_at: Option<Instant>,
        logical_w: u32,
        logical_h: u32,
        scale: f64,
        presents_with_transaction: bool,
    }

    impl Drop for AppKitWindowSurface {
        fn drop(&mut self) {
            if let Some(layer) = NonNull::new(self.metal_layer_ptr as *mut c_void) {
                // SAFETY: Releases owned +1 `CAMetalLayer*` retained at window setup.
                unsafe { objc_release(layer) };
                self.metal_layer_ptr = 0;
            }
        }
    }

    impl AppKitWindowSurface {
        fn logical_size(&self) -> (u32, u32) {
            (self.logical_w, self.logical_h)
        }

        fn backing_scale(&self) -> f64 {
            self.scale
        }

        fn current_mux_frame_stats(&self, display_hz: u32, target_hz: u32) -> MuxFrameStats {
            let elapsed_ms = self
                .last_frame_at
                .map(|prev| prev.elapsed().as_secs_f32() * 1000.0);
            MuxFrameStats::from_fps_history_with_target(
                &self.fps_history,
                elapsed_ms,
                display_hz,
                Some(target_hz),
            )
        }

        fn query_occlusion(&self) -> WindowOcclusionState {
            let Some(win) = NonNull::new(self.window_ptr as *mut c_void) else {
                return WindowOcclusionState::Visible;
            };
            let Ok(sel_occ) = get_sel(c"occlusionState") else {
                return WindowOcclusionState::Visible;
            };
            // SAFETY: `self.window_ptr` is a valid retained `NSWindow*` on the main thread.
            let bits: usize = unsafe { msg_send!(win, sel_occ => usize) };
            WindowOcclusionState::from_nswindow_occlusion_state(bits)
        }

        /// Queries `NSScreen.screens[0].frame.size.height` (NEVER `[window screen]`) so Cocoa
        /// bottom-left -> Java AWT top-left conversion stays exact across multi-monitor setups.
        fn query_primary_screen_height() -> Option<f64> {
            let cls = get_class(c"NSScreen").ok()?;
            let sel_screens = get_sel(c"screens").ok()?;
            let sel_count = get_sel(c"count").ok()?;
            let sel_obj_at = get_sel(c"objectAtIndex:").ok()?;
            let sel_frame = get_sel(c"frame").ok()?;
            // SAFETY: Standard AppKit main-thread query of `NSScreen.screens[0].frame.size.height`.
            unsafe {
                let screens = msg_send!(cls, sel_screens => Option<NonNull<c_void>>)?;
                let count: usize = msg_send!(screens, sel_count => usize);
                if count == 0 {
                    return None;
                }
                let primary =
                    msg_send!(screens, sel_obj_at, (0usize, usize) => Option<NonNull<c_void>>)?;
                let frame = query_view_bounds(primary, sel_frame);
                (frame.size.height.is_finite() && frame.size.height > 0.0)
                    .then_some(frame.size.height)
            }
        }

        fn query_frontmost_application_pid() -> Option<u32> {
            let ws_cls = get_class(c"NSWorkspace").ok()?;
            let sel_shared = get_sel(c"sharedWorkspace").ok()?;
            let sel_front = get_sel(c"frontmostApplication").ok()?;
            let sel_pid = get_sel(c"processIdentifier").ok()?;
            // SAFETY: Standard AppKit `NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier` (0 TCC).
            unsafe {
                let ws = msg_send!(ws_cls, sel_shared => Option<NonNull<c_void>>)?;
                let front = msg_send!(ws, sel_front => Option<NonNull<c_void>>)?;
                let raw_pid: i32 = msg_send!(front, sel_pid => i32);
                u32::try_from(raw_pid).ok().filter(|&p| p > 0)
            }
        }

        fn query_content_screen_origin(
            view: NonNull<c_void>,
            win: NonNull<c_void>,
        ) -> Option<(f64, f64)> {
            #[cfg(target_arch = "aarch64")]
            if let (Ok(sel_conv_view), Ok(sel_conv_screen)) = (
                get_sel(c"convertRect:toView:"),
                get_sel(c"convertRectToScreen:"),
            ) {
                let zero = NSRect {
                    origin: NSPoint { x: 0.0, y: 0.0 },
                    size: NSSize {
                        width: 0.0,
                        height: 0.0,
                    },
                };
                // SAFETY: Main-thread `NSView`/`NSWindow` origin conversion on `aarch64`.
                let win_rect: NSRect = unsafe {
                    msg_send!(
                        view,
                        sel_conv_view,
                        (zero, NSRect),
                        (None, Option<NonNull<c_void>>) => NSRect
                    )
                };
                let scr_rect: NSRect =
                    unsafe { msg_send!(win, sel_conv_screen, (win_rect, NSRect) => NSRect) };
                if scr_rect.origin.x.is_finite() && scr_rect.origin.y.is_finite() {
                    return Some((scr_rect.origin.x, scr_rect.origin.y));
                }
            }
            let sel_frame = get_sel(c"frame").ok()?;
            // SAFETY: Main-thread `NSWindow.frame` and `NSView.frame` queries.
            let win_frame = unsafe { query_view_bounds(win, sel_frame) };
            let content_frame = unsafe { query_view_bounds(view, sel_frame) };
            let ox = win_frame.origin.x + content_frame.origin.x;
            let oy = win_frame.origin.y + content_frame.origin.y;
            (ox.is_finite() && oy.is_finite()).then_some((ox, oy))
        }

        fn query_stage_telemetry(
            &self,
            app_ptr: usize,
            miniaturizing: bool,
            entering_fullscreen: bool,
        ) -> Option<owo_mux::external_view::WindowStageTelemetry> {
            let view = NonNull::new(self.view_ptr as *mut c_void)?;
            let win = NonNull::new(self.window_ptr as *mut c_void)?;
            let sel_bounds = get_sel(c"bounds").ok()?;
            let primary_h = Self::query_primary_screen_height()?;
            // SAFETY: Main-thread queries on valid retained `NSView*` and `NSWindow*`.
            let view_bounds = unsafe { query_view_bounds(view, sel_bounds) };
            let content_screen_origin = Self::query_content_screen_origin(view, win)?;

            let is_key = get_sel(c"isKeyWindow")
                .ok()
                .map(|sel| unsafe { msg_send!(win, sel => i8) } != 0)
                .unwrap_or(false);
            let is_visible = get_sel(c"isVisible")
                .ok()
                .map(|sel| unsafe { msg_send!(win, sel => i8) } != 0)
                .unwrap_or(true);
            let live_miniaturized = get_sel(c"isMiniaturized")
                .ok()
                .map(|sel| unsafe { msg_send!(win, sel => i8) } != 0)
                .unwrap_or(false);
            let is_miniaturized = miniaturizing || live_miniaturized;
            let live_fullscreen = get_sel(c"styleMask")
                .ok()
                .map(|sel| {
                    let mask: usize = unsafe { msg_send!(win, sel => usize) };
                    (mask & NS_WINDOW_STYLE_FULL_SCREEN) != 0
                })
                .unwrap_or(false);
            let native_fullscreen = entering_fullscreen || live_fullscreen;
            let is_app_hidden = NonNull::new(app_ptr as *mut c_void)
                .and_then(|app| {
                    let sel = get_sel(c"isHidden").ok()?;
                    Some(unsafe { msg_send!(app, sel => i8) } != 0)
                })
                .unwrap_or(false);
            let occluded = self.query_occlusion() == WindowOcclusionState::Occluded;
            let mux_visible = is_visible && !is_miniaturized && !is_app_hidden && !occluded;
            let frontmost_pid = Self::query_frontmost_application_pid();
            let primary_screen_height = primary_h.round().clamp(0.0, f64::from(i32::MAX)) as i32;

            Some(owo_mux::external_view::WindowStageTelemetry {
                stage_rect: owo_mux::external_view::StageRect::default(),
                content_screen_origin: Some(content_screen_origin),
                view_size: Some((self.logical_w, self.logical_h)),
                view_height: view_bounds.size.height,
                mux_visible,
                window_is_key: is_key,
                frontmost_pid,
                native_fullscreen,
                backing_scale: self.scale,
                primary_screen_height,
            })
        }

        fn query_display_max_hz(&self) -> u32 {
            NonNull::new(self.window_ptr as *mut c_void)
                .map_or(STANDARD_REFRESH_HZ, query_window_display_max_hz)
        }

        fn query_display_id(&self) -> Option<u32> {
            let win = NonNull::new(self.window_ptr as *mut c_void)?;
            let sel_screen = get_sel(c"screen").ok()?;
            let sel_desc = get_sel(c"deviceDescription").ok()?;
            let sel_obj_for_key = get_sel(c"objectForKey:").ok()?;
            let sel_u32 = get_sel(c"unsignedIntValue").ok()?;
            let key = rust_to_nsstring("NSScreenNumber").ok()?;
            // SAFETY: Main-thread `NSScreen.deviceDescription["NSScreenNumber"]` query.
            unsafe {
                let screen = msg_send!(win, sel_screen => Option<NonNull<c_void>>)?;
                let desc = msg_send!(screen, sel_desc => Option<NonNull<c_void>>)?;
                let num = msg_send!(
                    desc,
                    sel_obj_for_key,
                    (key, NonNull<c_void>) => Option<NonNull<c_void>>
                )?;
                let id: u32 = msg_send!(num, sel_u32 => u32);
                (id != 0).then_some(id)
            }
        }

        fn set_presents_with_transaction(&mut self, enabled: bool) {
            self.presents_with_transaction = enabled;
            let Some(layer) = NonNull::new(self.metal_layer_ptr as *mut c_void) else {
                return;
            };
            if let (Ok(sel_resp), Ok(sel_set_txn)) = (
                get_sel(c"respondsToSelector:"),
                get_sel(c"setPresentsWithTransaction:"),
            ) {
                // SAFETY: Valid retained `CAMetalLayer*` on main thread.
                unsafe {
                    let ok: i8 = msg_send!(layer, sel_resp, (sel_set_txn, NonNull<c_void>) => i8);
                    if ok != 0 {
                        let flag: i8 = i8::from(enabled);
                        msg_send!(layer, sel_set_txn, (flag, i8) => ());
                    }
                }
            }
        }

        fn sync_bounds_and_scale(&mut self) -> bool {
            let Some(view) = NonNull::new(self.view_ptr as *mut c_void) else {
                return false;
            };
            let Some(win) = NonNull::new(self.window_ptr as *mut c_void) else {
                return false;
            };
            let Ok(sel_bounds) = get_sel(c"bounds") else {
                return false;
            };
            let Ok(sel_scale) = get_sel(c"backingScaleFactor") else {
                return false;
            };
            // SAFETY: Main-thread queries on valid retained `NSView*` and `NSWindow*`.
            let bounds = unsafe { query_view_bounds(view, sel_bounds) };
            let raw_scale: f64 = unsafe { msg_send!(win, sel_scale => f64) };
            let new_w = if bounds.size.width.is_finite() {
                bounds.size.width.round().clamp(320.0, 8192.0) as u32
            } else {
                self.logical_w
            };
            let new_h = if bounds.size.height.is_finite() {
                bounds.size.height.round().clamp(240.0, 8192.0) as u32
            } else {
                self.logical_h
            };
            let new_scale = if raw_scale.is_finite() && raw_scale > 0.0 {
                raw_scale.clamp(1.0, 4.0)
            } else {
                self.scale
            };
            let changed = new_w != self.logical_w
                || new_h != self.logical_h
                || (new_scale - self.scale).abs() > 0.01;
            self.logical_w = new_w;
            self.logical_h = new_h;
            self.scale = new_scale;
            if changed {
                let phys_w = (f64::from(new_w) * new_scale).round().max(1.0) as u32;
                let phys_h = (f64::from(new_h) * new_scale).round().max(1.0) as u32;
                if let Some(layer) = NonNull::new(self.metal_layer_ptr as *mut c_void) {
                    sync_metal_layer_drawable(layer, phys_w, phys_h, new_scale);
                    self.drawable_w = phys_w;
                    self.drawable_h = phys_h;
                    self.drawable_scale = new_scale;
                }
            }
            changed
        }

        fn update_debug_perf_readout(&mut self, render_us: u64) {
            self.render_rollup.record_us(render_us);
            let sample_us = render_us.max(1) as f64;
            if self.ewma_render_us <= 0.0 {
                self.ewma_render_us = sample_us;
            } else {
                self.ewma_render_us = self.ewma_render_us * 0.8 + sample_us * 0.2;
            }
            if !owo_ctl::metrics::DEBUG_METRICS_ENABLED
                || self.last_title_update.elapsed() < Duration::from_millis(400)
            {
                return;
            }
            self.last_title_update = Instant::now();
            let avg_ms = self.ewma_render_us / 1000.0;
            let fps = 1_000_000.0 / self.ewma_render_us.max(1.0);
            owo_ctl::metrics::record_gauge("mux", "frame_render_ms", avg_ms, Map::new());
            owo_ctl::metrics::record_gauge("mux", "frame_fps", fps, Map::new());
            if let Some(win) = NonNull::new(self.window_ptr as *mut c_void) {
                let title_str = format!("OwO Mux [{avg_ms:.1}ms · {fps:.0} FPS]");
                if let (Ok(sel_title), Ok(ns_title)) =
                    (get_sel(c"setTitle:"), rust_to_nsstring(&title_str))
                {
                    // SAFETY: Main-thread window title update on valid retained `NSWindow*`.
                    unsafe { msg_send!(win, sel_title, (ns_title, NonNull<c_void>) => ()) };
                }
            }
        }

        fn mark_gpu_resources_volatile(&mut self) {
            if let Ok(mut renderer) = self.renderer.lock() {
                renderer.mark_resources_volatile();
            }
        }

        fn restore_gpu_resources_non_volatile(&mut self) -> bool {
            self.renderer
                .lock()
                .ok()
                .is_some_and(|mut renderer| renderer.restore_resources_non_volatile())
        }

        fn purge_gpu_caches(&mut self) {
            if let Ok(mut renderer) = self.renderer.lock() {
                renderer.purge_caches();
            }
        }

        /// Presents `scene` directly to the attached `CAMetalLayer`, appending the `--fps-overlay`
        /// in-place on `scene` without cloning the scene graph.
        fn present_scene(&mut self, scene: &mut RenderScene) -> Result<(), RenderError> {
            let present_started = Instant::now();
            if self.show_fps_overlay {
                let gpu_ms = self.renderer.lock().ok().and_then(|g| g.last_gpu_ms());
                let process_usage = self.process_usage.sample_if_due(present_started);
                append_fps_overlay_with_usage(
                    scene,
                    f64::from(scene.logical_width),
                    f64::from(scene.logical_height),
                    &self.fps_history,
                    process_usage,
                    gpu_ms,
                    scene.chrome_style,
                );
            }

            let (phys_w, phys_h) = scene.physical_dimensions()?;
            let Some(metal_layer) = NonNull::new(self.metal_layer_ptr as *mut c_void) else {
                return Err(RenderError::CommandExecution(
                    "CAMetalLayer pointer unexpectedly nil".into(),
                ));
            };
            if phys_w != self.drawable_w
                || phys_h != self.drawable_h
                || (scene.scale - self.drawable_scale).abs() > 0.01
            {
                sync_metal_layer_drawable(metal_layer, phys_w, phys_h, scene.scale);
                self.drawable_w = phys_w;
                self.drawable_h = phys_h;
                self.drawable_scale = scene.scale;
            }
            let presented = {
                let mut renderer = self.renderer.lock().map_err(|_| {
                    RenderError::CommandExecution("shared MetalSceneRenderer lock poisoned".into())
                })?;
                renderer.present_to_metal_layer_with_transaction(
                    metal_layer,
                    scene,
                    self.presents_with_transaction,
                )?
            };

            if presented {
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(present_started);
                let elapsed_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                let frame_dt_ms = self.last_frame_at.map_or(0.0, |prev| {
                    now.saturating_duration_since(prev).as_secs_f32() * 1000.0
                });
                self.last_frame_at = Some(now);
                let render_ms = elapsed.as_secs_f32() * 1000.0;
                self.fps_history.record(render_ms, frame_dt_ms);
                self.update_debug_perf_readout(elapsed_us);
            }
            Ok(())
        }
    }

    static VBLANK_PENDING: AtomicBool = AtomicBool::new(false);
    static PTY_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
    static HOST_WAKE_PENDING: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn on_display_link_output(
        _display_link: *mut c_void,
        _in_now: *const c_void,
        _in_output_time: *const c_void,
        _flags_in: u64,
        _flags_out: *mut u64,
        _user_info: *mut c_void,
    ) -> i32 {
        if !VBLANK_PENDING.swap(true, Ordering::AcqRel) {
            // SAFETY: Enqueues a single coalesced vblank callback on AppKit's main dispatch queue.
            unsafe {
                dispatch_async_f(
                    std::ptr::addr_of_mut!(_dispatch_main_q),
                    std::ptr::null_mut(),
                    on_vblank_main_queue,
                );
            }
        }
        0
    }

    unsafe extern "C" fn on_vblank_main_queue(_ctx: *mut c_void) {
        VBLANK_PENDING.store(false, Ordering::Release);
        run_frame_tick(None);
    }

    unsafe extern "C" fn on_pty_ready_main_queue(_ctx: *mut c_void) {
        PTY_WAKE_PENDING.store(false, Ordering::Release);
        // If CVDisplayLink is already pacing an active burst, let the next vblank tick drain/present
        // rather than re-entering render_window_frame unthrottled.
        let display_link_running = ACTIVE_MUX_UI.get().is_some_and(|slot| {
            slot.lock().ok().is_some_and(|mut guard| {
                guard.as_mut().is_some_and(|ui| {
                    let running = ui
                        .sched
                        .display_link
                        .as_ref()
                        .is_some_and(CvDisplayLink::is_running);
                    if running {
                        ui.sched.dirty = true;
                        ui.sched.last_activity_at = Some(Instant::now());
                    }
                    running
                })
            })
        });
        if !display_link_running {
            run_frame_tick(None);
        }
    }

    unsafe extern "C" fn on_host_wake_main_queue(_ctx: *mut c_void) {
        HOST_WAKE_PENDING.store(false, Ordering::Release);
        let needs_tick = ACTIVE_MUX_UI.get().is_some_and(|slot| {
            slot.lock().ok().is_some_and(|mut guard| {
                guard.as_mut().is_some_and(|ui| {
                    ui.sched.dirty = true;
                    if let Ok(rt) = ui.runtime.lock() {
                        ui.sched.sync_pty_fds(&rt, false);
                    }
                    ui.sched
                        .display_link
                        .as_ref()
                        .is_none_or(|dl| !dl.is_running())
                })
            })
        });
        if needs_tick {
            run_frame_tick(None);
        }
    }

    pub(super) fn schedule_pty_ready_on_main_queue() {
        if !PTY_WAKE_PENDING.swap(true, Ordering::AcqRel) {
            // SAFETY: Enqueues a single coalesced PTY wakeup onto AppKit's main dispatch queue.
            unsafe {
                dispatch_async_f(
                    std::ptr::addr_of_mut!(_dispatch_main_q),
                    std::ptr::null_mut(),
                    on_pty_ready_main_queue,
                );
            }
        }
    }

    pub(super) fn schedule_host_wake_on_main_queue() {
        if !HOST_WAKE_PENDING.swap(true, Ordering::AcqRel) {
            // SAFETY: Enqueues a single coalesced owod/caffeine wake onto AppKit's main dispatch queue.
            unsafe {
                dispatch_async_f(
                    std::ptr::addr_of_mut!(_dispatch_main_q),
                    std::ptr::null_mut(),
                    on_host_wake_main_queue,
                );
            }
        }
    }

    struct CvDisplayLink {
        raw: NonNull<c_void>,
    }

    // SAFETY: `CVDisplayLinkRef` is created/started/stopped/released via CoreVideo's thread-safe C API.
    unsafe impl Send for CvDisplayLink {}

    impl CvDisplayLink {
        fn new(display_id: Option<u32>) -> Option<Self> {
            let mut raw_ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: Out-pointer receives retained `CVDisplayLinkRef` when return code is `0`.
            let rc = unsafe { CVDisplayLinkCreateWithActiveCGDisplays(&mut raw_ptr) };
            if rc != 0 {
                return None;
            }
            let raw = NonNull::new(raw_ptr)?;
            // SAFETY: Registers pure static callback function with null user_info.
            let cb_rc = unsafe {
                CVDisplayLinkSetOutputCallback(raw, on_display_link_output, std::ptr::null_mut())
            };
            if cb_rc != 0 {
                // SAFETY: Release owned `CVDisplayLinkRef` on setup failure.
                unsafe { CVDisplayLinkRelease(raw) };
                return None;
            }
            let link = Self { raw };
            if let Some(id) = display_id {
                link.set_display(id);
            }
            Some(link)
        }

        fn set_display(&self, display_id: u32) {
            // SAFETY: Updates display link target display on valid `CVDisplayLinkRef`.
            let _ = unsafe { CVDisplayLinkSetCurrentCGDisplay(self.raw, display_id) };
        }

        fn is_running(&self) -> bool {
            // SAFETY: Thread-safe CoreVideo query on valid `CVDisplayLinkRef`.
            unsafe { CVDisplayLinkIsRunning(self.raw) != 0 }
        }

        fn start(&self) -> bool {
            if self.is_running() {
                return true;
            }
            // SAFETY: Starts demand-driven vblank callbacks on valid `CVDisplayLinkRef`.
            unsafe { CVDisplayLinkStart(self.raw) == 0 }
        }

        fn stop(&self) {
            if self.is_running() {
                // SAFETY: Stops CoreVideo thread callbacks when idle or occluded (`0.0%` CPU).
                let _ = unsafe { CVDisplayLinkStop(self.raw) };
            }
        }
    }

    impl Drop for CvDisplayLink {
        fn drop(&mut self) {
            self.stop();
            // SAFETY: Releases owned `CVDisplayLinkRef` after stopping callbacks.
            unsafe { CVDisplayLinkRelease(self.raw) };
        }
    }

    #[derive(Default)]
    pub(super) struct ImeCompositionState {
        pub(super) marked_text: String,
        pub(super) handled_keydown: bool,
        pub(super) is_repeat: bool,
    }

    impl ImeCompositionState {
        /// Clears active IME preedit, returning whether non-empty text was cleared.
        pub(super) fn clear_marked(&mut self) -> bool {
            let had_marked = !self.marked_text.is_empty();
            self.marked_text.clear();
            self.handled_keydown = true;
            had_marked
        }
    }

    struct FrameSchedule {
        target_ptr: usize,
        timer: Option<OwnedObjc>,
        timer_fire_at: Option<Instant>,
        display_link: Option<CvDisplayLink>,
        pty_pool: Option<Arc<PtyWorkerPool>>,
        pty_wakeup: Option<PtyFdWakeup>,
        started_at: Instant,
        last_activity_at: Option<Instant>,
        dirty: bool,
        live_resizing: bool,
        pending_resize: Option<(u16, u16, Instant)>,
    }

    impl FrameSchedule {
        fn now_ns(&self) -> u64 {
            u64::try_from(self.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX)
        }

        fn is_pty_burst_active(&self, now: Instant) -> bool {
            self.last_activity_at.is_some_and(|at| {
                now.saturating_duration_since(at) < Duration::from_millis(PTY_BURST_HOLD_MS)
            })
        }

        fn pending_resize_remaining_ms(&self, now: Instant) -> Option<u64> {
            let (_, _, at) = self.pending_resize?;
            let elapsed_ms = u64::try_from(now.saturating_duration_since(at).as_millis())
                .unwrap_or(RESIZE_DEBOUNCE_MS);
            Some(RESIZE_DEBOUNCE_MS.saturating_sub(elapsed_ms))
        }

        fn pty_fd_wakeup_armed(&self) -> bool {
            if let Some(ref pool) = self.pty_pool {
                return pool.has_attached_sessions();
            }
            self.pty_wakeup
                .as_ref()
                .is_some_and(PtyFdWakeup::is_watching_any)
        }

        fn sync_pty_fds(
            &self,
            rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
            rearm: bool,
        ) {
            if self.pty_pool.is_some() {
                // `PtyWorkerPool` shards monitor their own PTY FDs via persistent `FdPoller`
                // and invoke `schedule_pty_ready_on_main_queue` strictly for the active tab (#463).
                return;
            }
            if let Some(ref wakeup) = self.pty_wakeup {
                let fds = rt.attached_pty_fds();
                wakeup.sync_fds(&fds, rt.pty_attachment_epoch());
                if rearm {
                    wakeup.rearm();
                }
            }
        }

        fn stop_display_link(&self) {
            if let Some(ref dl) = self.display_link {
                dl.stop();
            }
        }

        fn cancel_timer(&mut self) {
            if let Some(t) = self.timer.take() {
                if let Ok(sel_inv) = get_sel(c"invalidate") {
                    // SAFETY: Breaks timer retain cycle before releasing our owned reference.
                    unsafe { msg_send!(t.as_non_null(), sel_inv => ()) };
                }
            }
            self.timer_fire_at = None;
        }

        fn park_for_occlusion(&mut self) {
            self.stop_display_link();
            self.cancel_timer();
            if let Some(ref pool) = self.pty_pool {
                pool.set_paused(true);
            }
            if let Some(ref wakeup) = self.pty_wakeup {
                wakeup.set_paused(true);
            }
        }

        fn resume_from_occlusion(&mut self) {
            if let Some(ref pool) = self.pty_pool {
                pool.set_paused(false);
            }
            if let Some(ref wakeup) = self.pty_wakeup {
                wakeup.set_paused(false);
            }
        }

        fn apply_present_driver(&mut self, driver: PresentDriver, force_replace_timer: bool) {
            match driver {
                PresentDriver::Parked => {
                    self.stop_display_link();
                    self.cancel_timer();
                }
                PresentDriver::DisplayLink => {
                    if let Some(ref dl) = self.display_link {
                        if dl.start() {
                            self.cancel_timer();
                            return;
                        }
                    }
                    // Fallback if CVDisplayLink is unavailable on a headless display environment.
                    self.schedule_one_shot(Duration::ZERO, force_replace_timer);
                }
                PresentDriver::OneShotTimer(delay) => {
                    self.stop_display_link();
                    self.schedule_one_shot(delay, force_replace_timer);
                }
            }
        }

        /// Schedules a demand-driven non-repeating one-shot `NSTimer` on `NSRunLoopCommonModes`.
        ///
        /// When `force_replace` is `false` (event-handler wakeups), keeps an already-armed timer
        /// if it will fire at or before the newly requested deadline, coalescing bursts cleanly.
        fn schedule_one_shot(&mut self, dur: Duration, force_replace: bool) {
            let now = Instant::now();
            let desired_fire_at = now + dur;
            if !force_replace {
                if let (Some(_), Some(existing_fire)) = (&self.timer, self.timer_fire_at) {
                    if existing_fire <= desired_fire_at + Duration::from_millis(1) {
                        return;
                    }
                }
            }
            self.cancel_timer();
            let Some(target) = NonNull::new(self.target_ptr as *mut c_void) else {
                return;
            };
            let (Ok(timer_cls), Ok(sel_timer), Ok(sel_tick)) = (
                get_class(c"NSTimer"),
                get_sel(c"scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:"),
                get_sel(c"onFrameTimer:"),
            ) else {
                return;
            };
            let interval_secs = dur.as_secs_f64().max(0.0);
            // SAFETY: Creates a non-repeating one-shot timer on the main run loop.
            let Some(raw_timer) = (unsafe {
                msg_send!(
                    timer_cls,
                    sel_timer,
                    (interval_secs, f64),
                    (target, NonNull<c_void>),
                    (sel_tick, NonNull<c_void>),
                    (None, Option<NonNull<c_void>>),
                    (0i8, i8) => Option<NonNull<c_void>>
                )
            }) else {
                return;
            };
            if let (Ok(rl_cls), Ok(sel_main_rl), Ok(sel_add_timer)) = (
                get_class(c"NSRunLoop"),
                get_sel(c"mainRunLoop"),
                get_sel(c"addTimer:forMode:"),
            ) {
                // SAFETY: Adds one-shot timer to `NSRunLoopCommonModes` so live resize/drag stays smooth.
                unsafe {
                    if let (Some(main_rl), Some(common_modes)) = (
                        msg_send!(rl_cls, sel_main_rl => Option<NonNull<c_void>>),
                        NSRunLoopCommonModes,
                    ) {
                        msg_send!(
                            main_rl,
                            sel_add_timer,
                            (raw_timer, NonNull<c_void>),
                            (common_modes, NonNull<c_void>) => ()
                        );
                    }
                }
            }
            self.timer = OwnedObjc::retain(raw_timer);
            self.timer_fire_at = Some(desired_fire_at);
        }

        fn wake_for_dirty(
            &mut self,
            rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
            record_activity: bool,
        ) {
            self.dirty = true;
            let now = Instant::now();
            if record_activity {
                self.last_activity_at = Some(now);
            }
            self.sync_pty_fds(rt, false);
            let driver = rt.pacer().select_present_driver(
                self.now_ns(),
                ActivityDemand::DiscreteDirty,
                PresentWakeContext {
                    pty_burst_active: self.is_pty_burst_active(now),
                    pending_resize_ms: self.pending_resize_remaining_ms(now),
                    has_pending_chords: rt.has_pending_chords(),
                    live_resizing: self.live_resizing,
                    pty_fd_wakeup_armed: self.pty_fd_wakeup_armed(),
                },
            );
            self.apply_present_driver(driver, false);
        }

        /// Records attached-PTY keyboard activity without forcing a pre-echo `dirty = true`
        /// repaint so `PtyFdWakeup` presents the real PTY echo on the next frame without burning
        /// a stale vblank (`#396`). Starts the poll driver if `PtyFdWakeup` is unarmed or
        /// `WouldBlock` left outbound bytes queued (`EVFILT_READ`-only kqueue cannot wake on write).
        fn record_pty_input_activity(
            &mut self,
            rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
        ) {
            let now = Instant::now();
            self.last_activity_at = Some(now);
            let dl_running = self
                .display_link
                .as_ref()
                .is_some_and(CvDisplayLink::is_running);
            self.sync_pty_fds(rt, !dl_running);
            let pending_outbound = if self.pty_pool.is_some() {
                // Shards arm on-demand `EVFILT_WRITE` directly; main thread never needs a poll driver.
                0
            } else {
                rt.terminal_pending_outbound_len()
            };
            if needs_pty_poll_driver(self.pty_fd_wakeup_armed(), pending_outbound) {
                let driver = rt.pacer().select_present_driver(
                    self.now_ns(),
                    ActivityDemand::Idle,
                    PresentWakeContext {
                        pty_burst_active: self.is_pty_burst_active(now),
                        pending_resize_ms: self.pending_resize_remaining_ms(now),
                        has_pending_chords: rt.has_pending_chords(),
                        live_resizing: self.live_resizing,
                        pty_fd_wakeup_armed: self.pty_fd_wakeup_armed() && pending_outbound == 0,
                    },
                );
                self.apply_present_driver(driver, false);
            }
        }
    }

    impl Drop for FrameSchedule {
        fn drop(&mut self) {
            self.cancel_timer();
        }
    }

    struct ActiveWindowUi {
        runtime: Arc<Mutex<MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>>>,
        surface: AppKitWindowSurface,
        app_ptr: usize,
        display_hz: u32,
        shutdown: Arc<AtomicBool>,
        sched: FrameSchedule,
        binary_watch: BinaryWatch,
        reload_target: Option<PathBuf>,
        last_cursor_kind: MuxCursorKind,
        owo_home: Option<PathBuf>,
        miniaturizing: bool,
        entering_fullscreen: bool,
    }

    /// Activates a docked external app process via `NSRunningApplication.activateWithOptions:`
    /// without requiring macOS Accessibility or Screen Recording TCC permissions.
    fn activate_external_app_pid(pid: u32) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        if pid_i32 <= 0 {
            return false;
        }
        let (Ok(cls), Ok(sel_by_pid), Ok(sel_activate)) = (
            get_class(c"NSRunningApplication"),
            get_sel(c"runningApplicationWithProcessIdentifier:"),
            get_sel(c"activateWithOptions:"),
        ) else {
            return false;
        };
        // SAFETY: Standard AppKit main-thread lookup & activation (0 TCC).
        unsafe {
            let Some(app) = msg_send!(cls, sel_by_pid, (pid_i32, i32) => Option<NonNull<c_void>>)
            else {
                return false;
            };
            let ok: i8 = msg_send!(
                app,
                sel_activate,
                (NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS, usize) => i8
            );
            ok != 0
        }
    }

    fn sync_window_stage_telemetry(ui: &mut ActiveWindowUi) {
        if let Some(telemetry) =
            ui.surface
                .query_stage_telemetry(ui.app_ptr, ui.miniaturizing, ui.entering_fullscreen)
        {
            if let Ok(mut rt) = ui.runtime.lock() {
                rt.update_window_stage_telemetry(telemetry);
            }
        }
    }

    static ACTIVE_MUX_UI: OnceLock<Mutex<Option<ActiveWindowUi>>> = OnceLock::new();
    static IME_STATE: OnceLock<Mutex<ImeCompositionState>> = OnceLock::new();
    static MUX_TARGET_CLS: OnceLock<Result<usize, String>> = OnceLock::new();
    static MUX_VIEW_CLS: OnceLock<Result<usize, String>> = OnceLock::new();

    fn resolve_fun_ambient_state(
        rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
        now_ms: u64,
    ) -> FunAmbientState {
        if !rt.habitat_active() || rt.reduce_motion() {
            return FunAmbientState::Inactive;
        }
        if let Some(roam_state) = rt.screensaver_roam_pacing(now_ms) {
            return roam_state;
        }
        if rt.habitat_is_moving() {
            return FunAmbientState::Active;
        }
        let (pose, _) = rt.habitat_buddy_pose_and_col(now_ms);
        if pose == BuddyPose::Snoozing {
            FunAmbientState::Snoozing
        } else {
            FunAmbientState::Active
        }
    }

    fn stop_runloop(app: NonNull<c_void>) {
        if let Ok(sel_stop) = get_sel(c"stop:") {
            // SAFETY: Requests `[NSApp run]` exit.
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
            // SAFETY: Wakes run loop immediately.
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

    fn request_window_shutdown() {
        let mut stop_app: Option<NonNull<c_void>> = None;
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.shutdown.store(true, Ordering::Release);
                    ui.sched.park_for_occlusion();
                    stop_app = NonNull::new(ui.app_ptr as *mut c_void);
                }
            }
        }
        if let Some(app) = stop_app {
            stop_runloop(app);
        }
    }

    fn apply_refresh_request(
        binary_watch: &BinaryWatch,
        reload_target: &mut Option<PathBuf>,
        dirty: &mut bool,
        rt: &mut MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
        logical_w: u32,
        logical_h: u32,
        req: RefreshRequest,
    ) -> bool {
        let target = match req {
            RefreshRequest::ForceBinaryReload => binary_watch.force_reload_target(),
            RefreshRequest::LiveRefresh => binary_watch.updated_binary_path(),
        };
        if let Some(path) = target {
            *reload_target = Some(path);
            return true;
        }
        if req == RefreshRequest::ForceBinaryReload {
            eprintln!("owo-mux hot-reload skipped: no executable binary found on disk");
            return false;
        }
        if req == RefreshRequest::LiveRefresh {
            let (cols, rows) = rt.terminal_grid_for_current_state(logical_w, logical_h);
            let cur_cols = rt.terminal_cols();
            let cur_rows = rt.terminal_rows();
            if cols != cur_cols || rows != cur_rows {
                if let Err(err) = rt.resize_active_terminal(cols, rows) {
                    eprintln!("owo-mux refresh resize warning: {err}");
                }
            }
            *dirty = true;
        }
        false
    }

    fn dispatch_ui_events(events: Vec<InjectEvent>) {
        dispatch_window_input(events, false);
    }

    fn dispatch_window_scroll(x: f64, y: f64, dx: f64, dy: f64) {
        let Some(slot) = ACTIVE_MUX_UI.get() else {
            return;
        };
        if let Ok(mut guard) = slot.lock() {
            if let Some(ref mut ui) = *guard {
                let (w, h) = ui.surface.logical_size();
                if let Ok(mut rt) = ui.runtime.lock() {
                    if let Err(err) =
                        MuxController::apply_window_scroll(&mut rt, x, y, dx, dy, w, h)
                    {
                        eprintln!("owo-mux scrollWheel warning: {err}");
                    } else {
                        ui.sched.wake_for_dirty(&rt, true);
                    }
                }
            }
        }
    }

    /// Resolves whether macOS `NSEvent.modifierFlags` Option bits should act as terminal Alt/Meta
    /// given user preferences for Left (`NX_DEVICELALTKEYMASK`) and Right (`NX_DEVICERALTKEYMASK`).
    pub(super) const fn option_flags_act_as_alt(
        flags: usize,
        left_as_alt: bool,
        right_as_alt: bool,
    ) -> bool {
        if (flags & NS_EVENT_MODIFIER_OPTION) == 0 {
            return false;
        }
        let has_left = (flags & NX_DEVICE_LALT_KEY_MASK) != 0;
        let has_right = (flags & NX_DEVICE_RALT_KEY_MASK) != 0;
        if has_left && !has_right {
            left_as_alt
        } else if has_right && !has_left {
            right_as_alt
        } else {
            left_as_alt || right_as_alt
        }
    }

    /// Converts a top-left logical view [`Rect`] into bottom-left AppKit `NSView` coordinates.
    fn logical_rect_to_appkit_view_rect(rect: Rect, view_height: f64) -> NSRect {
        let width = if rect.width.is_finite() {
            rect.width.max(1.0)
        } else {
            8.0
        };
        let height = if rect.height.is_finite() {
            rect.height.max(1.0)
        } else {
            21.0
        };
        let x = if rect.x.is_finite() { rect.x } else { 0.0 };
        let y = if rect.y.is_finite() && view_height.is_finite() {
            (view_height - (rect.y + height)).max(0.0)
        } else {
            0.0
        };
        NSRect {
            origin: NSPoint { x, y },
            size: NSSize { width, height },
        }
    }

    /// Converts a top-left logical cursor [`Rect`] into bottom-left AppKit screen coordinates
    /// `(x, y, width, height)` given view height and the content view's screen origin.
    pub(super) fn logical_cursor_rect_to_screen_rect(
        rect: Rect,
        view_height: f64,
        content_screen_origin: (f64, f64),
    ) -> (f64, f64, f64, f64) {
        let view_rect = logical_rect_to_appkit_view_rect(rect, view_height);
        (
            content_screen_origin.0 + view_rect.origin.x,
            content_screen_origin.1 + view_rect.origin.y,
            view_rect.size.width,
            view_rect.size.height,
        )
    }

    /// Scales macOS `scrollingDeltaX`/`scrollingDeltaY` consistently for trackpad (`precise`) vs
    /// stepped mouse wheel without dropping smooth fractional trackpad deltas (`#348`/`#350`).
    pub(super) fn scale_scroll_deltas(
        raw_dx: f64,
        raw_dy: f64,
        precise: bool,
    ) -> Option<(f64, f64)> {
        let scale = if precise { 1.0 / 12.0 } else { 3.0 };
        let dx = if raw_dx.is_finite() {
            raw_dx * scale
        } else {
            0.0
        };
        let dy = if raw_dy.is_finite() {
            raw_dy * scale
        } else {
            0.0
        };
        if dx == 0.0 && dy == 0.0 {
            None
        } else {
            Some((dx, dy))
        }
    }

    fn apply_ns_cursor(kind: MuxCursorKind) {
        let sel_name = match kind {
            MuxCursorKind::Arrow => c"arrowCursor",
            MuxCursorKind::IBeam => c"IBeamCursor",
            MuxCursorKind::PointingHand => c"pointingHandCursor",
        };
        if let (Ok(cls), Ok(sel_kind), Ok(sel_set)) =
            (get_class(c"NSCursor"), get_sel(sel_name), get_sel(c"set"))
        {
            // SAFETY: Main-thread AppKit `NSCursor` update.
            unsafe {
                if let Some(cursor) = msg_send!(cls, sel_kind => Option<NonNull<c_void>>) {
                    msg_send!(cursor, sel_set => ());
                }
            }
        }
    }

    fn set_ui_cursor_kind(ui: &mut ActiveWindowUi, kind: MuxCursorKind, force: bool) {
        if force || ui.last_cursor_kind != kind {
            ui.last_cursor_kind = kind;
            apply_ns_cursor(kind);
        }
    }

    fn event_is_repeat(ev: NonNull<c_void>) -> bool {
        get_sel(c"isARepeat")
            .ok()
            // SAFETY: Valid `NSEvent*` supplied by AppKit on main thread.
            .is_some_and(|sel_rep| unsafe { msg_send!(ev, sel_rep => i8) } != 0)
    }

    #[derive(Debug, Clone, Copy, Default)]
    struct KeyDownContext {
        opt_acts_as_alt: bool,
        pty_focused: bool,
    }

    fn sync_modifiers_and_query_key_context(flags: usize) -> KeyDownContext {
        let cmd_down = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
        let shift_down = (flags & NS_EVENT_MODIFIER_SHIFT) != 0;
        let alt_down = (flags & NS_EVENT_MODIFIER_OPTION) != 0;
        let ctrl_down = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;
        ACTIVE_MUX_UI
            .get()
            .and_then(|slot| slot.lock().ok())
            .and_then(|guard| {
                let ui = guard.as_ref()?;
                let mut rt = ui.runtime.lock().ok()?;
                rt.set_cmd_held(cmd_down);
                rt.set_shift_held(shift_down);
                rt.set_alt_held(alt_down);
                rt.set_ctrl_held(ctrl_down);
                let opt_acts_as_alt = option_flags_act_as_alt(
                    flags,
                    rt.left_option_as_alt(),
                    rt.right_option_as_alt(),
                );
                let pty_focused = rt.terminal_is_attached() && rt.terminal_viewport_focused();
                Some(KeyDownContext {
                    opt_acts_as_alt,
                    pty_focused,
                })
            })
            .unwrap_or_default()
    }

    pub(super) const fn needs_pty_poll_driver(
        pty_fd_wakeup_armed: bool,
        pending_outbound_len: usize,
    ) -> bool {
        !pty_fd_wakeup_armed || pending_outbound_len > 0
    }

    /// Lightweight O(1) snapshot of local shell/terminal UI state captured before and after
    /// `inject_window_input` to distinguish pure attached-PTY keystream writes from local visual changes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct LocalUiInputSnapshot {
        pub(super) attached: bool,
        pub(super) scroll_offset: usize,
        pub(super) overlay_fp: u64,
        pub(super) focused_panel: Option<PanelFocus>,
        pub(super) cursor_blink_visible: bool,
        pub(super) hold_delete_active: bool,
        pub(super) pressed_keycap: Option<KeybarKeyId>,
        pub(super) right_panel_open: bool,
        pub(super) term_generation: u64,
        pub(super) has_pending_chords: bool,
        pub(super) display_awake_active: bool,
        pub(super) screensaver_phase: owo_mux::screensaver::ScreensaverPhase,
    }

    impl LocalUiInputSnapshot {
        fn capture(rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>) -> Self {
            let now_ms = rt.now_ms();
            Self {
                attached: rt.terminal_is_attached(),
                scroll_offset: rt.terminal_scroll_offset(),
                overlay_fp: rt.terminal_overlay_fingerprint(),
                focused_panel: rt.focused_panel(),
                cursor_blink_visible: rt.is_terminal_cursor_blink_visible(now_ms),
                hold_delete_active: rt.hold_delete_active(),
                pressed_keycap: rt.pressed_keycap(),
                right_panel_open: rt.right_panel_open(),
                term_generation: rt.terminal_generation(),
                has_pending_chords: rt.has_pending_chords(),
                display_awake_active: rt.display_awake_active(),
                screensaver_phase: rt.screensaver().phase(),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum InputWakeAction {
        MarkDirty,
        RecordPtyActivityOnly,
        NoOp,
    }

    fn is_pure_pty_key_action(action: &str) -> bool {
        action == "text:pty_stream"
            || action.ends_with("->pty")
            || action.ends_with("->pty_kill_line")
    }

    pub(super) fn classify_input_wake_action(
        events: &[InjectEvent],
        outcome: &ShellInjectOutcome,
        before: LocalUiInputSnapshot,
        after: LocalUiInputSnapshot,
        kitty_report_event_types: bool,
    ) -> InputWakeAction {
        if before != after || !after.attached || outcome.dispatched.is_empty() {
            return InputWakeAction::MarkDirty;
        }
        if events
            .iter()
            .all(|e| matches!(e, InjectEvent::KeyUp { .. }))
            && outcome
                .dispatched
                .iter()
                .all(|d| d.action.starts_with("key_up:"))
        {
            let has_cmd = events.iter().any(|e| {
                matches!(
                    e,
                    InjectEvent::KeyUp { modifiers, .. }
                        if modifiers.iter().any(|m| m.eq_ignore_ascii_case("cmd"))
                )
            });
            return if kitty_report_event_types && !has_cmd {
                InputWakeAction::RecordPtyActivityOnly
            } else {
                InputWakeAction::NoOp
            };
        }
        let all_key_down_or_text = events.iter().all(|e| {
            matches!(
                e,
                InjectEvent::Text { .. } | InjectEvent::KeyTap { .. } | InjectEvent::KeyDown { .. }
            )
        });
        if all_key_down_or_text
            && outcome
                .dispatched
                .iter()
                .all(|d| is_pure_pty_key_action(&d.action) || d.action == "key_down:escape")
            && outcome
                .dispatched
                .iter()
                .any(|d| is_pure_pty_key_action(&d.action))
        {
            return InputWakeAction::RecordPtyActivityOnly;
        }
        InputWakeAction::MarkDirty
    }

    fn sync_ime_preedit_to_runtime(preedit: Option<String>) {
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        if rt.ime_preedit() != preedit.as_deref() {
                            rt.set_ime_preedit(preedit);
                            ui.sched.wake_for_dirty(&rt, true);
                        }
                    }
                }
            }
        }
    }

    fn disable_press_and_hold_defaults() {
        if let (
            Ok(ud_cls),
            Ok(dict_cls),
            Ok(num_cls),
            Ok(sel_std),
            Ok(sel_bool),
            Ok(sel_dict),
            Ok(sel_reg),
            Ok(key),
        ) = (
            get_class(c"NSUserDefaults"),
            get_class(c"NSDictionary"),
            get_class(c"NSNumber"),
            get_sel(c"standardUserDefaults"),
            get_sel(c"numberWithBool:"),
            get_sel(c"dictionaryWithObject:forKey:"),
            get_sel(c"registerDefaults:"),
            rust_to_nsstring("ApplePressAndHoldEnabled"),
        ) {
            // SAFETY: Registers process-local in-memory default `ApplePressAndHoldEnabled = NO`
            // so held keys repeat cleanly in vim/terminal without mutating user defaults on disk.
            unsafe {
                if let (Some(ud), Some(no_val)) = (
                    msg_send!(ud_cls, sel_std => Option<NonNull<c_void>>),
                    msg_send!(num_cls, sel_bool, (0i8, i8) => Option<NonNull<c_void>>),
                ) {
                    if let Some(dict) = msg_send!(
                        dict_cls,
                        sel_dict,
                        (no_val, NonNull<c_void>),
                        (key, NonNull<c_void>) => Option<NonNull<c_void>>
                    ) {
                        msg_send!(ud, sel_reg, (dict, NonNull<c_void>) => ());
                    }
                }
            }
        }
    }

    fn dispatch_window_input(events: Vec<InjectEvent>, auto_repeat: bool) {
        if events.is_empty() {
            return;
        }
        let Some(slot) = ACTIVE_MUX_UI.get() else {
            return;
        };
        let mut reload_triggered = false;
        let mut external_activate_pid: Option<u32> = None;
        if let Ok(mut guard) = slot.lock() {
            if let Some(ref mut ui) = *guard {
                let (w, h) = ui.surface.logical_size();
                let batch = InjectBatchParams {
                    surface: Some("mux".into()),
                    events,
                    extra: Map::new(),
                };
                if let Ok(mut rt) = ui.runtime.lock() {
                    let before = LocalUiInputSnapshot::capture(&rt);
                    let was_dirty = ui.sched.dirty;
                    let release = batch
                        .events
                        .iter()
                        .any(|e| matches!(e, InjectEvent::PointerUp { .. }));
                    let result =
                        MuxController::apply_window_input(&mut rt, &batch, w, h, auto_repeat);
                    if let Err(err) = &result {
                        eprintln!("owo-mux ui input dispatch warning: {err}");
                    }
                    for effect in rt.collect_host_effects().host {
                        match effect {
                            HostEffect::ClipboardCopy { text } => {
                                let _ = write_clipboard_string(&text);
                            }
                            HostEffect::ActivateExternalApp { pid } => {
                                external_activate_pid = Some(pid);
                            }
                            HostEffect::HyperlinkOpen {
                                url,
                                row,
                                column,
                                session,
                            } if release => {
                                if let Some(request) =
                                    rt.link_request_for_open(row, column, session, url)
                                {
                                    if let Err(err) = std::thread::Builder::new()
                                        .name("mux-link".into())
                                        .spawn(move || {
                                            if let Err(err) = request() {
                                                eprintln!("owo-mux link unavailable: {err}")
                                            }
                                        })
                                    {
                                        eprintln!("owo-mux link worker unavailable: {err}")
                                    }
                                }
                            }
                            HostEffect::ReloadBinary => {
                                reload_triggered = apply_refresh_request(
                                    &ui.binary_watch,
                                    &mut ui.reload_target,
                                    &mut ui.sched.dirty,
                                    &mut rt,
                                    w,
                                    h,
                                    RefreshRequest::ForceBinaryReload,
                                );
                            }
                            HostEffect::LiveRefresh => {
                                reload_triggered = apply_refresh_request(
                                    &ui.binary_watch,
                                    &mut ui.reload_target,
                                    &mut ui.sched.dirty,
                                    &mut rt,
                                    w,
                                    h,
                                    RefreshRequest::LiveRefresh,
                                );
                            }
                            HostEffect::HyperlinkOpen { .. }
                            | HostEffect::TerminalGridResize { .. }
                            | HostEffect::Shutdown
                            | HostEffect::AudioCue { .. }
                            | HostEffect::Caffeine { .. }
                            | HostEffect::PresentScene => {}
                        }
                    }
                    if rt.right_panel_open() != before.right_panel_open {
                        let (cols, rows) = rt.terminal_grid_for_current_state(w, h);
                        if let Err(err) = rt.resize_active_terminal(cols, rows) {
                            eprintln!("owo-mux panel-toggle resize warning: {err}");
                        }
                    }
                    if !reload_triggered {
                        let after = LocalUiInputSnapshot::capture(&rt);
                        let wake_action = if !was_dirty && ui.sched.dirty {
                            InputWakeAction::MarkDirty
                        } else {
                            match &result {
                                Ok(outcome) => {
                                    let kitty_report_events = rt.terminal_is_attached()
                                        && rt.terminal_viewport_focused()
                                        && rt.terminal_report_event_types();
                                    classify_input_wake_action(
                                        &batch.events,
                                        outcome,
                                        before,
                                        after,
                                        kitty_report_events,
                                    )
                                }
                                Err(_) => InputWakeAction::MarkDirty,
                            }
                        };
                        match wake_action {
                            InputWakeAction::MarkDirty => ui.sched.wake_for_dirty(&rt, true),
                            InputWakeAction::RecordPtyActivityOnly => {
                                ui.sched.record_pty_input_activity(&rt);
                            }
                            InputWakeAction::NoOp => {}
                        }
                    }
                }
            }
        }
        if let Some(ext_pid) = external_activate_pid {
            let _ = activate_external_app_pid(ext_pid);
        }
        if reload_triggered {
            request_window_shutdown();
        }
    }

    fn convert_event_point(view: NonNull<c_void>, event: NonNull<c_void>) -> Option<NSPoint> {
        let sel_loc = get_sel(c"locationInWindow").ok()?;
        let sel_conv = get_sel(c"convertPoint:fromView:").ok()?;
        let sel_bounds = get_sel(c"bounds").ok()?;
        // SAFETY: Main-thread NSEvent conversion into non-flipped `OwoMuxView`, flipping Y to top-left origin.
        let win_pt: NSPoint = unsafe { msg_send!(event, sel_loc => NSPoint) };
        let view_pt: NSPoint = unsafe {
            msg_send!(
                view,
                sel_conv,
                (win_pt, NSPoint),
                (None, Option<NonNull<c_void>>) => NSPoint
            )
        };
        let bounds = unsafe { query_view_bounds(view, sel_bounds) };
        Some(NSPoint {
            x: view_pt.x,
            y: bounds.size.height - view_pt.y,
        })
    }

    unsafe extern "C" fn view_accepts_first_responder(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> i8 {
        1
    }

    pub(super) const fn accepts_first_mouse_for_modifiers(flags: usize) -> i8 {
        // Reject background Cmd+Click (which suppresses windowDidBecomeKey: on macOS) so
        // cmd_held never sticks and unfocused windows never trigger Cmd+Click links.
        if (flags & NS_EVENT_MODIFIER_COMMAND) == 0 {
            1
        } else {
            0
        }
    }

    unsafe extern "C" fn view_accepts_first_mouse(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) -> i8 {
        let flags = event
            .and_then(|ev| {
                let sel = get_sel(c"modifierFlags").ok()?;
                // SAFETY: Valid `NSEvent*` supplied by AppKit on main thread.
                Some(unsafe { msg_send!(ev, sel => usize) })
            })
            .unwrap_or(0);
        accepts_first_mouse_for_modifiers(flags)
    }

    unsafe extern "C" fn view_flags_changed(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Ok(sel_flags) = get_sel(c"modifierFlags") else {
            return;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let flags: usize = unsafe { msg_send!(ev, sel_flags => usize) };
        let cmd_down = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
        let shift_down = (flags & NS_EVENT_MODIFIER_SHIFT) != 0;
        // Keep raw Option state on `shell.alt_held` so Option+Drag block selection and
        // Option+Click PTY mouse modifiers continue working regardless of keyboard Option-as-Alt.
        let alt_down = (flags & NS_EVENT_MODIFIER_OPTION) != 0;
        let ctrl_down = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;

        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.set_shift_held(shift_down);
                        rt.set_alt_held(alt_down);
                        rt.set_ctrl_held(ctrl_down);
                        if rt.cmd_held() != cmd_down {
                            rt.set_cmd_held(cmd_down);
                            ui.sched.wake_for_dirty(&rt, false);
                        }
                    }
                }
            }
        }
    }

    fn sync_shell_modifiers_from_event(ev: NonNull<c_void>) {
        if let Ok(sel_flags) = get_sel(c"modifierFlags") {
            // SAFETY: Valid `NSEvent*` on main thread.
            let flags: usize = unsafe { msg_send!(ev, sel_flags => usize) };
            let cmd_down = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
            let shift_down = (flags & NS_EVENT_MODIFIER_SHIFT) != 0;
            let alt_down = (flags & NS_EVENT_MODIFIER_OPTION) != 0;
            let ctrl_down = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;
            if let Some(slot) = ACTIVE_MUX_UI.get() {
                if let Ok(mut guard) = slot.lock() {
                    if let Some(ref mut ui) = *guard {
                        if let Ok(mut rt) = ui.runtime.lock() {
                            rt.set_cmd_held(cmd_down);
                            rt.set_shift_held(shift_down);
                            rt.set_alt_held(alt_down);
                            rt.set_ctrl_held(ctrl_down);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn macos_special_key_name(key_code: u16) -> Option<&'static str> {
        match key_code {
            36 | 76 => Some("Enter"),
            48 => Some("Tab"),
            51 => Some("Backspace"),
            53 => Some("Escape"),
            96 => Some("F5"),
            97 => Some("F6"),
            98 => Some("F7"),
            99 => Some("F3"),
            100 => Some("F8"),
            101 => Some("F9"),
            103 => Some("F11"),
            109 => Some("F10"),
            111 => Some("F12"),
            114 => Some("Insert"),
            115 => Some("Home"),
            116 => Some("PageUp"),
            117 => Some("Delete"),
            118 => Some("F4"),
            119 => Some("End"),
            120 => Some("F2"),
            121 => Some("PageDown"),
            122 => Some("F1"),
            123 => Some("ArrowLeft"),
            124 => Some("ArrowRight"),
            125 => Some("ArrowDown"),
            126 => Some("ArrowUp"),
            _ => None,
        }
    }

    fn extract_ime_string(obj: Option<NonNull<c_void>>) -> Option<String> {
        let ptr = obj?;
        // Handle both `NSString*` and `NSAttributedString*` (via `respondsToSelector:@selector(string)`).
        if let (Ok(sel_resp), Ok(sel_str)) = (get_sel(c"respondsToSelector:"), get_sel(c"string")) {
            // SAFETY: Valid Objective-C object supplied by AppKit `NSTextInputClient`.
            let is_attr: i8 = unsafe { msg_send!(ptr, sel_resp, (sel_str, NonNull<c_void>) => i8) };
            if is_attr != 0 {
                let ns_str: Option<NonNull<c_void>> =
                    unsafe { msg_send!(ptr, sel_str => Option<NonNull<c_void>>) };
                return ns_str.and_then(nsstring_to_rust);
            }
        }
        nsstring_to_rust(ptr)
    }

    unsafe extern "C" fn view_insert_text(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        string: Option<NonNull<c_void>>,
        _replacement_range: NSRange,
    ) {
        let (had_marked_text, is_repeat) = IME_STATE
            .get_or_init(|| Mutex::new(ImeCompositionState::default()))
            .lock()
            .ok()
            .map_or((false, false), |mut slot| {
                (slot.clear_marked(), slot.is_repeat)
            });
        if had_marked_text {
            sync_ime_preedit_to_runtime(None);
        }
        let Some(text) = extract_ime_string(string) else {
            return;
        };
        let filtered: String = text
            .chars()
            .filter(|c| !c.is_control() && !owo_mux::terminal_input::is_appkit_function_pua(*c))
            .collect();
        if !filtered.is_empty() {
            dispatch_window_input(vec![InjectEvent::Text { text: filtered }], is_repeat);
        }
    }

    unsafe extern "C" fn view_set_marked_text(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        string: Option<NonNull<c_void>>,
        _selected_range: NSRange,
        _replacement_range: NSRange,
    ) {
        let marked = extract_ime_string(string).unwrap_or_default();
        if let Ok(mut guard) = IME_STATE
            .get_or_init(|| Mutex::new(ImeCompositionState::default()))
            .lock()
        {
            guard.marked_text = marked.clone();
            guard.handled_keydown = true;
        }
        sync_ime_preedit_to_runtime((!marked.is_empty()).then_some(marked));
    }

    unsafe extern "C" fn view_unmark_text(_this: NonNull<c_void>, _cmd: NonNull<c_void>) {
        let had_marked_text = IME_STATE
            .get_or_init(|| Mutex::new(ImeCompositionState::default()))
            .lock()
            .ok()
            .is_some_and(|mut guard| guard.clear_marked());
        if had_marked_text {
            sync_ime_preedit_to_runtime(None);
        }
    }

    unsafe extern "C" fn view_has_marked_text(_this: NonNull<c_void>, _cmd: NonNull<c_void>) -> i8 {
        IME_STATE
            .get()
            .and_then(|s| s.lock().ok())
            .is_some_and(|g| !g.marked_text.is_empty()) as i8
    }

    unsafe extern "C" fn view_marked_range(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> NSRange {
        let utf16_len = IME_STATE
            .get()
            .and_then(|s| s.lock().ok())
            .map_or(0, |g| g.marked_text.encode_utf16().count());
        if utf16_len == 0 {
            NSRange {
                location: NS_NOT_FOUND,
                length: 0,
            }
        } else {
            NSRange {
                location: 0,
                length: utf16_len,
            }
        }
    }

    unsafe extern "C" fn view_selected_range(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> NSRange {
        NSRange {
            location: 0,
            length: 0,
        }
    }

    unsafe extern "C" fn view_attributed_substring(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _range: NSRange,
        _actual_range: *mut NSRange,
    ) -> Option<NonNull<c_void>> {
        None
    }

    unsafe extern "C" fn view_valid_attributes_for_marked_text(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> Option<NonNull<c_void>> {
        let cls = get_class(c"NSArray").ok()?;
        let sel = get_sel(c"array").ok()?;
        // SAFETY: Standard `[NSArray array]` returns an empty autoreleased array.
        unsafe { msg_send!(cls, sel => Option<NonNull<c_void>>) }
    }

    unsafe extern "C" fn view_first_rect_for_character_range(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        range: NSRange,
        actual_range: *mut NSRange,
    ) -> NSRect {
        if !actual_range.is_null() {
            // SAFETY: Valid nullable out-parameter provided by AppKit `NSTextInputClient`.
            unsafe {
                *actual_range = range;
            }
        }
        let zero = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: 8.0,
                height: 21.0,
            },
        };
        let (Ok(sel_win), Ok(sel_frame), Ok(sel_bounds)) =
            (get_sel(c"window"), get_sel(c"frame"), get_sel(c"bounds"))
        else {
            return zero;
        };
        // SAFETY: Main-thread window & view geometry lookup for IME candidate window anchoring.
        let Some(win) = (unsafe { msg_send!(this, sel_win => Option<NonNull<c_void>>) }) else {
            return zero;
        };
        let view_bounds = unsafe { query_view_bounds(this, sel_bounds) };
        let cursor_rect = ACTIVE_MUX_UI
            .get()
            .and_then(|slot| slot.lock().ok())
            .and_then(|guard| {
                guard.as_ref().and_then(|ui| {
                    ui.runtime
                        .lock()
                        .ok()
                        .and_then(|rt| rt.cursor_viewport_rect())
                })
            })
            .unwrap_or_else(|| {
                Rect::new(340.0, (view_bounds.size.height - 101.0).max(0.0), 8.0, 21.0)
            });
        #[cfg(target_arch = "aarch64")]
        if let (Ok(sel_conv_view), Ok(sel_conv_screen)) = (
            get_sel(c"convertRect:toView:"),
            get_sel(c"convertRectToScreen:"),
        ) {
            let view_rect = logical_rect_to_appkit_view_rect(cursor_rect, view_bounds.size.height);
            // SAFETY: On aarch64 macOS, `NSRect` returns in registers via `objc_msgSend`.
            let win_rect: NSRect = unsafe {
                msg_send!(
                    this,
                    sel_conv_view,
                    (view_rect, NSRect),
                    (None, Option<NonNull<c_void>>) => NSRect
                )
            };
            return unsafe { msg_send!(win, sel_conv_screen, (win_rect, NSRect) => NSRect) };
        }

        let win_frame = unsafe { query_view_bounds(win, sel_frame) };
        let content_frame = unsafe { query_view_bounds(this, sel_frame) };
        let (sx, sy, sw, sh) = logical_cursor_rect_to_screen_rect(
            cursor_rect,
            view_bounds.size.height,
            (
                win_frame.origin.x + content_frame.origin.x,
                win_frame.origin.y + content_frame.origin.y,
            ),
        );
        NSRect {
            origin: NSPoint { x: sx, y: sy },
            size: NSSize {
                width: sw,
                height: sh,
            },
        }
    }

    unsafe extern "C" fn view_character_index_for_point(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _pt: NSPoint,
    ) -> usize {
        0
    }

    unsafe extern "C" fn view_do_command_by_selector(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _selector: Option<NonNull<c_void>>,
    ) {
        // Handled explicitly in `handle_key_down_event`; suppress default AppKit NSBeep.
    }

    pub(super) fn should_intercept_cmd_key_equivalent(
        key_code: u16,
        chars_no_mod: &str,
        has_cmd: bool,
    ) -> bool {
        if !has_cmd {
            return false;
        }
        // Let macOS hide the app on Cmd+H.
        if chars_no_mod.eq_ignore_ascii_case("h") {
            return false;
        }
        if matches!(
            key_code,
            36 | 51 | 69 | 76 | 78 | 82 | 115 | 117 | 119 | 123 | 124 | 125 | 126
        ) {
            return true;
        }
        let lower = chars_no_mod.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "q" | "k"
                | "n"
                | "m"
                | "u"
                | "b"
                | "\\"
                | "r"
                | "/"
                | "?"
                | ","
                | "p"
                | "f"
                | "g"
                | "a"
                | "x"
                | "v"
                | "c"
                | "+"
                | "="
                | "-"
                | "_"
                | "0"
                | "1"
                | "2"
                | "3"
                | "4"
                | "5"
                | "6"
                | "7"
                | "8"
                | "9"
        )
    }

    pub(super) fn is_repeated_session_shortcut(cmd: bool, ch: char, repeated: bool) -> bool {
        cmd && ch.eq_ignore_ascii_case(&'n') && repeated
    }

    fn handle_key_down_event(ev: NonNull<c_void>, key_ctx: KeyDownContext) {
        let (Ok(sel_code), Ok(sel_flags), Ok(sel_chars), Ok(sel_chars_no_mod)) = (
            get_sel(c"keyCode"),
            get_sel(c"modifierFlags"),
            get_sel(c"characters"),
            get_sel(c"charactersIgnoringModifiers"),
        ) else {
            return;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let key_code: u16 = unsafe { msg_send!(ev, sel_code => u16) };
        let flags: usize = unsafe { msg_send!(ev, sel_flags => usize) };
        let chars = unsafe { msg_send!(ev, sel_chars => Option<NonNull<c_void>>) }
            .and_then(nsstring_to_rust)
            .unwrap_or_default();
        let chars_no_mod = unsafe { msg_send!(ev, sel_chars_no_mod => Option<NonNull<c_void>>) }
            .and_then(nsstring_to_rust)
            .unwrap_or_default();

        let has_shift = (flags & NS_EVENT_MODIFIER_SHIFT) != 0;
        let has_ctrl = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;
        let has_opt = (flags & NS_EVENT_MODIFIER_OPTION) != 0;
        let has_cmd = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;

        // Cmd+Q quits cleanly.
        if has_cmd && chars_no_mod.eq_ignore_ascii_case("q") {
            request_window_shutdown();
            return;
        }

        // Cmd+C copies active editor or terminal viewport selection to macOS general pasteboard.
        if has_cmd && !has_shift && !has_ctrl && !has_opt && chars_no_mod.eq_ignore_ascii_case("c")
        {
            let copied = ACTIVE_MUX_UI.get().and_then(|slot| {
                let guard = slot.lock().ok()?;
                let ui = guard.as_ref()?;
                let rt = ui.runtime.lock().ok()?;
                rt.copy_selection()
            });
            if let Some(selected) = copied {
                if !write_clipboard_string(&selected) {
                    eprintln!("owo-mux could not copy selection");
                }
                return;
            }
        }

        // Cmd+X cuts active modal/inline/Contextual Agent editor selection to macOS general pasteboard.
        if has_cmd && !has_shift && !has_ctrl && !has_opt && chars_no_mod.eq_ignore_ascii_case("x")
        {
            let cut = ACTIVE_MUX_UI.get().and_then(|slot| {
                let mut guard = slot.lock().ok()?;
                let ui = guard.as_mut()?;
                let mut rt = ui.runtime.lock().ok()?;
                let text = rt.cut_selection()?;
                ui.sched.wake_for_dirty(&rt, true);
                Some(text)
            });
            if let Some(selected) = cut {
                let _ = write_clipboard_string(&selected);
                return;
            }
        }

        // Cmd+V pastes clipboard text into active PTY (bracketed when ?2004h) or focused modal/editor.
        if has_cmd && !has_ctrl && !has_opt && chars_no_mod.eq_ignore_ascii_case("v") {
            // SAFETY: ev is the current NSEvent on the AppKit thread.
            if get_sel(c"isARepeat")
                .ok()
                .is_some_and(|sel| unsafe { msg_send!(ev,sel => i8) } != 0)
            {
                return;
            }
            let Some(slot) = ACTIVE_MUX_UI.get() else {
                return;
            };
            let target = slot
                .lock()
                .ok()
                .and_then(|ui| ui.as_ref()?.runtime.lock().ok()?.paste_destination());
            let Some(target) = target else {
                return;
            };
            let Some(clip) = read_clipboard_string().filter(|s| !s.is_empty()) else {
                return;
            };
            let Ok(mut guard) = slot.lock() else {
                eprintln!("owo-mux paste cancelled: UI unavailable");
                return;
            };
            let Some(ui) = guard.as_mut() else {
                return;
            };
            let Ok(mut rt) = ui.runtime.lock() else {
                eprintln!("owo-mux paste cancelled: runtime unavailable");
                return;
            };
            if rt.paste_destination().as_ref() != Some(&target) {
                eprintln!("owo-mux paste cancelled: focus changed");
                return;
            }
            if let Err(err) = rt.paste_clipboard(&clip) {
                eprintln!("owo-mux cmd+v paste warning: {err}");
            }
            ui.sched.wake_for_dirty(&rt, true);
            return;
        }

        let is_repeat = event_is_repeat(ev);
        let special_key = macos_special_key_name(key_code);
        let opt_acts_as_alt = key_ctx.opt_acts_as_alt;

        let mut mods = Vec::new();
        if has_cmd {
            mods.push("cmd".to_owned());
        }
        if has_shift {
            mods.push("shift".to_owned());
        }
        if has_ctrl {
            mods.push("ctrl".to_owned());
        }
        // Preserve Option modifier for Cmd/Ctrl chords (e.g. Cmd+Opt+K clear scrollback,
        // Ctrl+Opt+char) and special keys even when Option-as-Alt is disabled for plain chars.
        if opt_acts_as_alt || (has_opt && (has_cmd || has_ctrl || special_key.is_some())) {
            mods.push("alt".to_owned());
        }

        if let Some(named) = special_key {
            if named == "Escape" && mods.is_empty() {
                if is_repeat {
                    return;
                }
                dispatch_ui_events(vec![
                    InjectEvent::KeyDown {
                        key: "Escape".to_owned(),
                        modifiers: Vec::new(),
                    },
                    InjectEvent::KeyTap {
                        key: "Escape".to_owned(),
                        modifiers: Vec::new(),
                        count: 1,
                    },
                ]);
                return;
            }
            dispatch_window_input(
                vec![InjectEvent::KeyTap {
                    key: named.to_owned(),
                    modifiers: mods,
                    count: 1,
                }],
                is_repeat,
            );
            return;
        }

        let opt_as_meta = opt_acts_as_alt && !has_cmd && !has_ctrl && key_ctx.pty_focused;
        if has_cmd || has_ctrl || opt_as_meta {
            let base = if key_code == 49 {
                " ".to_owned()
            } else if !chars_no_mod.is_empty() {
                chars_no_mod
            } else {
                chars
            };
            if let Some(ch) = base.chars().next() {
                if owo_mux::terminal_input::is_appkit_function_pua(ch) {
                    return;
                }
                if is_repeated_session_shortcut(has_cmd, ch, is_repeat) {
                    return;
                }
                let key_str = if ch == ' ' {
                    "space".to_owned()
                } else {
                    ch.to_ascii_lowercase().to_string()
                };
                dispatch_window_input(
                    vec![InjectEvent::KeyTap {
                        key: key_str,
                        modifiers: mods,
                        count: 1,
                    }],
                    is_repeat,
                );
            }
            return;
        }

        let filtered: String = chars
            .chars()
            .filter(|c| !c.is_control() && !owo_mux::terminal_input::is_appkit_function_pua(*c))
            .collect();
        if !filtered.is_empty() {
            dispatch_window_input(vec![InjectEvent::Text { text: filtered }], is_repeat);
        }
    }

    unsafe extern "C" fn view_perform_key_equivalent(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) -> i8 {
        let Some(ev) = event else {
            return 0;
        };
        let (Ok(sel_code), Ok(sel_flags), Ok(sel_chars_no_mod)) = (
            get_sel(c"keyCode"),
            get_sel(c"modifierFlags"),
            get_sel(c"charactersIgnoringModifiers"),
        ) else {
            return 0;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let key_code: u16 = unsafe { msg_send!(ev, sel_code => u16) };
        let flags: usize = unsafe { msg_send!(ev, sel_flags => usize) };
        let has_cmd = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
        if !has_cmd {
            return 0;
        }
        let chars_no_mod = unsafe { msg_send!(ev, sel_chars_no_mod => Option<NonNull<c_void>>) }
            .and_then(nsstring_to_rust)
            .unwrap_or_default();

        if !should_intercept_cmd_key_equivalent(key_code, &chars_no_mod, has_cmd) {
            return 0;
        }
        handle_key_down_event(ev, KeyDownContext::default());
        1
    }

    unsafe extern "C" fn view_key_down(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let (Ok(sel_code), Ok(sel_flags)) = (get_sel(c"keyCode"), get_sel(c"modifierFlags")) else {
            return;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let key_code: u16 = unsafe { msg_send!(ev, sel_code => u16) };
        let flags: usize = unsafe { msg_send!(ev, sel_flags => usize) };
        let has_cmd = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
        let has_ctrl = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;
        let is_repeat = event_is_repeat(ev);
        let key_ctx = sync_modifiers_and_query_key_context(flags);
        let (has_marked, use_ime) = {
            let mut guard_res = IME_STATE
                .get_or_init(|| Mutex::new(ImeCompositionState::default()))
                .lock();
            let has_marked = guard_res
                .as_ref()
                .ok()
                .is_some_and(|g| !g.marked_text.is_empty());
            // Route plain typing, non-Alt Option dead keys / composed symbols, and active IME
            // composition through AppKit's `interpretKeyEvents:`, while bypassing IME for Cmd/Ctrl,
            // special keys, configured Option-as-Alt, and auto-repeats while PTY is focused
            // (blocking macOS PressAndHold accent hijack during held vim keys).
            let use_ime = !has_cmd
                && !has_ctrl
                && (has_marked
                    || (macos_special_key_name(key_code).is_none()
                        && !(key_ctx.opt_acts_as_alt && key_ctx.pty_focused)
                        && !(is_repeat && key_ctx.pty_focused)));
            if use_ime {
                if let Ok(ref mut guard) = guard_res {
                    guard.handled_keydown = false;
                    guard.is_repeat = is_repeat;
                }
            }
            (has_marked, use_ime)
        };
        if use_ime {
            if let (Ok(arr_cls), Ok(sel_with_obj), Ok(sel_interp)) = (
                get_class(c"NSArray"),
                get_sel(c"arrayWithObject:"),
                get_sel(c"interpretKeyEvents:"),
            ) {
                // SAFETY: Valid main-thread `NSView` + `NSEvent` passed to AppKit text input system.
                unsafe {
                    if let Some(arr) = msg_send!(arr_cls, sel_with_obj, (ev, NonNull<c_void>) => Option<NonNull<c_void>>)
                    {
                        msg_send!(this, sel_interp, (arr, NonNull<c_void>) => ());
                    }
                }
            }
            let handled = IME_STATE
                .get()
                .and_then(|s| s.lock().ok())
                .map(|mut g| {
                    g.is_repeat = false;
                    g.handled_keydown
                })
                .unwrap_or(false);
            if handled || has_marked {
                return;
            }
        }
        handle_key_down_event(ev, key_ctx);
    }

    unsafe extern "C" fn view_key_up(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Ok(sel_code) = get_sel(c"keyCode") else {
            return;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let key_code: u16 = unsafe { msg_send!(ev, sel_code => u16) };
        let flags: usize = get_sel(c"modifierFlags")
            .ok()
            .map_or(0, |sel| unsafe { msg_send!(ev, sel => usize) });
        let has_cmd = (flags & NS_EVENT_MODIFIER_COMMAND) != 0;
        let has_ctrl = (flags & NS_EVENT_MODIFIER_CONTROL) != 0;
        let Some(slot) = ACTIVE_MUX_UI.get() else {
            return;
        };
        let key_up_opt_alt = slot.lock().ok().and_then(|guard| {
            let ui = guard.as_ref()?;
            let rt = ui.runtime.lock().ok()?;
            let kitty_report_events = rt.terminal_is_attached()
                && rt.terminal_viewport_focused()
                && !has_cmd
                && rt.terminal_report_event_types();
            let hold_delete_active = rt.hold_delete_active();
            let has_pressed_keycap = rt.pressed_keycap().is_some();
            if !(kitty_report_events || hold_delete_active || has_pressed_keycap) {
                return None;
            }
            Some(option_flags_act_as_alt(
                flags,
                rt.left_option_as_alt(),
                rt.right_option_as_alt(),
            ))
        });
        let Some(opt_acts_as_alt) = key_up_opt_alt else {
            return;
        };
        let mut mods = Vec::new();
        if has_cmd {
            mods.push("cmd".to_owned());
        }
        if (flags & NS_EVENT_MODIFIER_SHIFT) != 0 {
            mods.push("shift".to_owned());
        }
        if has_ctrl {
            mods.push("ctrl".to_owned());
        }
        if opt_acts_as_alt
            || ((flags & NS_EVENT_MODIFIER_OPTION) != 0
                && (has_cmd || has_ctrl || macos_special_key_name(key_code).is_some()))
        {
            mods.push("alt".to_owned());
        }
        let key_name = if let Some(named) = macos_special_key_name(key_code) {
            named.to_owned()
        } else if key_code == 49 {
            "space".to_owned()
        } else {
            get_sel(c"charactersIgnoringModifiers")
                .ok()
                .and_then(|sel| unsafe { msg_send!(ev, sel => Option<NonNull<c_void>>) })
                .and_then(nsstring_to_rust)
                .and_then(|s| {
                    s.chars()
                        .next()
                        .filter(|c| !owo_mux::terminal_input::is_appkit_function_pua(*c))
                        .map(|c| c.to_ascii_lowercase().to_string())
                })
                .unwrap_or_else(|| "key".to_owned())
        };
        dispatch_ui_events(vec![InjectEvent::KeyUp {
            key: key_name,
            modifiers: mods,
        }]);
    }

    fn terminal_captured_pointer_down() -> bool {
        ACTIVE_MUX_UI.get().is_some_and(|slot| {
            slot.lock().ok().is_some_and(|guard| {
                guard.as_ref().is_some_and(|ui| {
                    ui.runtime
                        .lock()
                        .ok()
                        .is_some_and(|rt| rt.terminal_pointer_captured())
                })
            })
        })
    }

    fn terminal_captured_pty_mouse() -> bool {
        ACTIVE_MUX_UI.get().is_some_and(|slot| {
            slot.lock().ok().is_some_and(|guard| {
                guard.as_ref().is_some_and(|ui| {
                    ui.runtime
                        .lock()
                        .ok()
                        .is_some_and(|rt| rt.terminal_mouse_button_down().is_some())
                })
            })
        })
    }

    unsafe extern "C" fn view_mouse_down(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        if let (Ok(sel_win), Ok(sel_fr)) = (get_sel(c"window"), get_sel(c"makeFirstResponder:")) {
            // SAFETY: Ensures view owns keyboard focus on click.
            unsafe {
                if let Some(win) = msg_send!(this, sel_win => Option<NonNull<c_void>>) {
                    let _: i8 = msg_send!(win, sel_fr, (Some(this), Option<NonNull<c_void>>) => i8);
                }
            }
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        let count = get_sel(c"clickCount")
            .ok()
            .map(|sel| {
                // SAFETY: Valid `NSEvent*` on main thread.
                let raw: isize = unsafe { msg_send!(ev, sel => isize) };
                raw.clamp(1, 3) as u8
            })
            .unwrap_or(1);

        // Coalesce PointerDown + PointerClick through `ui.dirty = true` + `FramePacer` so a single
        // click renders at most once instead of synchronously double-rendering.
        dispatch_ui_events(vec![InjectEvent::PointerDown {
            x: pt.x,
            y: pt.y,
            button: Some("left".into()),
            target_id: None,
        }]);
        // Never double-dispatch single-click PointerClick when the press was captured by the
        // terminal viewport, but forward native `clickCount >= 2` (word/line selection) whenever
        // PTY mouse reporting did not claim the press (`#348` handoff).
        if !terminal_captured_pointer_down() || (count >= 2 && !terminal_captured_pty_mouse()) {
            let cmd_down = get_sel(c"modifierFlags")
                .ok()
                .map(|sel| {
                    // SAFETY: Valid `NSEvent*` on main thread.
                    let flags: usize = unsafe { msg_send!(ev, sel => usize) };
                    (flags & NS_EVENT_MODIFIER_COMMAND) != 0
                })
                .unwrap_or(false);
            dispatch_ui_events(vec![InjectEvent::PointerClick {
                x: pt.x,
                y: pt.y,
                button: Some("left".into()),
                count,
                target_id: None,
                meta: cmd_down,
            }]);
        }
    }

    unsafe extern "C" fn view_right_mouse_down(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        if let (Ok(sel_win), Ok(sel_fr)) = (get_sel(c"window"), get_sel(c"makeFirstResponder:")) {
            // SAFETY: Ensures view owns keyboard focus on secondary click so Escape dismisses menus.
            unsafe {
                if let Some(win) = msg_send!(this, sel_win => Option<NonNull<c_void>>) {
                    let _: i8 = msg_send!(win, sel_fr, (Some(this), Option<NonNull<c_void>>) => i8);
                }
            }
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerDown {
            x: pt.x,
            y: pt.y,
            button: Some("right".into()),
            target_id: None,
        }]);
        if !terminal_captured_pty_mouse() {
            dispatch_ui_events(vec![InjectEvent::PointerClick {
                x: pt.x,
                y: pt.y,
                button: Some("right".into()),
                count: 1,
                target_id: None,
                meta: false,
            }]);
        }
    }

    unsafe extern "C" fn view_right_mouse_dragged(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerMove { x: pt.x, y: pt.y }]);
    }

    unsafe extern "C" fn view_right_mouse_up(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerUp {
            x: pt.x,
            y: pt.y,
            button: Some("right".into()),
        }]);
    }

    fn is_middle_mouse_button(ev: NonNull<c_void>) -> bool {
        get_sel(c"buttonNumber")
            .ok()
            .is_some_and(|sel| unsafe { msg_send!(ev, sel => isize) } == 2)
    }

    unsafe extern "C" fn view_other_mouse_down(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        if !is_middle_mouse_button(ev) {
            return;
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerDown {
            x: pt.x,
            y: pt.y,
            button: Some("middle".into()),
            target_id: None,
        }]);
    }

    unsafe extern "C" fn view_other_mouse_dragged(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        if !is_middle_mouse_button(ev) {
            return;
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerMove { x: pt.x, y: pt.y }]);
    }

    unsafe extern "C" fn view_other_mouse_up(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        if !is_middle_mouse_button(ev) {
            return;
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerUp {
            x: pt.x,
            y: pt.y,
            button: Some("middle".into()),
        }]);
    }

    unsafe extern "C" fn view_mouse_moved(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        let Some(slot) = ACTIVE_MUX_UI.get() else {
            return;
        };
        if let Ok(mut guard) = slot.lock() {
            if let Some(ref mut ui) = *guard {
                let (w, h) = ui.surface.logical_size();
                let mut desired_cursor = None;
                if let Ok(mut rt) = ui.runtime.lock() {
                    let prev_hover = rt.hovered_id().map(str::to_owned);
                    let prev_overlay_fp = rt.terminal_overlay_fingerprint();
                    let prev_display_awake = rt.display_awake_active();
                    let prev_screensaver_phase = rt.screensaver().phase();
                    let batch = InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::PointerMove { x: pt.x, y: pt.y }],
                        extra: Map::new(),
                    };
                    if let Err(err) = MuxController::apply_viewport_input(&mut rt, &batch, w, h) {
                        eprintln!("owo-mux mouseMoved warning: {err}");
                    }
                    desired_cursor = Some(rt.cursor_kind_at((pt.x, pt.y), (w, h)));
                    let changed = rt.hovered_id() != prev_hover.as_deref()
                        || rt.terminal_overlay_fingerprint() != prev_overlay_fp
                        || rt.display_awake_active() != prev_display_awake
                        || rt.screensaver().phase() != prev_screensaver_phase
                        || rt.dragged_session_id().is_some();
                    if changed {
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                }
                if let Some(cursor_kind) = desired_cursor {
                    set_ui_cursor_kind(ui, cursor_kind, false);
                }
            }
        }
    }

    unsafe extern "C" fn view_mouse_entered(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    let kind = ui.runtime.lock().ok().map_or(MuxCursorKind::Arrow, |rt| {
                        rt.cursor_kind_at((pt.x, pt.y), (w, h))
                    });
                    set_ui_cursor_kind(ui, kind, true);
                }
            }
        }
    }

    unsafe extern "C" fn view_cursor_update(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    let kind = ui.runtime.lock().ok().map_or(MuxCursorKind::Arrow, |rt| {
                        rt.cursor_kind_at((pt.x, pt.y), (w, h))
                    });
                    set_ui_cursor_kind(ui, kind, true);
                }
            }
        }
    }

    unsafe extern "C" fn view_mouse_exited(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _event: Option<NonNull<c_void>>,
    ) {
        let Some(slot) = ACTIVE_MUX_UI.get() else {
            return;
        };
        if let Ok(mut guard) = slot.lock() {
            if let Some(ref mut ui) = *guard {
                if let Ok(mut rt) = ui.runtime.lock() {
                    if rt.clear_hover() {
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                }
                set_ui_cursor_kind(ui, MuxCursorKind::Arrow, false);
            }
        }
    }

    unsafe extern "C" fn view_mouse_dragged(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerMove { x: pt.x, y: pt.y }]);
    }

    unsafe extern "C" fn view_mouse_up(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        dispatch_ui_events(vec![InjectEvent::PointerUp {
            x: pt.x,
            y: pt.y,
            button: Some("left".into()),
        }]);
    }

    unsafe extern "C" fn view_scroll_wheel(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        event: Option<NonNull<c_void>>,
    ) {
        let Some(ev) = event else {
            return;
        };
        let Ok(sel_win) = get_sel(c"window") else {
            return;
        };
        // SAFETY: Allow native macOS hover-scrolling even when the window is not key (`#350`),
        // requiring only that the view is attached to a live `NSWindow`.
        if unsafe { msg_send!(this, sel_win => Option<NonNull<c_void>>) }.is_none() {
            return;
        }
        let Some(pt) = convert_event_point(this, ev) else {
            return;
        };
        sync_shell_modifiers_from_event(ev);
        let (Ok(sel_dy), Ok(sel_dx), Ok(sel_precise)) = (
            get_sel(c"scrollingDeltaY"),
            get_sel(c"scrollingDeltaX"),
            get_sel(c"hasPreciseScrollingDeltas"),
        ) else {
            return;
        };
        // SAFETY: Valid `NSEvent*` on main thread.
        let raw_dy: f64 = unsafe { msg_send!(ev, sel_dy => f64) };
        let raw_dx: f64 = unsafe { msg_send!(ev, sel_dx => f64) };
        let precise: i8 = unsafe { msg_send!(ev, sel_precise => i8) };
        let Some((dx, dy)) = scale_scroll_deltas(raw_dx, raw_dy, precise != 0) else {
            return;
        };
        dispatch_window_scroll(pt.x, pt.y, dx, dy);
    }

    fn convert_dragging_point(view: NonNull<c_void>, sender: NonNull<c_void>) -> Option<NSPoint> {
        let sel_loc = get_sel(c"draggingLocation").ok()?;
        let sel_conv = get_sel(c"convertPoint:fromView:").ok()?;
        let sel_bounds = get_sel(c"bounds").ok()?;
        // SAFETY: Main-thread NSDraggingInfo point conversion into top-left view coordinates.
        let win_pt: NSPoint = unsafe { msg_send!(sender, sel_loc => NSPoint) };
        let view_pt: NSPoint = unsafe {
            msg_send!(
                view,
                sel_conv,
                (win_pt, NSPoint),
                (None, Option<NonNull<c_void>>) => NSPoint
            )
        };
        let bounds = unsafe { query_view_bounds(view, sel_bounds) };
        Some(NSPoint {
            x: view_pt.x,
            y: bounds.size.height - view_pt.y,
        })
    }

    fn read_pasteboard_string(pb: NonNull<c_void>, pb_type_name: &str) -> Option<String> {
        let sel_str = get_sel(c"stringForType:").ok()?;
        let pb_type = rust_to_nsstring(pb_type_name).ok()?;
        // SAFETY: Standard AppKit dragging pasteboard string read on main thread.
        let ns = unsafe {
            msg_send!(pb, sel_str, (pb_type, NonNull<c_void>) => Option<NonNull<c_void>>)
        }?;
        nsstring_to_rust(ns)
    }

    fn read_pasteboard_filenames(pb: NonNull<c_void>) -> Vec<String> {
        let mut files = Vec::new();
        let (
            Ok(sel_plist),
            Ok(pb_type),
            Ok(arr_cls),
            Ok(str_cls),
            Ok(sel_is_kind),
            Ok(sel_count),
            Ok(sel_obj_at),
        ) = (
            get_sel(c"propertyListForType:"),
            rust_to_nsstring("NSFilenamesPboardType"),
            get_class(c"NSArray"),
            get_class(c"NSString"),
            get_sel(c"isKindOfClass:"),
            get_sel(c"count"),
            get_sel(c"objectAtIndex:"),
        )
        else {
            return files;
        };
        // SAFETY: Reads `NSFilenamesPboardType` as plain `NSString` paths from the dragging
        // pasteboard without resolving `NSURL` file-reference URLs or triggering macOS TCC.
        unsafe {
            let Some(plist) =
                msg_send!(pb, sel_plist, (pb_type, NonNull<c_void>) => Option<NonNull<c_void>>)
            else {
                return files;
            };
            let is_array: i8 = msg_send!(plist, sel_is_kind, (arr_cls, NonNull<c_void>) => i8);
            if is_array == 0 {
                return files;
            }
            let count: usize = msg_send!(plist, sel_count => usize);
            for idx in 0..count {
                let Some(item) =
                    msg_send!(plist, sel_obj_at, (idx, usize) => Option<NonNull<c_void>>)
                else {
                    continue;
                };
                let is_str: i8 = msg_send!(item, sel_is_kind, (str_cls, NonNull<c_void>) => i8);
                if is_str != 0 {
                    if let Some(path) = nsstring_to_rust(item) {
                        if !path.is_empty() {
                            files.push(path);
                        }
                    }
                }
            }
        }
        files
    }

    const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;
    const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;

    enum DropResolution {
        Immediate(DroppedPayload),
        PromisedAsync,
    }

    struct PromiseBatch {
        owo_home: PathBuf,
        drop_point: (f64, f64),
        pre_staged: Vec<String>,
        staged: Mutex<Vec<String>>,
        promise_dirs: Mutex<Vec<PathBuf>>,
        dispatched: AtomicBool,
    }

    impl Drop for PromiseBatch {
        fn drop(&mut self) {
            if let Ok(dirs) = self.promise_dirs.lock() {
                for dir in dirs.iter() {
                    if let Err(err) = cleanup_promise_dir(&self.owo_home, dir) {
                        eprintln!("owo-mux drop promise cleanup warning: {err}");
                    }
                }
            }
            if !self.dispatched.load(Ordering::Acquire) {
                return;
            }
            let mut combined = std::mem::take(&mut self.pre_staged);
            if let Ok(mut promised) = self.staged.lock() {
                combined.append(&mut promised);
            }
            if !combined.is_empty() {
                let delivery = Box::new(MainQueueDropDelivery {
                    staged_paths: combined,
                    drop_point: self.drop_point,
                });
                // SAFETY: Transfers owned box to main-queue callback `on_promised_drop_main_queue`.
                unsafe {
                    dispatch_async_f(
                        std::ptr::addr_of_mut!(_dispatch_main_q),
                        Box::into_raw(delivery).cast(),
                        on_promised_drop_main_queue,
                    );
                }
            }
        }
    }

    struct PromiseReceiverContext {
        batch: Arc<PromiseBatch>,
        promise_dir: PathBuf,
    }

    struct MainQueueDropDelivery {
        staged_paths: Vec<String>,
        drop_point: (f64, f64),
    }

    #[repr(C)]
    struct PromiseBlockDescriptor {
        reserved: usize,
        size: usize,
        copy_helper: unsafe extern "C" fn(*mut c_void, *const c_void),
        dispose_helper: unsafe extern "C" fn(*const c_void),
    }

    #[repr(C)]
    struct PromiseReaderBlock {
        isa: *const c_void,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(*mut c_void, Option<NonNull<c_void>>, Option<NonNull<c_void>>),
        descriptor: *const PromiseBlockDescriptor,
        ctx: *const PromiseReceiverContext,
    }

    unsafe extern "C" fn promise_block_copy(dst: *mut c_void, src: *const c_void) {
        let src_blk = src.cast::<PromiseReaderBlock>();
        let dst_blk = dst.cast::<PromiseReaderBlock>();
        // SAFETY: Clang Block runtime passes valid aligned `PromiseReaderBlock` pointers.
        unsafe {
            let ctx = (*src_blk).ctx;
            if !ctx.is_null() {
                Arc::increment_strong_count(ctx);
                (*dst_blk).ctx = ctx;
            }
        }
    }

    unsafe extern "C" fn promise_block_dispose(src: *const c_void) {
        let blk = src.cast::<PromiseReaderBlock>();
        // SAFETY: Matches `Arc::increment_strong_count` in `promise_block_copy` when heap block dies.
        unsafe {
            let ctx = (*blk).ctx;
            if !ctx.is_null() {
                drop(Arc::from_raw(ctx));
            }
        }
    }

    unsafe extern "C" fn on_promised_drop_main_queue(raw: *mut c_void) {
        let _pool = AutoreleasePool::push();
        if raw.is_null() {
            return;
        }
        // SAFETY: `raw` was produced by `Box::into_raw` in `PromiseBatch::drop`.
        let delivery = unsafe { Box::from_raw(raw.cast::<MainQueueDropDelivery>()) };
        if delivery.staged_paths.is_empty() {
            return;
        }
        let payload = DroppedPayload::LocalFiles(delivery.staged_paths);
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        let _ = rt.handle_dropped_payload(&payload, delivery.drop_point, w, h);
                        ui.sched.wake_for_dirty(&rt, true);
                    }
                }
            }
        }
    }

    unsafe extern "C" fn promise_block_invoke(
        block: *mut c_void,
        file_url: Option<NonNull<c_void>>,
        error_or_nil: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(ns_err) = error_or_nil {
            let desc = get_sel(c"localizedDescription")
                .ok()
                .and_then(|sel| {
                    // SAFETY: `ns_err` is a valid `NSError*` passed by AppKit.
                    unsafe { msg_send!(ns_err, sel => Option<NonNull<c_void>>) }
                })
                .and_then(nsstring_to_rust)
                .unwrap_or_else(|| "unknown NSError".to_owned());
            eprintln!("owo-mux drop promise receiver error: {desc}");
            return;
        }
        let Some(url) = file_url else {
            return;
        };
        let blk = block.cast::<PromiseReaderBlock>();
        // SAFETY: Block runtime keeps `block` and its retained `Arc<PromiseReceiverContext>` alive.
        let ctx_ptr = unsafe { (*blk).ctx };
        if ctx_ptr.is_null() {
            return;
        }
        let ctx = unsafe { &*ctx_ptr };
        let Ok(sel_path) = get_sel(c"path") else {
            return;
        };
        // SAFETY: `url` is a valid `NSURL*` passed by `NSFilePromiseReceiver`.
        let Some(ns_path) = (unsafe { msg_send!(url, sel_path => Option<NonNull<c_void>>) }) else {
            return;
        };
        let Some(delivered_path) = nsstring_to_rust(ns_path) else {
            return;
        };
        match stage_promised_file(
            &ctx.batch.owo_home,
            &ctx.promise_dir,
            std::path::Path::new(&delivered_path),
            DropRetentionConfig::default(),
        ) {
            Ok(staged) => {
                if let Ok(mut list) = ctx.batch.staged.lock() {
                    list.push(staged.to_string_lossy().into_owned());
                }
            }
            Err(err) => {
                eprintln!("owo-mux drop promise stage warning: {err}");
            }
        }
    }

    static PROMISE_BLOCK_DESCRIPTOR: PromiseBlockDescriptor = PromiseBlockDescriptor {
        reserved: 0,
        size: std::mem::size_of::<PromiseReaderBlock>(),
        copy_helper: promise_block_copy,
        dispose_helper: promise_block_dispose,
    };

    fn nsdata_to_vec_bounded(data: NonNull<c_void>, max_bytes: usize) -> Option<Vec<u8>> {
        let sel_len = get_sel(c"length").ok()?;
        let sel_bytes = get_sel(c"bytes").ok()?;
        // SAFETY: Valid `NSData*` query on main thread.
        let len: usize = unsafe { msg_send!(data, sel_len => usize) };
        if len == 0 || len > max_bytes {
            return None;
        }
        let ptr: *const u8 = unsafe { msg_send!(data, sel_bytes => *const u8) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `NSData` guarantees `ptr` is valid for `len` bytes for the pool lifetime.
        Some(unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec())
    }

    fn convert_tiff_nsdata_to_png(tiff_data: NonNull<c_void>) -> Option<Vec<u8>> {
        let sel_len = get_sel(c"length").ok()?;
        // SAFETY: Enforce raw byte ceiling BEFORE invoking AppKit TIFF decoding on main thread.
        let raw_len: usize = unsafe { msg_send!(tiff_data, sel_len => usize) };
        if raw_len == 0 || raw_len > DEFAULT_MAX_DROP_FILE_BYTES {
            return None;
        }
        let rep_cls = get_class(c"NSBitmapImageRep").ok()?;
        let sel_rep = get_sel(c"imageRepWithData:").ok()?;
        let sel_repr = get_sel(c"representationUsingType:properties:").ok()?;
        let dict_cls = get_class(c"NSDictionary").ok()?;
        let sel_dict = get_sel(c"dictionary").ok()?;
        // SAFETY: Main-thread AppKit `NSBitmapImageRep` TIFF->PNG conversion on bounded `NSData`.
        unsafe {
            let rep = msg_send!(rep_cls, sel_rep, (tiff_data, NonNull<c_void>) => Option<NonNull<c_void>>)?;
            let empty_dict = msg_send!(dict_cls, sel_dict => Option<NonNull<c_void>>)?;
            let png_data = msg_send!(
                rep,
                sel_repr,
                (NS_BITMAP_IMAGE_FILE_TYPE_PNG, usize),
                (empty_dict, NonNull<c_void>) => Option<NonNull<c_void>>
            )?;
            nsdata_to_vec_bounded(png_data, DEFAULT_MAX_DROP_FILE_BYTES)
        }
    }

    fn read_pasteboard_file_urls(pb: NonNull<c_void>) -> Vec<String> {
        let mut files = Vec::new();
        if let (Ok(sel_items), Ok(sel_count), Ok(sel_obj_at), Ok(sel_str), Ok(pb_type)) = (
            get_sel(c"pasteboardItems"),
            get_sel(c"count"),
            get_sel(c"objectAtIndex:"),
            get_sel(c"stringForType:"),
            rust_to_nsstring("public.file-url"),
        ) {
            // SAFETY: Reads per-item `public.file-url` strings without resolving `NSURL` bookmarks.
            unsafe {
                if let Some(items) = msg_send!(pb, sel_items => Option<NonNull<c_void>>) {
                    let count: usize = msg_send!(items, sel_count => usize);
                    for idx in 0..count {
                        let Some(item) =
                            msg_send!(items, sel_obj_at, (idx, usize) => Option<NonNull<c_void>>)
                        else {
                            continue;
                        };
                        if let Some(ns_str) = msg_send!(
                            item,
                            sel_str,
                            (pb_type, NonNull<c_void>) => Option<NonNull<c_void>>
                        ) {
                            if let Some(raw) = nsstring_to_rust(ns_str) {
                                files.extend(extract_file_url_paths(&raw));
                            }
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            if let Some(raw_file_url) = read_pasteboard_string(pb, "public.file-url") {
                files.extend(extract_file_url_paths(&raw_file_url));
            }
        }
        files
    }

    fn read_pasteboard_image_bytes(pb: NonNull<c_void>) -> Option<(Vec<u8>, &'static str)> {
        let (Ok(sel_data), Ok(t_png), Ok(t_tiff)) = (
            get_sel(c"dataForType:"),
            rust_to_nsstring("public.png"),
            rust_to_nsstring("public.tiff"),
        ) else {
            return None;
        };
        // SAFETY: Invoked only once inside `performDragOperation:`, never during drag hover.
        // Try `public.png` first and fall through to `public.tiff` if PNG is absent/empty/oversized.
        unsafe {
            if let Some(png_data) =
                msg_send!(pb, sel_data, (t_png, NonNull<c_void>) => Option<NonNull<c_void>>)
            {
                if let Some(bytes) = nsdata_to_vec_bounded(png_data, DEFAULT_MAX_DROP_FILE_BYTES) {
                    return Some((bytes, "png"));
                }
            }
            if let Some(tiff_data) =
                msg_send!(pb, sel_data, (t_tiff, NonNull<c_void>) => Option<NonNull<c_void>>)
            {
                if let Some(png_bytes) = convert_tiff_nsdata_to_png(tiff_data) {
                    return Some((png_bytes, "png"));
                }
                if let Some(bytes) = nsdata_to_vec_bounded(tiff_data, DEFAULT_MAX_DROP_FILE_BYTES) {
                    return Some((bytes, "tiff"));
                }
            }
        }
        None
    }

    fn start_file_promise_delivery(
        pb: NonNull<c_void>,
        owo_home: &std::path::Path,
        drop_point: (f64, f64),
        pre_staged: Vec<String>,
    ) -> bool {
        let (
            Ok(promise_cls),
            Ok(arr_cls),
            Ok(sel_arr_obj),
            Ok(sel_read_objs),
            Ok(sel_count),
            Ok(sel_obj_at),
            Ok(url_cls),
            Ok(sel_file_url_dir),
            Ok(dict_cls),
            Ok(sel_dict),
            Ok(queue_cls),
            Ok(sel_alloc),
            Ok(sel_init),
            Ok(sel_receive),
        ) = (
            get_class(c"NSFilePromiseReceiver"),
            get_class(c"NSArray"),
            get_sel(c"arrayWithObject:"),
            get_sel(c"readObjectsForClasses:options:"),
            get_sel(c"count"),
            get_sel(c"objectAtIndex:"),
            get_class(c"NSURL"),
            get_sel(c"fileURLWithPath:isDirectory:"),
            get_class(c"NSDictionary"),
            get_sel(c"dictionary"),
            get_class(c"NSOperationQueue"),
            get_sel(c"alloc"),
            get_sel(c"init"),
            get_sel(c"receivePromisedFilesAtDestination:options:operationQueue:reader:"),
        )
        else {
            return false;
        };
        // SAFETY: Main-thread `NSFilePromiseReceiver` extraction and non-blocking async delivery
        // onto a background `NSOperationQueue` (never waits synchronously inside `performDragOperation:`).
        unsafe {
            let Some(classes_arr) = msg_send!(arr_cls, sel_arr_obj, (promise_cls, NonNull<c_void>) => Option<NonNull<c_void>>)
            else {
                return false;
            };
            let Some(receivers) = msg_send!(
                pb,
                sel_read_objs,
                (classes_arr, NonNull<c_void>),
                (None, Option<NonNull<c_void>>) => Option<NonNull<c_void>>
            ) else {
                return false;
            };
            let count: usize = msg_send!(receivers, sel_count => usize);
            if count == 0 {
                return false;
            }
            let Some(empty_opts) = msg_send!(dict_cls, sel_dict => Option<NonNull<c_void>>) else {
                return false;
            };
            let Some(raw_q) = msg_send!(queue_cls, sel_alloc => Option<NonNull<c_void>>) else {
                return false;
            };
            let Some(q_ptr) = msg_send!(raw_q, sel_init => Option<NonNull<c_void>>) else {
                return false;
            };
            let op_queue = OwnedObjc::from_owned(q_ptr);

            let batch = Arc::new(PromiseBatch {
                owo_home: owo_home.to_path_buf(),
                drop_point,
                pre_staged,
                staged: Mutex::new(Vec::with_capacity(count)),
                promise_dirs: Mutex::new(Vec::with_capacity(count)),
                dispatched: AtomicBool::new(false),
            });

            let mut dispatched = false;
            for idx in 0..count {
                let Some(receiver) =
                    msg_send!(receivers, sel_obj_at, (idx, usize) => Option<NonNull<c_void>>)
                else {
                    continue;
                };
                let Ok(promise_dir) = prepare_promise_dir(owo_home) else {
                    continue;
                };
                let Ok(ns_dir) = rust_to_nsstring(&promise_dir.to_string_lossy()) else {
                    if let Err(err) = cleanup_promise_dir(owo_home, &promise_dir) {
                        eprintln!("owo-mux drop promise cleanup warning: {err}");
                    }
                    continue;
                };
                let Some(dest_url) = msg_send!(
                    url_cls,
                    sel_file_url_dir,
                    (ns_dir, NonNull<c_void>),
                    (1i8, i8) => Option<NonNull<c_void>>
                ) else {
                    if let Err(err) = cleanup_promise_dir(owo_home, &promise_dir) {
                        eprintln!("owo-mux drop promise cleanup warning: {err}");
                    }
                    continue;
                };
                if let Ok(mut dirs) = batch.promise_dirs.lock() {
                    dirs.push(promise_dir.clone());
                }
                let ctx = Arc::new(PromiseReceiverContext {
                    batch: Arc::clone(&batch),
                    promise_dir,
                });
                let mut block = PromiseReaderBlock {
                    isa: std::ptr::addr_of!(_NSConcreteStackBlock),
                    flags: BLOCK_HAS_COPY_DISPOSE,
                    reserved: 0,
                    invoke: promise_block_invoke,
                    descriptor: std::ptr::addr_of!(PROMISE_BLOCK_DESCRIPTOR),
                    ctx: Arc::as_ptr(&ctx),
                };
                msg_send!(
                    receiver,
                    sel_receive,
                    (dest_url, NonNull<c_void>),
                    (empty_opts, NonNull<c_void>),
                    (op_queue.as_non_null(), NonNull<c_void>),
                    (std::ptr::addr_of_mut!(block).cast::<c_void>(), *mut c_void) => ()
                );
                // Dropping `ctx` leaves refcount >= 1 if AppKit copied the block via
                // `promise_block_copy`; once all receivers finish, `PromiseBatch::drop` flushes
                // a single space-separated `LocalFiles` payload to the main queue.
                drop(ctx);
                dispatched = true;
                batch.dispatched.store(true, Ordering::Release);
            }
            dispatched
        }
    }

    fn build_supported_drag_types_array(include_legacy_filenames: bool) -> Option<NonNull<c_void>> {
        let (
            Ok(arr_cls),
            Ok(sel_arr_cap),
            Ok(sel_add_obj),
            Ok(sel_add_arr),
            Ok(t_file_url),
            Ok(t_png),
            Ok(t_tiff),
            Ok(t_url),
            Ok(t_text),
        ) = (
            get_class(c"NSMutableArray"),
            get_sel(c"arrayWithCapacity:"),
            get_sel(c"addObject:"),
            get_sel(c"addObjectsFromArray:"),
            rust_to_nsstring("public.file-url"),
            rust_to_nsstring("public.png"),
            rust_to_nsstring("public.tiff"),
            rust_to_nsstring("public.url"),
            rust_to_nsstring("public.utf8-plain-text"),
        )
        else {
            return None;
        };
        // SAFETY: Builds an autoreleased `NSMutableArray<NSPasteboardType>*` using only
        // static UTIs and `+[NSFilePromiseReceiver readableDraggedTypes]` (zero filesystem I/O).
        unsafe {
            let types_arr =
                msg_send!(arr_cls, sel_arr_cap, (10usize, usize) => Option<NonNull<c_void>>)?;
            msg_send!(types_arr, sel_add_obj, (t_file_url, NonNull<c_void>) => ());
            if include_legacy_filenames {
                if let Ok(t_filenames) = rust_to_nsstring("NSFilenamesPboardType") {
                    msg_send!(types_arr, sel_add_obj, (t_filenames, NonNull<c_void>) => ());
                }
            }
            if let (Ok(promise_cls), Ok(sel_readable)) = (
                get_class(c"NSFilePromiseReceiver"),
                get_sel(c"readableDraggedTypes"),
            ) {
                if let Some(promise_types) =
                    msg_send!(promise_cls, sel_readable => Option<NonNull<c_void>>)
                {
                    msg_send!(types_arr, sel_add_arr, (promise_types, NonNull<c_void>) => ());
                }
            }
            msg_send!(types_arr, sel_add_obj, (t_png, NonNull<c_void>) => ());
            msg_send!(types_arr, sel_add_obj, (t_tiff, NonNull<c_void>) => ());
            msg_send!(types_arr, sel_add_obj, (t_url, NonNull<c_void>) => ());
            msg_send!(types_arr, sel_add_obj, (t_text, NonNull<c_void>) => ());
            Some(types_arr)
        }
    }

    fn has_supported_drag_type(sender: NonNull<c_void>) -> bool {
        let Ok(sel_pb) = get_sel(c"draggingPasteboard") else {
            return false;
        };
        let Ok(sel_avail) = get_sel(c"availableTypeFromArray:") else {
            return false;
        };
        // SAFETY: Metadata-only pasteboard type check during drag hover; never resolves `NSURL`,
        // reads pasteboard image data, fulfills promises, or touches the filesystem / macOS TCC.
        unsafe {
            let Some(pb) = msg_send!(sender, sel_pb => Option<NonNull<c_void>>) else {
                return false;
            };
            let Some(types_arr) = build_supported_drag_types_array(true) else {
                return false;
            };
            msg_send!(pb, sel_avail, (types_arr, NonNull<c_void>) => Option<NonNull<c_void>>)
                .is_some()
        }
    }

    pub(super) fn is_remote_transfer_url(raw: &str) -> bool {
        raw.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .any(|line| {
                let Some((scheme, rest)) = line.split_once("://") else {
                    return false;
                };
                !rest.is_empty()
                    && matches!(
                        scheme.to_ascii_lowercase().as_str(),
                        "sftp" | "ssh" | "scp" | "rsync" | "ftp" | "ftps" | "smb" | "afp" | "nfs"
                    )
            })
    }

    fn extract_dragged_payload(
        sender: NonNull<c_void>,
        owo_home: Option<&std::path::Path>,
        drop_point: (f64, f64),
    ) -> Option<DropResolution> {
        let sel_pb = get_sel(c"draggingPasteboard").ok()?;
        // SAFETY: Main-thread AppKit dragging pasteboard access (called once in `performDragOperation:`).
        let pb = unsafe { msg_send!(sender, sel_pb => Option<NonNull<c_void>>) }?;
        let resolved_home = resolve_owo_home(owo_home).ok();

        // 1. Collect local file paths (`NSFilenamesPboardType`, per-item `public.file-url`, or
        // `file://` URLs in `public.url`) so all local/transient paths flow through one single
        // fail-closed staging path.
        let mut local_files = read_pasteboard_filenames(pb);
        if local_files.is_empty() {
            local_files = read_pasteboard_file_urls(pb);
        }
        let raw_url = if local_files.is_empty() {
            read_pasteboard_string(pb, "public.url")
        } else {
            None
        };
        if local_files.is_empty() {
            if let Some(ref url_text) = raw_url {
                let decoded_local = extract_file_url_paths(url_text);
                if !decoded_local.is_empty() {
                    local_files = decoded_local;
                }
            }
        }

        if !local_files.is_empty() {
            let has_transient = local_files
                .iter()
                .any(|p| is_transient_screenshot_path(std::path::Path::new(p)));
            if !has_transient {
                return resolve_dropped_payload(local_files, Vec::new(), None)
                    .map(DropResolution::Immediate);
            }
            let Some(ref home) = resolved_home else {
                eprintln!("owo-mux drop stage warning: unable to resolve OWO_HOME");
                return None;
            };
            let outcome = match stage_dropped_paths(
                home,
                &local_files,
                DropRetentionConfig::default(),
                || read_pasteboard_image_bytes(pb),
            ) {
                Ok(outcome) => outcome,
                Err(err) => {
                    eprintln!("owo-mux drop stage warning: {err}");
                    owo_mux::drop_stage::StageDropOutcome {
                        paths: Vec::new(),
                        unresolved_transients: 1,
                    }
                }
            };
            if outcome.unresolved_transients == 0 && !outcome.paths.is_empty() {
                return resolve_dropped_payload(outcome.paths, Vec::new(), None)
                    .map(DropResolution::Immediate);
            }
            if outcome.unresolved_transients > 0
                && start_file_promise_delivery(pb, home, drop_point, outcome.paths.clone())
            {
                return Some(DropResolution::PromisedAsync);
            }
            if !outcome.paths.is_empty() {
                return resolve_dropped_payload(outcome.paths, Vec::new(), None)
                    .map(DropResolution::Immediate);
            }
            return None;
        }

        // 2. Preserve remote file-transfer URLs (`sftp://`, `ssh://`, etc. from Transmit/Cyberduck/
        // ForkLift) ahead of generic `NSFilePromiseReceiver` so remote URL drags never hijack into
        // unexpected downloads.
        if let Some(ref url_text) = raw_url {
            if is_remote_transfer_url(url_text) {
                return resolve_dropped_payload(Vec::new(), vec![url_text.clone()], None)
                    .map(DropResolution::Immediate);
            }
        }

        // 3. Stage pasteboard `public.png` / `public.tiff` image bytes when no local paths exist.
        if let Some((bytes, ext)) = read_pasteboard_image_bytes(pb) {
            if let Some(ref home) = resolved_home {
                match stage_image_bytes(home, &bytes, ext, DropRetentionConfig::default()) {
                    Ok(staged) => {
                        return resolve_dropped_payload(
                            vec![staged.to_string_lossy().into_owned()],
                            Vec::new(),
                            None,
                        )
                        .map(DropResolution::Immediate);
                    }
                    Err(err) => {
                        eprintln!("owo-mux pasteboard image stage warning: {err}");
                    }
                }
            }
        }

        // 4. Fulfill `NSFilePromiseReceiver` asynchronously on a background `NSOperationQueue`.
        if let Some(ref home) = resolved_home {
            if start_file_promise_delivery(pb, home, drop_point, Vec::new()) {
                return Some(DropResolution::PromisedAsync);
            }
        }

        // 5. Remaining URLs (`https://`, etc.) and plain text (`public.utf8-plain-text`).
        let mut remote_urls = Vec::new();
        if let Some(url_text) = raw_url {
            if !url_text.trim().is_empty() {
                remote_urls.push(url_text);
            }
        }
        let plain_text = if remote_urls.is_empty() {
            read_pasteboard_string(pb, "public.utf8-plain-text")
        } else {
            None
        };

        resolve_dropped_payload(Vec::new(), remote_urls, plain_text).map(DropResolution::Immediate)
    }

    unsafe extern "C" fn view_wants_periodic_dragging_updates(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
    ) -> i8 {
        // Return NO so AppKit never sends periodic draggingUpdated: ticks while stationary.
        0
    }

    fn update_file_drag_hover(this: NonNull<c_void>, sender: NonNull<c_void>) -> usize {
        if !has_supported_drag_type(sender) {
            return NS_DRAG_OPERATION_NONE;
        }
        let pt = convert_dragging_point(this, sender).map(|p| (p.x, p.y));
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        if rt.set_file_drag_hover(true, pt, w, h) {
                            ui.sched.wake_for_dirty(&rt, false);
                        }
                    }
                }
            }
        }
        NS_DRAG_OPERATION_COPY
    }

    unsafe extern "C" fn view_dragging_entered(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        sender: Option<NonNull<c_void>>,
    ) -> usize {
        let _pool = AutoreleasePool::push();
        let Some(sender) = sender else {
            return NS_DRAG_OPERATION_NONE;
        };
        update_file_drag_hover(this, sender)
    }

    unsafe extern "C" fn view_dragging_updated(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        sender: Option<NonNull<c_void>>,
    ) -> usize {
        let _pool = AutoreleasePool::push();
        let Some(sender) = sender else {
            return NS_DRAG_OPERATION_NONE;
        };
        update_file_drag_hover(this, sender)
    }

    unsafe extern "C" fn view_dragging_exited(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _sender: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        if rt.set_file_drag_hover(false, None, w, h) {
                            ui.sched.wake_for_dirty(&rt, false);
                        }
                    }
                }
            }
        }
    }

    unsafe extern "C" fn view_perform_drag_operation(
        this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        sender: Option<NonNull<c_void>>,
    ) -> i8 {
        let _pool = AutoreleasePool::push();
        let Some(sender) = sender else {
            return 0;
        };
        let pt = convert_dragging_point(this, sender).unwrap_or(NSPoint { x: 0.0, y: 0.0 });
        let owo_home = ACTIVE_MUX_UI.get().and_then(|slot| {
            slot.lock()
                .ok()
                .and_then(|guard| guard.as_ref().and_then(|ui| ui.owo_home.clone()))
        });
        let resolution = extract_dragged_payload(sender, owo_home.as_deref(), (pt.x, pt.y));
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let (w, h) = ui.surface.logical_size();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        match resolution {
                            Some(DropResolution::Immediate(ref drop_payload))
                                if format_dropped_payload(drop_payload).is_some() =>
                            {
                                let _ = rt.handle_dropped_payload(drop_payload, (pt.x, pt.y), w, h);
                                ui.sched.wake_for_dirty(&rt, true);
                                return 1;
                            }
                            Some(DropResolution::PromisedAsync) => {
                                if rt.set_file_drag_hover(false, None, w, h) {
                                    ui.sched.wake_for_dirty(&rt, false);
                                }
                                return 1;
                            }
                            _ => {
                                if rt.set_file_drag_hover(false, None, w, h) {
                                    ui.sched.wake_for_dirty(&rt, false);
                                }
                                return 0;
                            }
                        }
                    }
                }
            }
        }
        0
    }

    unsafe extern "C" fn on_window_close(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        request_window_shutdown();
    }

    unsafe extern "C" fn on_window_become_key(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    set_ui_cursor_kind(ui, MuxCursorKind::Arrow, true);
                    if let Ok(mut rt) = ui.runtime.lock() {
                        if rt.on_window_focus() {
                            ui.sched.wake_for_dirty(&rt, false);
                        }
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_resign_key(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(ime) = IME_STATE.get() {
            if let Ok(mut guard) = ime.lock() {
                guard.marked_text.clear();
                guard.handled_keydown = false;
                guard.is_repeat = false;
            }
        }
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    set_ui_cursor_kind(ui, MuxCursorKind::Arrow, true);
                    if let Ok(mut rt) = ui.runtime.lock() {
                        if rt.on_window_blur() {
                            ui.sched.wake_for_dirty(&rt, false);
                        }
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_stage_telemetry_changed(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_will_miniaturize(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.miniaturizing = true;
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_did_deminiaturize(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.miniaturizing = false;
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_will_enter_full_screen(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.entering_fullscreen = true;
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_did_exit_or_fail_full_screen(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.entering_fullscreen = false;
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_did_change_backing_properties(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let _ = ui.surface.sync_bounds_and_scale();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        let _ = rt.sync_display_scale(ui.surface.backing_scale());
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_occlusion_changed(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let occ = ui.surface.query_occlusion();
                    let occluded = occ == WindowOcclusionState::Occluded;
                    let was_occluded = if let Ok(mut rt) = ui.runtime.lock() {
                        let prev = rt.pacer().is_occluded();
                        rt.pacer_mut().set_occluded(occluded);
                        prev
                    } else {
                        false
                    };
                    if occluded {
                        ui.sched.park_for_occlusion();
                        ui.surface.mark_gpu_resources_volatile();
                    } else {
                        let rebuilt = ui.surface.restore_gpu_resources_non_volatile();
                        ui.sched.resume_from_occlusion();
                        if rebuilt {
                            ui.sched.dirty = true;
                        }
                        if was_occluded
                            || rebuilt
                            || (ui.sched.timer.is_none()
                                && ui
                                    .sched
                                    .display_link
                                    .as_ref()
                                    .is_none_or(|dl| !dl.is_running()))
                        {
                            if let Ok(rt) = ui.runtime.lock() {
                                ui.sched.wake_for_dirty(&rt, false);
                            }
                        }
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_will_start_live_resize(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.sched.live_resizing = true;
                    ui.surface.set_presents_with_transaction(true);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_did_change_screen(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.display_hz = ui.surface.query_display_max_hz();
                    if let (Some(display_id), Some(ref dl)) =
                        (ui.surface.query_display_id(), &ui.sched.display_link)
                    {
                        dl.set_display(display_id);
                    }
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.pacer_mut().set_display_max_hz(ui.display_hz);
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_window_resize(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    let resized = ui.surface.sync_bounds_and_scale();
                    if resized {
                        ui.display_hz = ui.surface.query_display_max_hz();
                        let (w, h) = ui.surface.logical_size();
                        let live_scene = if let Ok(mut rt) = ui.runtime.lock() {
                            rt.pacer_mut().set_display_max_hz(ui.display_hz);
                            let (cols, rows) = rt.terminal_grid_for_current_state(w, h);
                            // Defer background-tab reflow out of live drag frames (`#350`).
                            if let Err(err) = rt.resize_active_local_terminal_grid(cols, rows) {
                                eprintln!("owo-mux live resize warning: {err}");
                            }
                            ui.sched.pending_resize = Some((cols, rows, Instant::now()));
                            if ui.sched.live_resizing {
                                let scale = ui.surface.backing_scale();
                                if rt.monitor_wire_inspector_open() {
                                    rt.set_mux_frame_stats(
                                        ui.surface
                                            .current_mux_frame_stats(ui.display_hz, ui.display_hz),
                                    );
                                }
                                match rt.build_scene(w, h, scale) {
                                    Ok((scene, _rects)) => Some(scene),
                                    Err(err) => {
                                        eprintln!("owo-mux live resize render warning: {err}");
                                        None
                                    }
                                }
                            } else {
                                ui.sched.wake_for_dirty(&rt, false);
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(mut scene) = live_scene {
                            // Present synchronously inside Apple's live-resize CATransaction with `runtime` unlocked.
                            if let Err(err) = ui.surface.present_scene(&mut scene) {
                                eprintln!("owo-mux live resize render warning: {err}");
                            }
                            ui.sched.dirty = false;
                        }
                    }
                    let has_external = ui
                        .runtime
                        .lock()
                        .ok()
                        .is_some_and(|rt| rt.has_external_views());
                    if !ui.sched.live_resizing || has_external {
                        sync_window_stage_telemetry(ui);
                    }
                }
            }
        }
    }

    unsafe extern "C" fn on_window_end_live_resize(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.sched.live_resizing = false;
                    ui.surface.set_presents_with_transaction(false);
                    set_ui_cursor_kind(ui, MuxCursorKind::Arrow, true);
                    let _ = ui.surface.sync_bounds_and_scale();
                    let (w, h) = ui.surface.logical_size();
                    if let Ok(mut rt) = ui.runtime.lock() {
                        ui.sched.pending_resize = None;
                        let (cols, rows) = rt.terminal_grid_for_current_state(w, h);
                        if let Err(err) = rt.resize_active_terminal(cols, rows) {
                            eprintln!("owo-mux end-live-resize warning: {err}");
                        }
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                    sync_window_stage_telemetry(ui);
                }
            }
        }
    }

    unsafe extern "C" fn on_workspace_did_wake(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.request_box_wake();
                        rt.on_display_woke();
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                }
            }
        }
    }

    unsafe extern "C" fn on_workspace_screens_did_sleep(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.on_display_slept();
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                    ui.surface.mark_gpu_resources_volatile();
                }
            }
        }
    }

    unsafe extern "C" fn on_workspace_screens_did_wake(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.on_display_woke();
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                }
            }
        }
    }

    unsafe extern "C" fn on_screen_did_lock(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.on_screen_locked();
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                    ui.surface.mark_gpu_resources_volatile();
                }
            }
        }
    }

    unsafe extern "C" fn on_screen_did_unlock(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if let Ok(mut rt) = ui.runtime.lock() {
                        rt.on_screen_unlocked();
                        ui.sched.wake_for_dirty(&rt, false);
                    }
                }
            }
        }
    }

    unsafe extern "C" fn on_frame_timer(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        timer: Option<NonNull<c_void>>,
    ) {
        run_frame_tick(timer);
    }

    fn finish_frame_schedule(
        sched: &mut FrameSchedule,
        rt: &MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>,
        display_hz: u32,
        fast_motion: bool,
        fun_ambient: FunAmbientState,
        has_blinking: bool,
    ) {
        let post_now = Instant::now();
        let post_demand = compute_frame_demand(
            rt.habitat_active(),
            display_hz,
            rt.reduce_motion(),
            rt.minigame_active() || fast_motion,
            fun_ambient,
            has_blinking,
            sched.dirty,
        );
        let driver = rt.pacer().select_present_driver(
            sched.now_ns(),
            post_demand,
            PresentWakeContext {
                pty_burst_active: sched.is_pty_burst_active(post_now),
                pending_resize_ms: sched.pending_resize_remaining_ms(post_now),
                has_pending_chords: rt.has_pending_chords(),
                live_resizing: sched.live_resizing,
                pty_fd_wakeup_armed: sched.pty_fd_wakeup_armed(),
            },
        );
        // Only re-arm EV_DISPATCH when leaving CVDisplayLink (Parked/OneShotTimer)
        // so sustained PTY bursts pace to vblank without spinning kqueue.
        sched.sync_pty_fds(rt, !matches!(driver, PresentDriver::DisplayLink));
        sched.apply_present_driver(driver, true);
    }

    fn run_frame_tick(fired_timer: Option<NonNull<c_void>>) {
        let _pool = AutoreleasePool::push();
        let should_stop = ACTIVE_MUX_UI
            .get()
            .and_then(|slot| slot.lock().ok())
            .is_some_and(|g| {
                g.as_ref()
                    .is_some_and(|ui| ui.shutdown.load(Ordering::Acquire))
            });
        if should_stop {
            request_window_shutdown();
            return;
        }
        let mut reload_triggered = false;
        let mut external_activate_pid: Option<u32> = None;
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    // Release our reference to a fired non-repeating one-shot timer.
                    if let Some(fired) = fired_timer {
                        if ui
                            .sched
                            .timer
                            .as_ref()
                            .is_some_and(|current| fired == current.as_non_null())
                        {
                            ui.sched.timer = None;
                            ui.sched.timer_fire_at = None;
                        }
                    }

                    let occ = ui.surface.query_occlusion();
                    let occluded = occ == WindowOcclusionState::Occluded;
                    if occluded {
                        if let Ok(mut rt) = ui.runtime.lock() {
                            rt.pacer_mut().set_occluded(true);
                        }
                        ui.sched.park_for_occlusion();
                        ui.surface.mark_gpu_resources_volatile();
                        return;
                    }

                    let resized = ui.surface.sync_bounds_and_scale();
                    let (w, h) = ui.surface.logical_size();
                    let now_ns = ui.sched.now_ns();
                    let pending_present = if let Ok(mut rt) = ui.runtime.lock() {
                        for effect in rt.collect_host_effects().host {
                            match effect {
                                HostEffect::ClipboardCopy { text } => {
                                    let _ = write_clipboard_string(&text);
                                }
                                HostEffect::ActivateExternalApp { pid } => {
                                    external_activate_pid = Some(pid);
                                }
                                HostEffect::HyperlinkOpen {
                                    url,
                                    row,
                                    column,
                                    session,
                                } => {
                                    if let Some(request) =
                                        rt.link_request_for_open(row, column, session, url)
                                    {
                                        if let Err(err) = std::thread::Builder::new()
                                            .name("mux-link".into())
                                            .spawn(move || {
                                                if let Err(err) = request() {
                                                    eprintln!("owo-mux link unavailable: {err}")
                                                }
                                            })
                                        {
                                            eprintln!("owo-mux link worker unavailable: {err}")
                                        }
                                    }
                                }
                                HostEffect::ReloadBinary => {
                                    reload_triggered = apply_refresh_request(
                                        &ui.binary_watch,
                                        &mut ui.reload_target,
                                        &mut ui.sched.dirty,
                                        &mut rt,
                                        w,
                                        h,
                                        RefreshRequest::ForceBinaryReload,
                                    );
                                }
                                HostEffect::LiveRefresh => {
                                    reload_triggered = apply_refresh_request(
                                        &ui.binary_watch,
                                        &mut ui.reload_target,
                                        &mut ui.sched.dirty,
                                        &mut rt,
                                        w,
                                        h,
                                        RefreshRequest::LiveRefresh,
                                    );
                                }
                                HostEffect::TerminalGridResize { .. }
                                | HostEffect::Shutdown
                                | HostEffect::AudioCue { .. }
                                | HostEffect::Caffeine { .. }
                                | HostEffect::PresentScene => {}
                            }
                        }
                        if reload_triggered {
                            None
                        } else {
                            let now_ms = rt.now_ms();
                            if rt.poll_pending_chords(now_ms) {
                                ui.sched.dirty = true;
                            }
                            let fast_motion = rt.tick_animations(now_ms);
                            if rt.take_animation_dirty() {
                                ui.sched.dirty = true;
                            }
                            if resized {
                                ui.display_hz = ui.surface.query_display_max_hz();
                                rt.pacer_mut().set_display_max_hz(ui.display_hz);
                                let _ = rt.sync_display_scale(ui.surface.scale);
                                let (cols, rows) = rt.terminal_grid_for_current_state(w, h);
                                if let Err(err) = rt.resize_active_local_terminal_grid(cols, rows) {
                                    eprintln!("owo-mux tick resize warning: {err}");
                                }
                                ui.sched.pending_resize = Some((cols, rows, Instant::now()));
                                ui.sched.dirty = true;
                            }
                            if let Some((cols, rows, at)) = ui.sched.pending_resize {
                                if !ui.sched.live_resizing
                                    && at.elapsed() >= Duration::from_millis(RESIZE_DEBOUNCE_MS)
                                {
                                    ui.sched.pending_resize = None;
                                    if let Err(err) = rt.resize_active_terminal(cols, rows) {
                                        eprintln!("owo-mux debounced resize warning: {err}");
                                    }
                                    ui.sched.dirty = true;
                                }
                            }
                            let was_attached = rt.terminal_is_attached() || rt.terminal_is_pooled();
                            match rt.poll_terminal_result() {
                                Ok(res) => {
                                    if res.active_bytes > 0 {
                                        rt.record_cursor_activity(now_ms);
                                        ui.sched.dirty = true;
                                        ui.sched.last_activity_at = Some(Instant::now());
                                    } else if res.status_changed
                                        || rt.terminal_is_attached() != was_attached
                                    {
                                        // Discrete status/title/attach repaint without waking 120 Hz CVDisplayLink burst.
                                        ui.sched.dirty = true;
                                    }
                                }
                                Err(_) => {
                                    if rt.terminal_is_attached() != was_attached {
                                        ui.sched.dirty = true;
                                    }
                                }
                            }
                            if rt.poll_live_data() {
                                ui.sched.dirty = true;
                            }

                            rt.pacer_mut().set_occluded(false);
                            let fun_ambient = resolve_fun_ambient_state(&rt, now_ms);
                            let has_blinking =
                                rt.has_blinking_status_pip() || rt.has_blinking_terminal_cursor();
                            let ambient_enabled = rt.habitat_active();
                            let demand = compute_frame_demand(
                                ambient_enabled,
                                ui.display_hz,
                                rt.reduce_motion(),
                                rt.minigame_active() || fast_motion,
                                fun_ambient,
                                has_blinking,
                                ui.sched.dirty,
                            );
                            // Always poll the pacer (never short-circuit on `ui.sched.dirty`) so
                            // `finish_frame()` records accurate deadlines and metrics.
                            let action = rt.pacer_mut().poll_frame(now_ns, demand);
                            if matches!(action, FrameAction::RenderNow { .. }) {
                                let scale = ui.surface.backing_scale();
                                if rt.monitor_wire_inspector_open() {
                                    // Brief ~320ms Screensaver poof/hop bursts cannot fill a 1.0s
                                    // 60 FPS rolling window; keep them in calm demand-paced mode.
                                    let calm_ambient = match fun_ambient {
                                        FunAmbientState::ScreensaverBurst => {
                                            FunAmbientState::ScreensaverRoam
                                        }
                                        other => other,
                                    };
                                    let steady_demand =
                                        if matches!(demand, ActivityDemand::DiscreteDirty)
                                            || matches!(
                                                fun_ambient,
                                                FunAmbientState::ScreensaverBurst
                                            )
                                        {
                                            compute_frame_demand(
                                                ambient_enabled,
                                                ui.display_hz,
                                                rt.reduce_motion(),
                                                false,
                                                calm_ambient,
                                                has_blinking,
                                                false,
                                            )
                                        } else {
                                            demand
                                        };
                                    let target_hz = rt.pacer().effective_target_hz(steady_demand);
                                    rt.set_mux_frame_stats(
                                        ui.surface
                                            .current_mux_frame_stats(ui.display_hz, target_hz),
                                    );
                                }
                                match rt.build_scene(w, h, scale) {
                                    Ok((scene, _rects)) => Some((scene, fast_motion)),
                                    Err(err) => {
                                        eprintln!("owo-mux tick render warning: {err}");
                                        ui.sched.dirty = false;
                                        let _missed_deadline =
                                            rt.pacer_mut().finish_frame(ui.sched.now_ns());
                                        finish_frame_schedule(
                                            &mut ui.sched,
                                            &rt,
                                            ui.display_hz,
                                            fast_motion,
                                            fun_ambient,
                                            has_blinking,
                                        );
                                        None
                                    }
                                }
                            } else {
                                finish_frame_schedule(
                                    &mut ui.sched,
                                    &rt,
                                    ui.display_hz,
                                    fast_motion,
                                    fun_ambient,
                                    has_blinking,
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    // Keep `ui.runtime` unlocked across Metal drawable acquisition so `owod`/`caffeine` never stall.
                    if let Some((mut scene, fast_motion)) = pending_present {
                        if let Err(err) = ui.surface.present_scene(&mut scene) {
                            eprintln!("owo-mux tick render warning: {err}");
                        }
                        let finished_ns = ui.sched.now_ns();
                        ui.sched.dirty = false;
                        if let Ok(mut rt) = ui.runtime.lock() {
                            let _missed_deadline = rt.pacer_mut().finish_frame(finished_ns);
                            let post_now_ms = rt.now_ms();
                            let fun_ambient = resolve_fun_ambient_state(&rt, post_now_ms);
                            let has_blinking =
                                rt.has_blinking_status_pip() || rt.has_blinking_terminal_cursor();
                            finish_frame_schedule(
                                &mut ui.sched,
                                &rt,
                                ui.display_hz,
                                fast_motion,
                                fun_ambient,
                                has_blinking,
                            );
                        }
                    }
                }
            }
        }
        if let Some(ext_pid) = external_activate_pid {
            let _ = activate_external_app_pid(ext_pid);
        }
        if reload_triggered {
            request_window_shutdown();
        }
    }

    fn ensure_target_class() -> Result<NonNull<c_void>, RenderError> {
        let cached = MUX_TARGET_CLS.get_or_init(|| {
            let root = get_class(c"NSObject").map_err(|e| e.to_string())?;
            let cls = unsafe { objc_allocateClassPair(root, c"OwoMuxWindowTarget".as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair(OwoMuxWindowTarget) failed".to_owned())?;
            add_objc_method(
                cls,
                c"onFrameTimer:",
                on_frame_timer as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowWillClose:",
                on_window_close as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowWillStartLiveResize:",
                on_window_will_start_live_resize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidResize:",
                on_window_resize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidMove:",
                on_stage_telemetry_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowWillMiniaturize:",
                on_window_will_miniaturize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidMiniaturize:",
                on_window_will_miniaturize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidDeminiaturize:",
                on_window_did_deminiaturize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowWillEnterFullScreen:",
                on_window_will_enter_full_screen as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidEnterFullScreen:",
                on_window_will_enter_full_screen as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidFailToEnterFullScreen:",
                on_window_did_exit_or_fail_full_screen as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidExitFullScreen:",
                on_window_did_exit_or_fail_full_screen as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidChangeBackingProperties:",
                on_window_did_change_backing_properties as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidEndLiveResize:",
                on_window_end_live_resize as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidChangeScreen:",
                on_window_did_change_screen as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidBecomeKey:",
                on_window_become_key as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidResignKey:",
                on_window_resign_key as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"windowDidChangeOcclusionState:",
                on_window_occlusion_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"workspaceDidWake:",
                on_workspace_did_wake as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"workspaceActiveSpaceDidChange:",
                on_stage_telemetry_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"workspaceDidActivateApplication:",
                on_stage_telemetry_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"applicationDidHide:",
                on_stage_telemetry_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"applicationDidUnhide:",
                on_stage_telemetry_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"workspaceScreensDidSleep:",
                on_workspace_screens_did_sleep as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"workspaceScreensDidWake:",
                on_workspace_screens_did_wake as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"screenDidLock:",
                on_screen_did_lock as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"screenDidUnlock:",
                on_screen_did_unlock as *const c_void,
                c"v@:@",
            )?;
            // SAFETY: Class pair allocated above with all methods registered cleanly.
            unsafe { objc_registerClassPair(cls) };
            Ok(cls.as_ptr() as usize)
        });
        match cached {
            Ok(raw) => NonNull::new(*raw as *mut c_void)
                .ok_or_else(|| RenderError::CommandExecution("null target class".into())),
            Err(msg) => Err(RenderError::CommandExecution(msg.clone())),
        }
    }

    fn ensure_view_class() -> Result<NonNull<c_void>, RenderError> {
        let cached = MUX_VIEW_CLS.get_or_init(|| {
            let root = get_class(c"NSView").map_err(|e| e.to_string())?;
            let cls = unsafe { objc_allocateClassPair(root, c"OwoMuxView".as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair(OwoMuxView) failed".to_owned())?;
            add_objc_method(
                cls,
                c"acceptsFirstResponder",
                view_accepts_first_responder as *const c_void,
                c"c@:",
            )?;
            add_objc_method(
                cls,
                c"acceptsFirstMouse:",
                view_accepts_first_mouse as *const c_void,
                c"c@:@",
            )?;
            add_objc_method(
                cls,
                c"performKeyEquivalent:",
                view_perform_key_equivalent as *const c_void,
                c"c@:@",
            )?;
            add_objc_method(cls, c"keyDown:", view_key_down as *const c_void, c"v@:@")?;
            add_objc_method(cls, c"keyUp:", view_key_up as *const c_void, c"v@:@")?;
            add_objc_method(
                cls,
                c"flagsChanged:",
                view_flags_changed as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"mouseDown:",
                view_mouse_down as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"rightMouseDown:",
                view_right_mouse_down as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"rightMouseDragged:",
                view_right_mouse_dragged as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"rightMouseUp:",
                view_right_mouse_up as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"otherMouseDown:",
                view_other_mouse_down as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"otherMouseDragged:",
                view_other_mouse_dragged as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"otherMouseUp:",
                view_other_mouse_up as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"insertText:replacementRange:",
                view_insert_text as *const c_void,
                c"v@:@{_NSRange=QQ}",
            )?;
            add_objc_method(
                cls,
                c"setMarkedText:selectedRange:replacementRange:",
                view_set_marked_text as *const c_void,
                c"v@:@{_NSRange=QQ}{_NSRange=QQ}",
            )?;
            add_objc_method(
                cls,
                c"unmarkText",
                view_unmark_text as *const c_void,
                c"v@:",
            )?;
            add_objc_method(
                cls,
                c"hasMarkedText",
                view_has_marked_text as *const c_void,
                c"c@:",
            )?;
            add_objc_method(
                cls,
                c"markedRange",
                view_marked_range as *const c_void,
                c"{_NSRange=QQ}@:",
            )?;
            add_objc_method(
                cls,
                c"selectedRange",
                view_selected_range as *const c_void,
                c"{_NSRange=QQ}@:",
            )?;
            add_objc_method(
                cls,
                c"attributedSubstringForProposedRange:actualRange:",
                view_attributed_substring as *const c_void,
                c"@@:{_NSRange=QQ}^{_NSRange=QQ}",
            )?;
            add_objc_method(
                cls,
                c"validAttributesForMarkedText",
                view_valid_attributes_for_marked_text as *const c_void,
                c"@@:",
            )?;
            add_objc_method(
                cls,
                c"firstRectForCharacterRange:actualRange:",
                view_first_rect_for_character_range as *const c_void,
                c"{_NSRect={_NSPoint=dd}{_NSSize=dd}}@:{_NSRange=QQ}^{_NSRange=QQ}",
            )?;
            add_objc_method(
                cls,
                c"characterIndexForPoint:",
                view_character_index_for_point as *const c_void,
                c"Q@:{_NSPoint=dd}",
            )?;
            add_objc_method(
                cls,
                c"doCommandBySelector:",
                view_do_command_by_selector as *const c_void,
                c"v@::",
            )?;
            // SAFETY: Declare NSTextInputClient protocol conformance when loaded by AppKit.
            unsafe {
                if let Some(proto) = objc_getProtocol(c"NSTextInputClient".as_ptr()) {
                    let _ = class_addProtocol(cls, proto);
                }
            }
            add_objc_method(
                cls,
                c"mouseMoved:",
                view_mouse_moved as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"mouseEntered:",
                view_mouse_entered as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"cursorUpdate:",
                view_cursor_update as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"mouseExited:",
                view_mouse_exited as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"mouseDragged:",
                view_mouse_dragged as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(cls, c"mouseUp:", view_mouse_up as *const c_void, c"v@:@")?;
            add_objc_method(
                cls,
                c"scrollWheel:",
                view_scroll_wheel as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"wantsPeriodicDraggingUpdates",
                view_wants_periodic_dragging_updates as *const c_void,
                c"c@:",
            )?;
            add_objc_method(
                cls,
                c"draggingEntered:",
                view_dragging_entered as *const c_void,
                c"Q@:@",
            )?;
            add_objc_method(
                cls,
                c"draggingUpdated:",
                view_dragging_updated as *const c_void,
                c"Q@:@",
            )?;
            add_objc_method(
                cls,
                c"draggingExited:",
                view_dragging_exited as *const c_void,
                c"v@:@",
            )?;
            add_objc_method(
                cls,
                c"performDragOperation:",
                view_perform_drag_operation as *const c_void,
                c"c@:@",
            )?;
            // SAFETY: Class pair allocated above with all methods registered cleanly.
            unsafe { objc_registerClassPair(cls) };
            Ok(cls.as_ptr() as usize)
        });
        match cached {
            Ok(raw) => NonNull::new(*raw as *mut c_void)
                .ok_or_else(|| RenderError::CommandExecution("null OwoMuxView class".into())),
            Err(msg) => Err(RenderError::CommandExecution(msg.clone())),
        }
    }

    #[cfg(test)]
    pub(super) fn view_class_registers_right_mouse_down() -> Result<bool, RenderError> {
        let cls = ensure_view_class()?;
        let sel = get_sel(c"rightMouseDown:")?;
        // SAFETY: `cls` is registered by `ensure_view_class` and `sel` is a valid Objective-C selector.
        let imp = unsafe { class_getMethodImplementation(cls, sel) };
        Ok(imp == view_right_mouse_down as *const c_void)
    }

    #[cfg(test)]
    pub(super) fn view_class_registers_accepts_first_mouse() -> Result<bool, RenderError> {
        let cls = ensure_view_class()?;
        let sel = get_sel(c"acceptsFirstMouse:")?;
        // SAFETY: `cls` is registered by `ensure_view_class` and `sel` is a valid Objective-C selector.
        let imp = unsafe { class_getMethodImplementation(cls, sel) };
        Ok(imp == view_accepts_first_mouse as *const c_void
            && unsafe { view_accepts_first_mouse(cls, sel, None) } == 1)
    }

    #[cfg(test)]
    pub(super) fn view_class_registers_ime_and_mouse_selectors() -> Result<bool, RenderError> {
        let cls = ensure_view_class()?;
        let pairs: &[(&CStr, *const c_void)] = &[
            (
                c"insertText:replacementRange:",
                view_insert_text as *const c_void,
            ),
            (
                c"setMarkedText:selectedRange:replacementRange:",
                view_set_marked_text as *const c_void,
            ),
            (c"unmarkText", view_unmark_text as *const c_void),
            (c"hasMarkedText", view_has_marked_text as *const c_void),
            (c"otherMouseDown:", view_other_mouse_down as *const c_void),
            (c"rightMouseUp:", view_right_mouse_up as *const c_void),
            (c"mouseEntered:", view_mouse_entered as *const c_void),
            (c"cursorUpdate:", view_cursor_update as *const c_void),
        ];
        for (name, expected_imp) in pairs {
            let sel = get_sel(name)?;
            // SAFETY: `cls` is registered by `ensure_view_class` and `sel` is a valid Objective-C selector.
            let imp = unsafe { class_getMethodImplementation(cls, sel) };
            if imp != *expected_imp {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn view_class_disables_periodic_dragging_updates() -> Result<bool, RenderError> {
        let cls = ensure_view_class()?;
        let sel = get_sel(c"wantsPeriodicDraggingUpdates")?;
        // SAFETY: `cls` is registered by `ensure_view_class` and `sel` is a valid ObjC selector.
        let imp = unsafe { class_getMethodImplementation(cls, sel) };
        Ok(imp == view_wants_periodic_dragging_updates as *const c_void
            && unsafe { view_wants_periodic_dragging_updates(cls, sel) } == 0)
    }

    #[cfg(test)]
    pub(super) fn supported_drag_type_names() -> Vec<String> {
        let _pool = AutoreleasePool::push();
        let Some(types_arr) = build_supported_drag_types_array(false) else {
            return Vec::new();
        };
        let (Ok(sel_count), Ok(sel_obj_at)) = (get_sel(c"count"), get_sel(c"objectAtIndex:"))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // SAFETY: `types_arr` is a valid autoreleased `NSMutableArray<NSString*>*`.
        unsafe {
            let count: usize = msg_send!(types_arr, sel_count => usize);
            for idx in 0..count {
                if let Some(item) =
                    msg_send!(types_arr, sel_obj_at, (idx, usize) => Option<NonNull<c_void>>)
                {
                    if let Some(name) = nsstring_to_rust(item) {
                        out.push(name);
                    }
                }
            }
        }
        out
    }

    #[cfg(test)]
    pub(super) fn verify_promise_block_copy_and_dispose(
        owo_home: &std::path::Path,
    ) -> Result<bool, RenderError> {
        let _pool = AutoreleasePool::push();
        let promise_dir_1 = prepare_promise_dir(owo_home)?;
        let promise_dir_2 = prepare_promise_dir(owo_home)?;
        assert!(promise_dir_1.is_dir() && promise_dir_2.is_dir());
        let batch = Arc::new(PromiseBatch {
            owo_home: owo_home.to_path_buf(),
            drop_point: (100.0, 100.0),
            pre_staged: Vec::new(),
            staged: Mutex::new(Vec::new()),
            promise_dirs: Mutex::new(vec![promise_dir_1.clone(), promise_dir_2.clone()]),
            dispatched: AtomicBool::new(true),
        });
        let ctx1 = Arc::new(PromiseReceiverContext {
            batch: Arc::clone(&batch),
            promise_dir: promise_dir_1.clone(),
        });
        let ctx2 = Arc::new(PromiseReceiverContext {
            batch: Arc::clone(&batch),
            promise_dir: promise_dir_2.clone(),
        });
        drop(batch);
        let blk1 = PromiseReaderBlock {
            isa: std::ptr::addr_of!(_NSConcreteStackBlock),
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: promise_block_invoke,
            descriptor: std::ptr::addr_of!(PROMISE_BLOCK_DESCRIPTOR),
            ctx: Arc::as_ptr(&ctx1),
        };
        let blk2 = PromiseReaderBlock {
            isa: std::ptr::addr_of!(_NSConcreteStackBlock),
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: promise_block_invoke,
            descriptor: std::ptr::addr_of!(PROMISE_BLOCK_DESCRIPTOR),
            ctx: Arc::as_ptr(&ctx2),
        };
        // SAFETY: Copies both stack blocks to heap via Objective-C Blocks runtime, drops stack
        // `Arc`s, invokes with nil args, and releases both blocks so `PromiseBatch::drop` cleans
        // up both promise directories only after the final receiver finishes.
        unsafe {
            let heap1 = _Block_copy(std::ptr::addr_of!(blk1).cast());
            let heap2 = _Block_copy(std::ptr::addr_of!(blk2).cast());
            assert!(!heap1.is_null() && !heap2.is_null());
            assert_eq!(Arc::strong_count(&ctx1), 2);
            assert_eq!(Arc::strong_count(&ctx2), 2);
            drop(ctx1);
            drop(ctx2);
            promise_block_invoke(heap1, None, None);
            _Block_release(heap1);
            assert!(
                promise_dir_1.is_dir() && promise_dir_2.is_dir(),
                "batch cleanup must wait until final promise block disposes"
            );
            promise_block_invoke(heap2, None, None);
            _Block_release(heap2);
        }
        Ok(!promise_dir_1.exists() && !promise_dir_2.exists())
    }

    #[cfg(test)]
    pub(super) fn verify_tiff_to_png_conversion() -> Result<bool, RenderError> {
        let _pool = AutoreleasePool::push();
        let tiny_png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, b'\xB4', 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        let data_cls = get_class(c"NSData")?;
        let sel_data_bytes = get_sel(c"dataWithBytes:length:")?;
        let rep_cls = get_class(c"NSBitmapImageRep")?;
        let sel_rep = get_sel(c"imageRepWithData:")?;
        let sel_tiff = get_sel(c"TIFFRepresentation")?;
        // SAFETY: Roundtrips a 1x1 PNG -> NSBitmapImageRep -> TIFF NSData -> convert_tiff_nsdata_to_png.
        let png_out = unsafe {
            let png_ns = msg_send!(
                data_cls,
                sel_data_bytes,
                (tiny_png.as_ptr().cast::<c_void>(), *const c_void),
                (tiny_png.len(), usize) => Option<NonNull<c_void>>
            )
            .ok_or_else(|| RenderError::CommandExecution("NSData init nil".into()))?;
            let rep = msg_send!(
                rep_cls,
                sel_rep,
                (png_ns, NonNull<c_void>) => Option<NonNull<c_void>>
            )
            .ok_or_else(|| RenderError::CommandExecution("NSBitmapImageRep nil".into()))?;
            let tiff_ns = msg_send!(rep, sel_tiff => Option<NonNull<c_void>>)
                .ok_or_else(|| RenderError::CommandExecution("TIFFRepresentation nil".into()))?;
            convert_tiff_nsdata_to_png(tiff_ns)
        };
        Ok(png_out
            .as_deref()
            .is_some_and(|b| b.starts_with(b"\x89PNG\r\n\x1a\n")))
    }

    #[cfg(test)]
    pub(super) fn target_class_registers_occlusion_selector() -> Result<bool, RenderError> {
        let cls = ensure_target_class()?;
        let sel = get_sel(c"windowDidChangeOcclusionState:")?;
        // SAFETY: `cls` is registered by `ensure_target_class` and `sel` is a valid ObjC selector.
        let imp = unsafe { class_getMethodImplementation(cls, sel) };
        Ok(imp == on_window_occlusion_changed as *const c_void)
    }

    #[cfg(test)]
    pub(super) fn target_class_registers_wake_selector() -> Result<bool, RenderError> {
        let cls = ensure_target_class()?;
        let sel = get_sel(c"workspaceDidWake:")?;
        // SAFETY: `cls` is registered by `ensure_target_class` and `sel` is a valid ObjC selector.
        let imp = unsafe { class_getMethodImplementation(cls, sel) };
        Ok(imp == on_workspace_did_wake as *const c_void)
    }

    #[cfg(test)]
    pub(super) fn target_class_registers_live_resize_and_screen_selectors(
    ) -> Result<bool, RenderError> {
        let cls = ensure_target_class()?;
        let sel_start = get_sel(c"windowWillStartLiveResize:")?;
        let sel_end = get_sel(c"windowDidEndLiveResize:")?;
        let sel_screen = get_sel(c"windowDidChangeScreen:")?;
        // SAFETY: `cls` is registered by `ensure_target_class` and selectors are valid ObjC selectors.
        let ok_start = unsafe { class_getMethodImplementation(cls, sel_start) }
            == on_window_will_start_live_resize as *const c_void;
        let ok_end = unsafe { class_getMethodImplementation(cls, sel_end) }
            == on_window_end_live_resize as *const c_void;
        let ok_screen = unsafe { class_getMethodImplementation(cls, sel_screen) }
            == on_window_did_change_screen as *const c_void;
        Ok(ok_start && ok_end && ok_screen)
    }

    #[cfg(test)]
    pub(super) fn target_class_registers_screensaver_power_selectors() -> Result<bool, RenderError>
    {
        let cls = ensure_target_class()?;
        let pairs: &[(&CStr, *const c_void)] = &[
            (
                c"workspaceScreensDidSleep:",
                on_workspace_screens_did_sleep as *const c_void,
            ),
            (
                c"workspaceScreensDidWake:",
                on_workspace_screens_did_wake as *const c_void,
            ),
            (c"screenDidLock:", on_screen_did_lock as *const c_void),
            (c"screenDidUnlock:", on_screen_did_unlock as *const c_void),
        ];
        for (name, expected_imp) in pairs {
            let sel = get_sel(name)?;
            // SAFETY: `cls` is registered by `ensure_target_class` and selectors are valid ObjC selectors.
            if unsafe { class_getMethodImplementation(cls, sel) } != *expected_imp {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn target_class_registers_stage_and_workspace_selectors() -> Result<bool, RenderError>
    {
        let cls = ensure_target_class()?;
        let pairs: &[(&CStr, *const c_void)] = &[
            (
                c"windowDidMove:",
                on_stage_telemetry_changed as *const c_void,
            ),
            (
                c"windowWillMiniaturize:",
                on_window_will_miniaturize as *const c_void,
            ),
            (
                c"windowDidMiniaturize:",
                on_window_will_miniaturize as *const c_void,
            ),
            (
                c"windowDidDeminiaturize:",
                on_window_did_deminiaturize as *const c_void,
            ),
            (
                c"windowWillEnterFullScreen:",
                on_window_will_enter_full_screen as *const c_void,
            ),
            (
                c"windowDidEnterFullScreen:",
                on_window_will_enter_full_screen as *const c_void,
            ),
            (
                c"windowDidFailToEnterFullScreen:",
                on_window_did_exit_or_fail_full_screen as *const c_void,
            ),
            (
                c"windowDidExitFullScreen:",
                on_window_did_exit_or_fail_full_screen as *const c_void,
            ),
            (
                c"windowDidChangeBackingProperties:",
                on_window_did_change_backing_properties as *const c_void,
            ),
            (
                c"workspaceActiveSpaceDidChange:",
                on_stage_telemetry_changed as *const c_void,
            ),
            (
                c"workspaceDidActivateApplication:",
                on_stage_telemetry_changed as *const c_void,
            ),
            (
                c"applicationDidHide:",
                on_stage_telemetry_changed as *const c_void,
            ),
            (
                c"applicationDidUnhide:",
                on_stage_telemetry_changed as *const c_void,
            ),
        ];
        for (name, expected_imp) in pairs {
            let sel = get_sel(name)?;
            // SAFETY: `cls` is registered by `ensure_target_class` and selectors are valid ObjC selectors.
            if unsafe { class_getMethodImplementation(cls, sel) } != *expected_imp {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// RAII guard unregistering `target` from `notif_center` before `target` drops.
    struct WorkspaceWakeObserverGuard {
        notif_center: OwnedObjc,
        target: NonNull<c_void>,
        sel_remove: NonNull<c_void>,
    }

    impl Drop for WorkspaceWakeObserverGuard {
        fn drop(&mut self) {
            // SAFETY: Removes `target` from `self.notif_center` before `target` drops.
            unsafe {
                msg_send!(
                    self.notif_center.as_non_null(),
                    self.sel_remove,
                    (self.target, NonNull<c_void>) => ()
                );
            }
        }
    }

    fn add_notification_observers(
        notif_center: NonNull<c_void>,
        target: NonNull<c_void>,
        pairs: &[(&str, &CStr)],
    ) -> Result<(), RenderError> {
        let sel_add = get_sel(c"addObserver:selector:name:object:")?;
        for &(notif_name, sel_name) in pairs {
            let sel = get_sel(sel_name)?;
            let name = rust_to_nsstring(notif_name)?;
            // SAFETY: `target` implements `sel_name` and is unregistered by `WorkspaceWakeObserverGuard`.
            unsafe {
                msg_send!(
                    notif_center,
                    sel_add,
                    (target, NonNull<c_void>),
                    (sel, NonNull<c_void>),
                    (name, NonNull<c_void>),
                    (None, Option<NonNull<c_void>>) => ()
                );
            }
        }
        Ok(())
    }

    fn register_workspace_wake_observer(
        target: NonNull<c_void>,
    ) -> Result<WorkspaceWakeObserverGuard, RenderError> {
        let ws_cls = get_class(c"NSWorkspace")?;
        let sel_shared = get_sel(c"sharedWorkspace")?;
        let sel_nc = get_sel(c"notificationCenter")?;
        let sel_remove = get_sel(c"removeObserver:")?;
        // SAFETY: Standard AppKit singleton `[[NSWorkspace sharedWorkspace] notificationCenter]`.
        let ws = unsafe { msg_send!(ws_cls, sel_shared => Option<NonNull<c_void>>) }.ok_or_else(
            || RenderError::CommandExecution("NSWorkspace sharedWorkspace nil".into()),
        )?;
        let nc_raw =
            unsafe { msg_send!(ws, sel_nc => Option<NonNull<c_void>>) }.ok_or_else(|| {
                RenderError::CommandExecution("NSWorkspace notificationCenter nil".into())
            })?;
        let notif_center = OwnedObjc::retain(nc_raw).ok_or_else(|| {
            RenderError::CommandExecution("retain NSWorkspace notificationCenter failed".into())
        })?;
        add_notification_observers(
            notif_center.as_non_null(),
            target,
            &[
                ("NSWorkspaceDidWakeNotification", c"workspaceDidWake:"),
                (
                    "NSWorkspaceScreensDidSleepNotification",
                    c"workspaceScreensDidSleep:",
                ),
                (
                    "NSWorkspaceWillSleepNotification",
                    c"workspaceScreensDidSleep:",
                ),
                (
                    "NSWorkspaceScreensDidWakeNotification",
                    c"workspaceScreensDidWake:",
                ),
                (
                    "NSWorkspaceActiveSpaceDidChangeNotification",
                    c"workspaceActiveSpaceDidChange:",
                ),
                (
                    "NSWorkspaceDidActivateApplicationNotification",
                    c"workspaceDidActivateApplication:",
                ),
            ],
        )?;
        Ok(WorkspaceWakeObserverGuard {
            notif_center,
            target,
            sel_remove,
        })
    }

    /// RAII guard unregistering only specific notification names on `defaultCenter` so
    /// `NSWindowDelegate` notifications registered on the same `target` remain untouched.
    struct TargetedNotificationObserverGuard {
        notif_center: OwnedObjc,
        target: NonNull<c_void>,
        sel_remove_name: NonNull<c_void>,
        names: &'static [&'static str],
    }

    impl Drop for TargetedNotificationObserverGuard {
        fn drop(&mut self) {
            for &notif_name in self.names {
                if let Ok(ns_name) = rust_to_nsstring(notif_name) {
                    // SAFETY: Removes only `notif_name` for `self.target` before `target` drops.
                    unsafe {
                        msg_send!(
                            self.notif_center.as_non_null(),
                            self.sel_remove_name,
                            (self.target, NonNull<c_void>),
                            (ns_name, NonNull<c_void>),
                            (None, Option<NonNull<c_void>>) => ()
                        );
                    }
                }
            }
        }
    }

    fn register_app_visibility_observer(
        target: NonNull<c_void>,
    ) -> Result<TargetedNotificationObserverGuard, RenderError> {
        const APP_VISIBILITY_NAMES: &[&str] = &[
            "NSApplicationDidHideNotification",
            "NSApplicationDidUnhideNotification",
        ];
        let nc_cls = get_class(c"NSNotificationCenter")?;
        let sel_default = get_sel(c"defaultCenter")?;
        let sel_remove_name = get_sel(c"removeObserver:name:object:")?;
        // SAFETY: Standard Foundation singleton `[NSNotificationCenter defaultCenter]`.
        let nc_raw = unsafe { msg_send!(nc_cls, sel_default => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("NSNotificationCenter nil".into()))?;
        let notif_center = OwnedObjc::retain(nc_raw).ok_or_else(|| {
            RenderError::CommandExecution("retain NSNotificationCenter failed".into())
        })?;
        add_notification_observers(
            notif_center.as_non_null(),
            target,
            &[
                ("NSApplicationDidHideNotification", c"applicationDidHide:"),
                (
                    "NSApplicationDidUnhideNotification",
                    c"applicationDidUnhide:",
                ),
            ],
        )?;
        Ok(TargetedNotificationObserverGuard {
            notif_center,
            target,
            sel_remove_name,
            names: APP_VISIBILITY_NAMES,
        })
    }

    fn register_screen_lock_observer(
        target: NonNull<c_void>,
    ) -> Result<WorkspaceWakeObserverGuard, RenderError> {
        let dnc_cls = get_class(c"NSDistributedNotificationCenter")?;
        let sel_default = get_sel(c"defaultCenter")?;
        let sel_remove = get_sel(c"removeObserver:")?;
        // SAFETY: Standard Foundation singleton `[NSDistributedNotificationCenter defaultCenter]`.
        let dnc_raw = unsafe { msg_send!(dnc_cls, sel_default => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::CommandExecution("NSDistributedNotificationCenter nil".into())
            })?;
        let notif_center = OwnedObjc::retain(dnc_raw).ok_or_else(|| {
            RenderError::CommandExecution("retain NSDistributedNotificationCenter failed".into())
        })?;
        add_notification_observers(
            notif_center.as_non_null(),
            target,
            &[
                ("com.apple.screenIsLocked", c"screenDidLock:"),
                ("com.apple.screenIsUnlocked", c"screenDidUnlock:"),
            ],
        )?;
        Ok(WorkspaceWakeObserverGuard {
            notif_center,
            target,
            sel_remove,
        })
    }

    /// RAII guard guaranteeing `window.setDelegate(nil)` runs even on early `?`.
    struct WindowDelegateGuard {
        window: NonNull<c_void>,
        sel_set_del: NonNull<c_void>,
    }

    impl Drop for WindowDelegateGuard {
        fn drop(&mut self) {
            // SAFETY: Detaches window delegate before target drops.
            unsafe {
                msg_send!(self.window, self.sel_set_del, (None, Option<NonNull<c_void>>) => ());
            }
        }
    }

    // Official OwO Workshop monochrome Slate-Dark app icon (100% Boring brand identity).
    const APP_ICON_ICNS_BYTES: &[u8] = include_bytes!("../assets/AppIcon.icns");

    fn load_embedded_app_icon() -> Result<OwnedObjc, RenderError> {
        let data_cls = get_class(c"NSData")?;
        let sel_data = get_sel(c"dataWithBytes:length:")?;
        // SAFETY: `APP_ICON_ICNS_BYTES` is a valid byte slice for the duration of the call;
        // `+[NSData dataWithBytes:length:]` copies the bytes into an autoreleased `NSData`.
        let ns_data = unsafe {
            msg_send!(
                data_cls,
                sel_data,
                (APP_ICON_ICNS_BYTES.as_ptr().cast::<c_void>(), *const c_void),
                (APP_ICON_ICNS_BYTES.len(), usize) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::CommandExecution("NSData init for AppIcon.icns nil".into()))?;

        let image_cls = get_class(c"NSImage")?;
        let sel_alloc = get_sel(c"alloc")?;
        let sel_init_data = get_sel(c"initWithData:")?;
        // SAFETY: `+[NSImage alloc]` returns a +1 uninitialized `NSImage*`.
        let image_alloc = unsafe { msg_send!(image_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("NSImage alloc nil".into()))?;
        // SAFETY: `-[NSImage initWithData:]` consumes `image_alloc` and returns +1 `NSImage*` or nil.
        let image_ptr = unsafe {
            msg_send!(
                image_alloc,
                sel_init_data,
                (ns_data, NonNull<c_void>) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| {
            RenderError::CommandExecution("NSImage initWithData: for AppIcon.icns nil".into())
        })?;
        Ok(OwnedObjc::from_owned(image_ptr))
    }

    fn apply_app_icon(app: NonNull<c_void>) -> Result<(), RenderError> {
        let icon = load_embedded_app_icon()?;
        let sel_set_icon = get_sel(c"setApplicationIconImage:")?;
        // SAFETY: `app` is the valid `NSApplication` singleton and `icon` is a valid `NSImage*`.
        // AppKit retains the image internally; `OwnedObjc` releases our +1 reference on drop.
        unsafe {
            msg_send!(app, sel_set_icon, (icon.as_non_null(), NonNull<c_void>) => ());
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn embedded_app_icon_rep_count() -> Result<usize, RenderError> {
        let _pool = AutoreleasePool::push();
        if !APP_ICON_ICNS_BYTES.starts_with(b"icns") {
            return Err(RenderError::CommandExecution(
                "embedded AppIcon.icns missing icns header".into(),
            ));
        }
        let icon = load_embedded_app_icon()?;
        let sel_is_valid = get_sel(c"isValid")?;
        let sel_reps = get_sel(c"representations")?;
        let sel_count = get_sel(c"count")?;
        // SAFETY: `icon` is a valid `NSImage*`; `representations` returns an `NSArray*`.
        let is_valid: i8 = unsafe { msg_send!(icon.as_non_null(), sel_is_valid => i8) };
        if is_valid == 0 {
            return Err(RenderError::CommandExecution(
                "embedded AppIcon.icns decoded to invalid NSImage".into(),
            ));
        }
        // SAFETY: `icon` is a valid `NSImage*`.
        let reps = unsafe { msg_send!(icon.as_non_null(), sel_reps => Option<NonNull<c_void>>) }
            .ok_or_else(|| {
                RenderError::CommandExecution("NSImage representations returned nil".into())
            })?;
        // SAFETY: `reps` is a valid `NSArray*`.
        let count: usize = unsafe { msg_send!(reps, sel_count => usize) };
        Ok(count)
    }

    pub fn run_live_appkit_window(
        runtime: Arc<Mutex<MuxRuntime<WindowCaptureTarget, UptimeClock, CoreAudioBackend>>>,
        shared_renderer: Arc<Mutex<MetalSceneRenderer>>,
        shutdown: Arc<AtomicBool>,
        binary_watch: BinaryWatch,
        show_fps_overlay: bool,
        owo_home: Option<PathBuf>,
    ) -> Result<WindowExit, RenderError> {
        let _pool = AutoreleasePool::push();
        disable_press_and_hold_defaults();
        let app_cls = get_class(c"NSApplication")?;
        let sel_shared = get_sel(c"sharedApplication")?;
        // SAFETY: Valid NSApplication singleton on main thread.
        let app = unsafe { msg_send!(app_cls, sel_shared => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("sharedApplication nil".into()))?;
        let sel_policy = get_sel(c"setActivationPolicy:")?;
        unsafe {
            let _: i8 =
                msg_send!(app, sel_policy, (NS_APPLICATION_ACTIVATION_POLICY_REGULAR, isize) => i8);
        }
        if let Err(err) = apply_app_icon(app) {
            eprintln!("owo-mux app icon warning: {err}");
        }

        let target_cls = ensure_target_class()?;
        let view_cls = ensure_view_class()?;
        let sel_new = get_sel(c"new")?;
        let target_ptr = unsafe { msg_send!(target_cls, sel_new => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("OwoMuxWindowTarget new nil".into()))?;
        let target = OwnedObjc::from_owned(target_ptr);

        let w = DEFAULT_CAPTURE_WIDTH;
        let h = DEFAULT_CAPTURE_HEIGHT;
        let frame = NSRect {
            origin: NSPoint { x: 80.0, y: 80.0 },
            size: NSSize {
                width: f64::from(w),
                height: f64::from(h),
            },
        };
        let win_cls = get_class(c"NSWindow")?;
        let sel_alloc = get_sel(c"alloc")?;
        let sel_init_win = get_sel(c"initWithContentRect:styleMask:backing:defer:")?;
        let win_alloc = unsafe { msg_send!(win_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("NSWindow alloc nil".into()))?;
        let style = NS_WINDOW_STYLE_TITLED
            | NS_WINDOW_STYLE_CLOSABLE
            | NS_WINDOW_STYLE_MINIATURIZABLE
            | NS_WINDOW_STYLE_RESIZABLE;
        let win_ptr = unsafe {
            msg_send!(
                win_alloc,
                sel_init_win,
                (frame, NSRect),
                (style, usize),
                (NS_BACKING_STORE_BUFFERED, usize),
                (0i8, i8) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::CommandExecution("NSWindow init nil".into()))?;
        let window = OwnedObjc::from_owned(win_ptr);

        let sel_set_title = get_sel(c"setTitle:")?;
        let sel_set_rel = get_sel(c"setReleasedWhenClosed:")?;
        let sel_set_del = get_sel(c"setDelegate:")?;
        let sel_set_bg = get_sel(c"setBackgroundColor:")?;
        let title = rust_to_nsstring("OwO Mux")?;
        unsafe {
            msg_send!(window.as_non_null(), sel_set_title, (title, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_rel, (0i8, i8) => ());
            msg_send!(window.as_non_null(), sel_set_del, (target.as_non_null(), NonNull<c_void>) => ());
        }
        let _delegate_guard = WindowDelegateGuard {
            window: window.as_non_null(),
            sel_set_del,
        };
        let _wake_guard = match register_workspace_wake_observer(target.as_non_null()) {
            Ok(g) => Some(g),
            Err(err) => {
                eprintln!("owo-mux NSWorkspaceDidWakeNotification registration warning: {err}");
                None
            }
        };
        let _app_vis_guard = match register_app_visibility_observer(target.as_non_null()) {
            Ok(g) => Some(g),
            Err(err) => {
                eprintln!("owo-mux NSApplication hide/unhide observer registration warning: {err}");
                None
            }
        };
        let _lock_guard = match register_screen_lock_observer(target.as_non_null()) {
            Ok(g) => Some(g),
            Err(err) => {
                eprintln!("owo-mux screen-lock observer registration warning: {err}");
                None
            }
        };
        let _memory_pressure_guard = match register_memory_pressure_source() {
            Ok(g) => Some(g),
            Err(err) => {
                eprintln!("owo-mux memory-pressure dispatch source warning: {err}");
                None
            }
        };
        unsafe {
            if let (Ok(color_cls), Ok(sel_rgba)) = (
                get_class(c"NSColor"),
                get_sel(c"colorWithSRGBRed:green:blue:alpha:"),
            ) {
                if let Some(bg) = msg_send!(
                    color_cls,
                    sel_rgba,
                    (0.07f64, f64),
                    (0.06f64, f64),
                    (0.05f64, f64),
                    (1.0f64, f64) => Option<NonNull<c_void>>
                ) {
                    msg_send!(window.as_non_null(), sel_set_bg, (bg, NonNull<c_void>) => ());
                }
            }
        }

        let view_alloc = unsafe { msg_send!(view_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("OwoMuxView alloc nil".into()))?;
        let content_rect = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: f64::from(w),
                height: f64::from(h),
            },
        };
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let view_ptr = unsafe {
            msg_send!(view_alloc, sel_init_frame, (content_rect, NSRect) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| RenderError::CommandExecution("OwoMuxView initWithFrame nil".into()))?;
        let mux_view = OwnedObjc::from_owned(view_ptr);

        let sel_scale = get_sel(c"backingScaleFactor")?;
        let init_scale: f64 = unsafe { msg_send!(window.as_non_null(), sel_scale => f64) };
        let scale = if init_scale.is_finite() && init_scale > 0.0 {
            init_scale.clamp(1.0, 4.0)
        } else {
            2.0
        };
        let display_hz = query_window_display_max_hz(window.as_non_null());

        let sel_layer = get_sel(c"layer")?;
        let sel_set_opaque = get_sel(c"setOpaque:")?;
        let sel_set_layer = get_sel(c"setLayer:")?;
        let sel_set_wants_layer = get_sel(c"setWantsLayer:")?;

        // Direct Apple Silicon Metal presentation (`CAMetalLayer`, BGRA8Unorm, double-buffered).
        let metal_device_ptr = shared_renderer
            .lock()
            .map_err(|_| {
                RenderError::CommandExecution("shared MetalSceneRenderer lock poisoned".into())
            })?
            .device_ptr();
        let metal_layer_cls = get_class(c"CAMetalLayer")?;
        let sel_set_device = get_sel(c"setDevice:")?;
        let sel_set_pf = get_sel(c"setPixelFormat:")?;
        let sel_set_fb_only = get_sel(c"setFramebufferOnly:")?;
        let sel_set_max_drawables = get_sel(c"setMaximumDrawableCount:")?;
        let sel_set_display_sync = get_sel(c"setDisplaySyncEnabled:")?;
        let sel_responds = get_sel(c"respondsToSelector:")?;

        // SAFETY: Allocates autoreleased `CAMetalLayer`, configures BGRA8Unorm + double
        // buffering + ProMotion display sync, and attaches before `setWantsLayer:YES`.
        let metal_layer =
            unsafe { msg_send!(metal_layer_cls, sel_layer => Option<NonNull<c_void>>) }
                .ok_or_else(|| {
                    RenderError::CommandExecution("CAMetalLayer layer returned nil".into())
                })?;
        let phys_w = (f64::from(w) * scale).round().max(1.0) as u32;
        let phys_h = (f64::from(h) * scale).round().max(1.0) as u32;
        unsafe {
            msg_send!(
                metal_layer,
                sel_set_device,
                (metal_device_ptr, NonNull<c_void>) => ()
            );
            msg_send!(
                metal_layer,
                sel_set_pf,
                (MTL_PIXEL_FORMAT_BGRA8_UNORM, usize) => ()
            );
            msg_send!(metal_layer, sel_set_fb_only, (1i8, i8) => ());
            msg_send!(metal_layer, sel_set_opaque, (1i8, i8) => ());
            msg_send!(
                metal_layer,
                sel_set_max_drawables,
                (MAX_METAL_DRAWABLE_COUNT, usize) => ()
            );
            let has_sync: i8 = msg_send!(
                metal_layer,
                sel_responds,
                (sel_set_display_sync, NonNull<c_void>) => i8
            );
            if has_sync != 0 {
                msg_send!(metal_layer, sel_set_display_sync, (1i8, i8) => ());
            }
        }
        sync_metal_layer_drawable(metal_layer, phys_w, phys_h, scale);
        unsafe {
            msg_send!(
                mux_view.as_non_null(),
                sel_set_layer,
                (metal_layer, NonNull<c_void>) => ()
            );
            msg_send!(mux_view.as_non_null(), sel_set_wants_layer, (1i8, i8) => ());
        }
        // SAFETY: Retain +1 reference for `AppKitWindowSurface` (released in `Drop`).
        let retained_metal_layer = unsafe { objc_retain(metal_layer) }.ok_or_else(|| {
            RenderError::CommandExecution("objc_retain(CAMetalLayer) failed".into())
        })?;

        let sel_set_content = get_sel(c"setContentView:")?;
        let sel_accepts_move = get_sel(c"setAcceptsMouseMovedEvents:")?;
        unsafe {
            msg_send!(window.as_non_null(), sel_set_content, (mux_view.as_non_null(), NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_accepts_move, (1i8, i8) => ());
        }
        if let (Ok(track_cls), Ok(sel_init_track), Ok(sel_add_track)) = (
            get_class(c"NSTrackingArea"),
            get_sel(c"initWithRect:options:owner:userInfo:"),
            get_sel(c"addTrackingArea:"),
        ) {
            let tracking_opts = NS_TRACKING_MOUSE_ENTERED_AND_EXITED
                | NS_TRACKING_MOUSE_MOVED
                | NS_TRACKING_CURSOR_UPDATE
                | NS_TRACKING_ACTIVE_ALWAYS
                | NS_TRACKING_IN_VISIBLE_RECT;
            // SAFETY: Allocates & attaches an `NSTrackingArea` covering visible rect of `mux_view`.
            unsafe {
                if let Some(raw_alloc) = msg_send!(track_cls, sel_alloc => Option<NonNull<c_void>>)
                {
                    if let Some(area_ptr) = msg_send!(
                        raw_alloc,
                        sel_init_track,
                        (content_rect, NSRect),
                        (tracking_opts, usize),
                        (mux_view.as_non_null(), NonNull<c_void>),
                        (None, Option<NonNull<c_void>>) => Option<NonNull<c_void>>
                    ) {
                        let area = OwnedObjc::from_owned(area_ptr);
                        msg_send!(
                            mux_view.as_non_null(),
                            sel_add_track,
                            (area.as_non_null(), NonNull<c_void>) => ()
                        );
                    }
                }
            }
        }
        if let (Ok(sel_reg_drag), Some(types_arr)) = (
            get_sel(c"registerForDraggedTypes:"),
            build_supported_drag_types_array(false),
        ) {
            // SAFETY: Registers `OwoMuxView` as a native macOS drop target for local files,
            // `NSFilePromiseReceiver` promises, `public.png`/`public.tiff` images, remote URLs,
            // and plain text / remote paths.
            unsafe {
                msg_send!(
                    mux_view.as_non_null(),
                    sel_reg_drag,
                    (types_arr, NonNull<c_void>) => ()
                );
            }
        }

        let mut surface = AppKitWindowSurface {
            renderer: shared_renderer,
            metal_layer_ptr: retained_metal_layer.as_ptr() as usize,
            drawable_w: phys_w,
            drawable_h: phys_h,
            drawable_scale: scale,
            view_ptr: mux_view.as_non_null().as_ptr() as usize,
            window_ptr: window.as_non_null().as_ptr() as usize,
            render_rollup: owo_ctl::metrics::MetricRollup::new("mux", "frame_render", 60),
            ewma_render_us: 0.0,
            last_title_update: Instant::now(),
            show_fps_overlay,
            fps_history: FpsHistory::new(),
            process_usage: ProcessUsageSampler::new(),
            last_frame_at: None,
            logical_w: w,
            logical_h: h,
            scale,
            presents_with_transaction: false,
        };
        let initial_scene = if let Ok(mut rt) = runtime.lock() {
            rt.pacer_mut().set_display_max_hz(display_hz);
            rt.sample_local_telemetry();
            let _ = rt.sync_display_scale(scale);
            let (cols, rows) = rt.terminal_grid_for_current_state(w, h);
            if let Err(err) = rt.resize_active_terminal(cols, rows) {
                eprintln!("owo-mux initial resize warning: {err}");
            }
            match rt.build_scene(w, h, scale) {
                Ok((scene, _rects)) => Some(scene),
                Err(err) => {
                    eprintln!("owo-mux initial render warning: {err}");
                    None
                }
            }
        } else {
            None
        };
        if let Some(mut scene) = initial_scene {
            if let Err(err) = surface.present_scene(&mut scene) {
                eprintln!("owo-mux initial render warning: {err}");
            }
        }

        let slot = ACTIVE_MUX_UI.get_or_init(|| Mutex::new(None));
        {
            let mut guard = slot
                .lock()
                .map_err(|_| RenderError::CommandExecution("ui mutex poisoned".into()))?;
            let display_id = surface.query_display_id();
            let display_link = CvDisplayLink::new(display_id);
            let pty_pool = runtime
                .lock()
                .ok()
                .and_then(|rt| rt.pty_worker_pool().cloned());
            let pty_wakeup = if pty_pool.is_some() {
                None
            } else {
                PtyFdWakeup::new(schedule_pty_ready_on_main_queue).ok()
            };
            let mut ui = ActiveWindowUi {
                runtime,
                surface,
                app_ptr: app.as_ptr() as usize,
                display_hz,
                shutdown: Arc::clone(&shutdown),
                sched: FrameSchedule {
                    target_ptr: target.as_non_null().as_ptr() as usize,
                    timer: None,
                    timer_fire_at: None,
                    display_link,
                    pty_pool,
                    pty_wakeup,
                    started_at: Instant::now(),
                    last_activity_at: None,
                    dirty: true,
                    live_resizing: false,
                    pending_resize: None,
                },
                binary_watch,
                reload_target: None,
                last_cursor_kind: MuxCursorKind::Arrow,
                owo_home,
                miniaturizing: false,
                entering_fullscreen: false,
            };
            if let Ok(rt) = ui.runtime.lock() {
                ui.sched.sync_pty_fds(&rt, false);
            }
            sync_window_stage_telemetry(&mut ui);
            ui.sched.schedule_one_shot(Duration::ZERO, true);
            *guard = Some(ui);
        }

        let sel_activate = get_sel(c"activateIgnoringOtherApps:")?;
        let sel_front = get_sel(c"makeKeyAndOrderFront:")?;
        let sel_make_fr = get_sel(c"makeFirstResponder:")?;
        let sel_run = get_sel(c"run")?;
        unsafe {
            msg_send!(app, sel_activate, (1i8, i8) => ());
            msg_send!(window.as_non_null(), sel_front, (None, Option<NonNull<c_void>>) => ());
            let _: i8 = msg_send!(
                window.as_non_null(),
                sel_make_fr,
                (Some(mux_view.as_non_null()), Option<NonNull<c_void>>) => i8
            );
            msg_send!(app, sel_run => ());
        }

        shutdown.store(true, Ordering::Release);
        let reload_target = slot
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
            .and_then(|mut ui| ui.reload_target.take());
        Ok(reload_target.map_or(WindowExit::Quit, WindowExit::ReloadBinary))
    }
}

enum CaptureRenderTarget {
    Metal(Box<MetalSceneRenderer>),
    Raster(Box<SceneRasterTarget>),
    MetalParity {
        metal: Box<MetalSceneRenderer>,
        raster: Box<SceneRasterTarget>,
        max_mad: f64,
        last_mad_bits: Arc<AtomicU64>,
    },
}

impl CaptureRenderTarget {
    fn resolve(pref: RendererPreference) -> Result<Self, RenderError> {
        Self::resolve_with(pref, MetalSceneRenderer::new, SceneRasterTarget::new)
    }

    fn resolve_with<FM, FR>(
        pref: RendererPreference,
        make_metal: FM,
        make_raster: FR,
    ) -> Result<Self, RenderError>
    where
        FM: FnOnce() -> Result<MetalSceneRenderer, RenderError>,
        FR: FnOnce() -> Result<SceneRasterTarget, RenderError>,
    {
        match pref {
            RendererPreference::Auto => match make_metal() {
                Ok(metal) => Ok(Self::Metal(Box::new(metal))),
                Err(err) => {
                    eprintln!(
                        "owo-mux: Metal GPU unavailable ({err}); falling back to CPU SceneRasterTarget"
                    );
                    Ok(Self::Raster(Box::new(make_raster()?)))
                }
            },
            RendererPreference::Metal => Ok(Self::Metal(Box::new(make_metal()?))),
            RendererPreference::Raster => Ok(Self::Raster(Box::new(make_raster()?))),
        }
    }

    fn resolve_parity(max_mad: f64) -> Result<(Self, Arc<AtomicU64>), RenderError> {
        let metal = Box::new(MetalSceneRenderer::new()?);
        let raster = Box::new(SceneRasterTarget::new()?);
        let last_mad_bits = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        Ok((
            Self::MetalParity {
                metal,
                raster,
                max_mad,
                last_mad_bits: Arc::clone(&last_mad_bits),
            },
            last_mad_bits,
        ))
    }
}

fn mean_abs_channel_diff(a: &[u8], b: &[u8]) -> Result<f64, RenderError> {
    if a.len() != b.len() {
        return Err(RenderError::CommandExecution(format!(
            "parity framebuffer size mismatch: metal={} bytes, cpu={} bytes",
            a.len(),
            b.len()
        )));
    }
    if a.is_empty() {
        return Ok(0.0);
    }
    let total: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    Ok((total as f64) / (a.len() as f64))
}

impl MuxRenderTarget for CaptureRenderTarget {
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
        match self {
            Self::Metal(metal) => metal.render_frame(scene),
            Self::Raster(raster) => raster.render_frame(scene),
            Self::MetalParity {
                metal,
                raster,
                max_mad,
                last_mad_bits,
            } => {
                let gpu_frame = metal.render_frame(scene)?;
                let cpu_frame = raster.render_frame(scene)?;
                let mad = mean_abs_channel_diff(&gpu_frame.rgba_pixels, &cpu_frame.rgba_pixels)?;
                last_mad_bits.store(mad.to_bits(), Ordering::Release);
                if !mad.is_finite() || mad > *max_mad {
                    return Err(RenderError::CommandExecution(format!(
                        "Metal vs CPU raster parity check failed: MAD {mad:.3} exceeds {max_mad:.1}"
                    )));
                }
                Ok(gpu_frame)
            }
        }
    }

    fn backend_name(&self) -> &str {
        match self {
            Self::Metal(metal) | Self::MetalParity { metal, .. } => metal.backend_name(),
            Self::Raster(raster) => raster.backend_name(),
        }
    }
}

fn build_capture_runtime<C: Clock>(
    opts: &CliOpts,
    clock: C,
    target: CaptureRenderTarget,
    use_demo_workspace: bool,
) -> Result<MuxRuntime<CaptureRenderTarget, C, MockAudioBackend>, RenderError> {
    let now_ms = clock.now_ms();
    let mut rt = if use_demo_workspace {
        MuxRuntime::new_demo(clock, target, MockAudioBackend::new())?
    } else {
        let mut live = MuxRuntime::new_live(clock, target, MockAudioBackend::new(), None)?;
        live.start_live_poller();
        live
    };
    if let Some(home) = opts
        .owo_home
        .clone()
        .or_else(|| resolve_owo_home(None).ok())
    {
        rt = rt.with_owo_home(home);
    }
    rt.apply_capture_state(&opts.capture_state, now_ms);
    Ok(rt)
}

/// Resolves the enclosing or installed `OwO Mux.app` bundle for a `Cmd+R` LaunchServices relaunch.
///
/// Prefers an `.app` bundle enclosing `target`, then an `.app` bundle enclosing `current_exe`,
/// then `OwO Mux.app` inside `bundle_dirs` (avoiding bare `exec()` outside `.app` which loses
/// bundle identity and macOS TCC attribution).
fn resolve_app_bundle_for_relaunch(
    target: &Path,
    current_exe: Option<&Path>,
    bundle_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let enclosing_app = |bin: &Path| -> Option<PathBuf> {
        let macos = bin.parent()?;
        if macos.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
            return None;
        }
        let contents = macos.parent()?;
        if contents.file_name().and_then(|n| n.to_str()) != Some("Contents") {
            return None;
        }
        let bundle = contents.parent()?;
        let ext = bundle.extension().and_then(|e| e.to_str())?;
        ext.eq_ignore_ascii_case("app")
            .then(|| bundle.to_path_buf())
    };
    if let Some(bundle) = enclosing_app(target) {
        if bundle.is_dir() {
            return Some(bundle);
        }
    }
    if let Some(bundle) = current_exe.and_then(enclosing_app) {
        if bundle.is_dir() {
            return Some(bundle);
        }
    }
    let canon_target = std::fs::canonicalize(target).ok();
    for dir in bundle_dirs {
        let candidate = dir.join("OwO Mux.app");
        let candidate_bin = candidate.join("Contents").join("MacOS").join("owo-mux");
        if candidate.is_dir() {
            // Only relaunch via a discovered `.app` bundle when its executable matches `target`
            // (prevents bare dev binaries like `target/debug/owo-mux` from hijacking to an older
            // installed `/Applications/OwO Mux.app`).
            let same_bin = match (
                canon_target.as_ref(),
                std::fs::canonicalize(&candidate_bin).ok().as_ref(),
            ) {
                (Some(t), Some(c)) => t == c,
                _ => candidate_bin == target,
            };
            if same_bin {
                return Some(candidate);
            }
        }
    }
    None
}

fn default_app_bundle_search_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("OWO_APP_BUNDLE_DIRS") {
        return raw
            .split(':')
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let mut dirs = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join("Applications"));
    }
    dirs
}

#[cfg(unix)]
fn exec_replacement_binary(target: &Path, raw_args: &[OsString]) -> ExitCode {
    use std::os::unix::process::CommandExt;

    #[cfg(target_os = "macos")]
    {
        let launch_forbidden = std::env::var("OWO_APP_LAUNCH")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("forbid"));
        if !launch_forbidden {
            let current_exe = std::env::current_exe().ok();
            let dirs = default_app_bundle_search_dirs();
            if let Some(bundle) =
                resolve_app_bundle_for_relaunch(target, current_exe.as_deref(), &dirs)
            {
                let launch_bundle = std::fs::canonicalize(&bundle).unwrap_or(bundle);
                let mut cmd = std::process::Command::new("/usr/bin/open");
                cmd.arg("-n").arg("-a").arg(&launch_bundle);
                if !raw_args.is_empty() {
                    cmd.arg("--args").args(raw_args);
                }
                match cmd.status() {
                    Ok(status) if status.success() => return ExitCode::SUCCESS,
                    Ok(status) => {
                        eprintln!(
                            "owo-mux LaunchServices relaunch '{}' exited with {status}; falling back to exec",
                            launch_bundle.display()
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "owo-mux LaunchServices relaunch '{}' failed: {err}; falling back to exec",
                            launch_bundle.display()
                        );
                    }
                }
            }
        }
    }

    let err = std::process::Command::new(target).args(raw_args).exec();
    eprintln!(
        "owo-mux hot-reload exec '{}' failed: {err}",
        target.display()
    );
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let mut raw_iter = std::env::args_os();
    let argv0 = raw_iter.next().map(|s| s.to_string_lossy().into_owned());
    let raw_args: Vec<OsString> = raw_iter.collect();
    let args: Vec<String> = raw_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let show_fps_env = std::env::var("OWO_SHOW_FPS").ok();
    let opts = match parse_args_with_context(argv0.as_deref(), &args, show_fps_env.as_deref()) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("owo-mux: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if opts.show_help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        println!(
            "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal viewer, protocol {})",
            env!("CARGO_PKG_VERSION"),
            owo_ctl::PROTOCOL_VERSION
        );
        return ExitCode::SUCCESS;
    }

    if let Some(out_path) = opts.headless_capture.clone() {
        let req = CaptureRequest {
            surface: Some("mux".into()),
            out_path,
            width: None,
            height: None,
            scale: Some(2.0),
            include_layout_rects: true,
            host_id: None,
            extra: Map::new(),
        };
        let target_res = if opts.verify_parity {
            CaptureRenderTarget::resolve_parity(PARITY_MAX_MEAN_ABS_DIFF)
                .map(|(t, mad)| (t, Some(mad)))
        } else {
            CaptureRenderTarget::resolve(opts.renderer).map(|t| (t, None))
        };
        let res = target_res
            .and_then(|(target, parity_mad_bits)| {
                let mut rt = build_capture_runtime(&opts, UptimeClock::new(), target, true)?;
                let mut cap = rt.capture(&req)?;
                if let Some(mad_bits) = parity_mad_bits {
                    let mad = f64::from_bits(mad_bits.load(Ordering::Acquire));
                    if let Some(num) = serde_json::Number::from_f64(mad) {
                        cap.extra
                            .insert("parity_mad".to_owned(), Value::Number(num));
                    }
                }
                Ok(cap)
            })
            .and_then(|cap| {
                serde_json::to_string_pretty(&cap)
                    .map_err(|e| RenderError::CommandExecution(e.to_string()))
            });
        return match res {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("owo-mux headless capture error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    if opts.headless {
        let sock = match opts.socket.clone() {
            Some(p) => p,
            None => match resolve_socket_path() {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("owo-mux socket resolution error: {err}");
                    return ExitCode::FAILURE;
                }
            },
        };
        let target = match CaptureRenderTarget::resolve(opts.renderer) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("owo-mux headless renderer init error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let rt = match build_capture_runtime(&opts, UptimeClock::new(), target, false) {
            Ok(r) => Arc::new(Mutex::new(r)),
            Err(err) => {
                eprintln!("owo-mux headless init error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        return match run_owod_mux_reconnecting_loop(&sock, rt, shutdown) {
            RunnerExit::Shutdown => ExitCode::SUCCESS,
            RunnerExit::SecurityHalted => {
                eprintln!("owo-mux headless loop halted on OwO Control security error");
                ExitCode::FAILURE
            }
        };
    }

    if opts.window {
        #[cfg(target_os = "macos")]
        {
            let shared_renderer = match MetalSceneRenderer::new() {
                Ok(renderer) => Arc::new(Mutex::new(renderer)),
                Err(err) => {
                    eprintln!("owo-mux Metal renderer init error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let target = macos_window::WindowCaptureTarget::new(Arc::clone(&shared_renderer));
            let clock = UptimeClock::new();
            let init_ms = clock.now_ms();
            let mut rt = match MuxRuntime::new_live(
                clock,
                target,
                owo_mux::audio_queue::CoreAudioBackend::new(),
                None,
            ) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("owo-mux windowed init error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            rt.start_live_poller();
            if let Some(home) = opts
                .owo_home
                .clone()
                .or_else(|| resolve_owo_home(None).ok())
            {
                rt = rt.with_owo_home(home);
            }
            rt.set_anim_boot_seed(owo_mux::anim::boot_random_seed());
            rt.apply_capture_state(&opts.capture_state, init_ms);
            let socket = opts.socket.clone().or_else(|| resolve_socket_path().ok());
            if let Some(path) = socket.as_ref() {
                rt.set_link_opener(
                    path.clone(),
                    Arc::new(|target| {
                        let status = std::process::Command::new("/usr/bin/open")
                            .arg(target)
                            .status()?;
                        if status.success() {
                            Ok(())
                        } else {
                            Err(std::io::Error::other(format!(
                                "macOS open returned {status}"
                            )))
                        }
                    }),
                );
            }
            rt.require_selection_control();
            rt.set_host_wake_callback(Arc::new(macos_window::schedule_host_wake_on_main_queue));
            match owo_mux::pty_pool::PtyWorkerPool::with_default_shards(Arc::new(
                macos_window::schedule_pty_ready_on_main_queue,
            )) {
                Ok(pool) => rt.set_pty_worker_pool(pool),
                Err(err) => eprintln!("owo-mux: PtyWorkerPool init fallback: {err}"),
            }
            let edits = rt.install_caffeine(Box::new(owo_mux::caffeine::macos::MacPower));
            let rt_arc = Arc::new(Mutex::new(rt));
            let shutdown = Arc::new(AtomicBool::new(false));
            let caffeine = {
                let socket = socket.clone();
                let runtime = Arc::clone(&rt_arc);
                let stop = Arc::clone(&shutdown);
                thread::spawn(move || MuxRuntime::run_caffeine(runtime, socket, edits, stop))
            };
            let explicit_sock = opts.socket.is_some();
            let worker = socket.and_then(|sock| {
                if !sock.exists() && explicit_sock {
                    eprintln!(
                        "owo-mux: requested socket '{}' does not exist yet; starting offline and waiting for OwO Control",
                        sock.display()
                    );
                }
                let worker_rt = Arc::clone(&rt_arc);
                let worker_stop = Arc::clone(&shutdown);
                thread::Builder::new()
                    .name("owo-mux-owod".to_owned())
                    .spawn(move || {
                        if run_owod_mux_reconnecting_loop(&sock, worker_rt, worker_stop)
                            == RunnerExit::SecurityHalted
                        {
                            eprintln!("owo-mux owod loop halted on security error");
                        }
                    })
                    .ok()
            });
            let binary_watch = BinaryWatch::capture(
                std::env::current_exe().ok(),
                resolve_release_current_binary(opts.owo_home.as_deref()),
            );
            let res = macos_window::run_live_appkit_window(
                Arc::clone(&rt_arc),
                shared_renderer,
                Arc::clone(&shutdown),
                binary_watch,
                opts.show_fps_overlay,
                opts.owo_home.clone(),
            );
            shutdown.store(true, Ordering::Release);
            if let Some(h) = worker {
                let _ = h.join();
            }
            if caffeine.join().is_err() {
                eprintln!("Caffeine worker failed");
            }
            drop(rt_arc);
            return match res {
                Ok(macos_window::WindowExit::Quit) => ExitCode::SUCCESS,
                Ok(macos_window::WindowExit::ReloadBinary(target)) => {
                    let mut reload_args: Vec<OsString> = raw_args
                        .iter()
                        .filter(|a| !a.to_string_lossy().starts_with("-psn_"))
                        .cloned()
                        .collect();
                    if !reload_args.iter().any(|a| a == "--window") {
                        reload_args.push(OsString::from("--window"));
                    }
                    exec_replacement_binary(&target, &reload_args)
                }
                Err(err) => {
                    eprintln!("owo-mux window error: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = opts.show_fps_overlay;
            eprintln!("owo-mux --window requires macOS AppKit");
            return ExitCode::FAILURE;
        }
    }

    println!(
        "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal viewer, protocol {})",
        env!("CARGO_PKG_VERSION"),
        owo_ctl::PROTOCOL_VERSION
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_wires_window_headless_capture_and_rejects_conflicts() {
        assert!(parse_args(&["--headless".into(), "--window".into()]).is_err());
        assert!(parse_args(&["--socket".into()]).is_err());
        let headless = parse_args(&[
            "--headless".into(),
            "--socket".into(),
            "/tmp/owod.sock".into(),
            "--biome".into(),
            "ancient-temple".into(),
        ]);
        assert!(matches!(
            headless,
            Ok(ref o)
                if o.headless
                    && o.capture_state.biome.as_deref() == Some("ancient-temple")
        ));
        let windowed = parse_args(&["--window".into()]);
        assert!(matches!(windowed, Ok(o) if o.window && !o.headless));

        let rich_cap = parse_args(&[
            "--headless-capture".into(),
            "/tmp/test-v16.png".into(),
            "--biome".into(),
            "ancient-temple".into(),
            "--modal".into(),
            "buddy".into(),
            "--tab".into(),
            "speak".into(),
            "--collapse-right".into(),
        ]);
        assert!(matches!(
            rich_cap,
            Ok(ref o)
                if o.capture_state.biome.as_deref() == Some("ancient-temple")
                    && o.capture_state.modal == Some(CaptureModal::Buddy)
                    && o.capture_state.collapse_right
        ));
        assert!(parse_args(&["--fun".into()]).is_err());
        assert!(parse_args(&["--boring".into()]).is_err());
        assert!(parse_args(&["--buddy-installed".into()]).is_err());
        assert!(parse_args(&["--biome".into(), "../traversal".into()]).is_err());
        assert!(parse_args(&["--palette".into(), "invalid-pal".into()]).is_err());
        assert!(parse_args(&["--popover".into(), "bogus".into()]).is_err());
        assert!(parse_args(&["--modal".into(), "bogus".into()]).is_err());
        assert!(parse_args(&["--tab".into(), "bogus".into()]).is_err());
    }

    #[test]
    fn parse_args_handles_renderer_modes_and_verify_parity() {
        let default_cap = parse_args(&["--headless-capture".into()]);
        assert!(matches!(
            default_cap,
            Ok(o) if o.renderer == RendererPreference::Auto && !o.verify_parity
        ));

        let metal_parity = parse_args(&[
            "--headless-capture".into(),
            "--renderer".into(),
            "metal".into(),
            "--verify-parity".into(),
        ]);
        assert!(matches!(
            metal_parity,
            Ok(o) if o.renderer == RendererPreference::Metal && o.verify_parity
        ));

        let raster_flag = parse_args(&["--renderer".into(), "raster".into()]);
        assert!(matches!(
            raster_flag,
            Ok(o) if o.renderer == RendererPreference::Raster
        ));

        let cpu_eq = parse_args(&["--renderer=cpu".into()]);
        assert!(matches!(
            cpu_eq,
            Ok(o) if o.renderer == RendererPreference::Raster
        ));

        assert!(parse_args(&["--renderer".into()]).is_err());
        assert!(parse_args(&["--renderer".into(), "bogus".into()]).is_err());
        assert!(parse_args(&["--renderer=".into()]).is_err());
        assert!(parse_args(&["--verify-parity".into()]).is_err());
        assert!(parse_args(&[
            "--headless-capture".into(),
            "--renderer=cpu".into(),
            "--verify-parity".into(),
        ])
        .is_err());
    }

    #[test]
    fn capture_render_target_resolves_metal_fallback_and_fail_fast() {
        let metal_err = || Err(RenderError::MetalUnavailable("simulated no GPU".into()));
        let raster_err = || Err(RenderError::MetalUnavailable("no raster".into()));

        // `metal` mode must fail fast without falling back to CPU raster.
        let strict_metal =
            CaptureRenderTarget::resolve_with(RendererPreference::Metal, metal_err, raster_err);
        assert!(matches!(
            strict_metal,
            Err(RenderError::MetalUnavailable(_))
        ));

        #[cfg(target_os = "macos")]
        {
            // `auto` mode falls back cleanly to CPU `SceneRasterTarget` when Metal is unavailable.
            let fallback = CaptureRenderTarget::resolve_with(
                RendererPreference::Auto,
                metal_err,
                SceneRasterTarget::new,
            );
            assert!(matches!(
                fallback,
                Ok(CaptureRenderTarget::Raster(ref r)) if r.backend_name() == "CoreText+RGBA8"
            ));

            // `raster`/`cpu` mode bypasses Metal initialization entirely.
            let forced_cpu = CaptureRenderTarget::resolve_with(
                RendererPreference::Raster,
                metal_err,
                SceneRasterTarget::new,
            );
            assert!(matches!(
                forced_cpu,
                Ok(CaptureRenderTarget::Raster(ref r)) if r.backend_name() == "CoreText+RGBA8"
            ));
        }
    }

    #[test]
    fn mean_abs_channel_diff_computes_exact_and_rejects_mismatch() {
        assert_eq!(mean_abs_channel_diff(&[], &[]).ok(), Some(0.0));
        assert_eq!(
            mean_abs_channel_diff(&[10, 20, 30, 40], &[12, 18, 30, 44]).ok(),
            Some(2.0)
        );
        assert!(mean_abs_channel_diff(&[1, 2], &[1]).is_err());

        #[cfg(target_os = "macos")]
        {
            if let Ok((mut strict_parity, _)) = CaptureRenderTarget::resolve_parity(-0.1) {
                let scene = RenderScene::new(
                    64,
                    64,
                    1.0,
                    owo_mux::render_target::ColorRgba::rgb(12, 14, 18),
                    "slate-dark",
                    owo_mux::ChromeStyle::Minimal,
                );
                let err = strict_parity.render_frame(&scene);
                assert!(matches!(err, Err(RenderError::CommandExecution(_))));
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn perform_key_equivalent_intercepts_cmd_arrows_and_chords_but_passes_cmd_h() {
        assert!(macos_window::is_repeated_session_shortcut(true, 'N', true));
        assert!(!macos_window::is_repeated_session_shortcut(
            true, 'n', false
        ));
        assert!(!macos_window::is_repeated_session_shortcut(
            false, 'n', true
        ));
        assert!(!macos_window::is_repeated_session_shortcut(true, 'c', true));
        for arrow_code in [123u16, 124, 125, 126] {
            assert!(
                macos_window::should_intercept_cmd_key_equivalent(arrow_code, "", true),
                "Cmd+Arrow keyCode {arrow_code} must be intercepted by OwoMuxView"
            );
            assert!(
                !macos_window::should_intercept_cmd_key_equivalent(arrow_code, "", false),
                "plain arrow keyCode {arrow_code} must pass through performKeyEquivalent:"
            );
        }
        for key in [
            "m", "k", "n", "u", "b", "r", "/", ",", "p", "f", "g", "a", "x", "v", "c", "1", "9",
            "q",
        ] {
            assert!(
                macos_window::should_intercept_cmd_key_equivalent(0, key, true),
                "Cmd+{key} must be intercepted by OwoMuxView"
            );
        }
        assert!(
            macos_window::should_intercept_cmd_key_equivalent(51, "", true),
            "Cmd+Backspace must be intercepted by OwoMuxView"
        );
        assert!(
            !macos_window::should_intercept_cmd_key_equivalent(4, "h", true),
            "Cmd+H must pass through to macOS app hide"
        );
    }

    #[test]
    fn parse_args_disables_fps_overlay_by_default_and_supports_flag_or_env_opt_in() {
        let default_win = parse_args_with_env(&["--window".into()], None);
        assert!(matches!(
            default_win,
            Ok(o) if o.window && !o.show_fps_overlay
        ));

        let cli_flag = parse_args_with_env(&["--window".into(), "--fps-overlay".into()], None);
        assert!(matches!(
            cli_flag,
            Ok(o) if o.window && o.show_fps_overlay
        ));

        let env_enabled = parse_args_with_env(&["--window".into()], Some("1"));
        assert!(matches!(
            env_enabled,
            Ok(o) if o.window && o.show_fps_overlay
        ));

        let env_trimmed = parse_args_with_env(&["--window".into()], Some(" 1 "));
        assert!(matches!(
            env_trimmed,
            Ok(o) if o.window && o.show_fps_overlay
        ));

        for disabled_val in ["0", "", "false", "true", "2"] {
            let parsed = parse_args_with_env(&["--window".into()], Some(disabled_val));
            assert!(
                matches!(parsed, Ok(o) if !o.show_fps_overlay),
                "OWO_SHOW_FPS={disabled_val:?} must keep show_fps_overlay disabled"
            );
        }
    }

    #[test]
    fn parse_args_auto_enables_window_for_app_bundle_and_ignores_psn() {
        let bundle_argv0 = Some("/Applications/OwO Mux.app/Contents/MacOS/owo-mux");

        let bare_launch = parse_args_with_context(bundle_argv0, &[], None);
        assert!(matches!(bare_launch, Ok(o) if o.window && !o.headless));

        let psn_launch = parse_args_with_context(bundle_argv0, &["-psn_0_123456".to_owned()], None);
        assert!(matches!(psn_launch, Ok(o) if o.window && !o.headless));

        let psn_with_biome = parse_args_with_context(
            bundle_argv0,
            &[
                "-psn_0_987654".to_owned(),
                "--biome".to_owned(),
                "ancient-temple".to_owned(),
            ],
            None,
        );
        assert!(matches!(
            psn_with_biome,
            Ok(ref o) if o.window && o.capture_state.biome.as_deref() == Some("ancient-temple")
        ));

        let explicit_headless =
            parse_args_with_context(bundle_argv0, &["--headless".to_owned()], None);
        assert!(matches!(explicit_headless, Ok(o) if o.headless && !o.window));

        let explicit_capture = parse_args_with_context(
            bundle_argv0,
            &["--headless-capture".to_owned(), "/tmp/cap.png".to_owned()],
            None,
        );
        assert!(matches!(
            explicit_capture,
            Ok(o) if o.headless_capture.is_some() && !o.window
        ));

        for flag in ["--version", "-V", "--help", "-h"] {
            let parsed = parse_args_with_context(bundle_argv0, &[flag.to_owned()], None);
            assert!(
                matches!(parsed, Ok(o) if !o.window && (o.show_version || o.show_help)),
                "bundle launch with {flag} must not auto-enable --window"
            );
        }

        let cli_bare = parse_args_with_context(Some("/usr/local/libexec/owo-mux"), &[], None);
        assert!(matches!(cli_bare, Ok(o) if !o.window && !o.headless));

        let cli_psn = parse_args_with_context(
            Some("/usr/local/libexec/owo-mux"),
            &["-psn_0_42".to_owned()],
            None,
        );
        assert!(matches!(cli_psn, Ok(o) if !o.window));

        assert!(parse_args_with_context(bundle_argv0, &["-psn".to_owned()], None).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn view_class_registers_accepts_first_mouse_selector() {
        assert_eq!(
            macos_window::view_class_registers_accepts_first_mouse().ok(),
            Some(true),
            "OwoMuxView must register acceptsFirstMouse: returning YES (1i8) for single-click unfocused focus"
        );
        assert_eq!(macos_window::accepts_first_mouse_for_modifiers(0), 1);
        assert_eq!(macos_window::accepts_first_mouse_for_modifiers(1 << 17), 1);
        assert_eq!(
            macos_window::accepts_first_mouse_for_modifiers(1 << 20),
            0,
            "background Cmd+Click must return NO so cmd_held never sticks on an unfocused window"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn view_class_registers_right_mouse_down_selector() {
        assert_eq!(
            macos_window::view_class_registers_right_mouse_down().ok(),
            Some(true),
            "OwoMuxView must register rightMouseDown: selector"
        );
        assert_eq!(
            macos_window::view_class_disables_periodic_dragging_updates().ok(),
            Some(true),
            "OwoMuxView must register wantsPeriodicDraggingUpdates returning NO (0i8)"
        );
        let drag_types = macos_window::supported_drag_type_names();
        for required in [
            "public.file-url",
            "public.png",
            "public.tiff",
            "public.url",
            "public.utf8-plain-text",
        ] {
            assert!(
                drag_types.iter().any(|t| t == required),
                "registered dragged types must include {required}, got {drag_types:?}"
            );
        }
        assert!(
            drag_types
                .iter()
                .any(|t| t.contains("promise") || t.contains("Promise")),
            "registered dragged types must include NSFilePromiseReceiver.readableDraggedTypes, got {drag_types:?}"
        );
        let promise_root =
            std::env::temp_dir().join(format!("owo-mux-promise-block-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&promise_root);
        assert_eq!(
            macos_window::verify_promise_block_copy_and_dispose(&promise_root).ok(),
            Some(true),
            "PromiseReaderBlock copy/dispose lifecycle must clean up promise staging dir"
        );
        let _ = std::fs::remove_dir_all(&promise_root);
        assert_eq!(
            macos_window::verify_tiff_to_png_conversion().ok(),
            Some(true),
            "NSBitmapImageRep TIFF->PNG conversion must produce valid PNG bytes"
        );
        assert!(macos_window::is_remote_transfer_url(
            "sftp://deploy@prod/var/log/a.log"
        ));
        assert!(macos_window::is_remote_transfer_url(
            "SSH://dev@box/srv/repo"
        ));
        assert!(!macos_window::is_remote_transfer_url(
            "https://example.com/img.png"
        ));
        assert!(!macos_window::is_remote_transfer_url("file:///tmp/a.png"));
        assert_eq!(
            macos_window::view_class_registers_ime_and_mouse_selectors().ok(),
            Some(true),
            "OwoMuxView must register NSTextInputClient and middle/right mouse selectors"
        );
        assert_eq!(
            macos_window::target_class_registers_occlusion_selector().ok(),
            Some(true),
            "OwoMuxWindowTarget must register windowDidChangeOcclusionState: for 0 Hz occlusion pause"
        );
        assert_eq!(
            macos_window::target_class_registers_wake_selector().ok(),
            Some(true),
            "OwoMuxWindowTarget must register workspaceDidWake: for NSWorkspaceDidWakeNotification -> ptyd.box_wake"
        );
        assert_eq!(
            macos_window::target_class_registers_live_resize_and_screen_selectors().ok(),
            Some(true),
            "OwoMuxWindowTarget must register windowWillStartLiveResize:, windowDidEndLiveResize:, and windowDidChangeScreen:"
        );
        assert_eq!(
            macos_window::target_class_registers_screensaver_power_selectors().ok(),
            Some(true),
            "OwoMuxWindowTarget must register workspaceScreensDidSleep: and workspaceScreensDidWake: for immediate PreventUserIdleDisplaySleep release"
        );
        assert_eq!(
            macos_window::target_class_registers_stage_and_workspace_selectors().ok(),
            Some(true),
            "OwoMuxWindowTarget must register all 10 stage/window/workspace/app visibility selectors for mux.stage"
        );
        assert_eq!(macos_window::macos_special_key_name(122), Some("F1"));
        assert_eq!(macos_window::macos_special_key_name(111), Some("F12"));
        assert_eq!(macos_window::macos_special_key_name(114), Some("Insert"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ime_candidate_rect_converts_top_left_logical_to_appkit_bottom_left_screen() {
        let cursor = owo_mux::render_target::Rect::new(260.0, 120.0, 8.06, 21.0);
        let (sx, sy, sw, sh) =
            macos_window::logical_cursor_rect_to_screen_rect(cursor, 900.0, (100.0, 50.0));
        assert!((sx - 360.0).abs() < 1e-6);
        assert!((sy - (50.0 + 900.0 - 141.0)).abs() < 1e-6);
        assert!((sw - 8.06).abs() < 1e-6);
        assert!((sh - 21.0).abs() < 1e-6);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn option_as_alt_discriminates_left_and_right_option_bits() {
        let opt_bit: usize = 1 << 19;
        let left_only = opt_bit | macos_window::NX_DEVICE_LALT_KEY_MASK;
        let right_only = opt_bit | macos_window::NX_DEVICE_RALT_KEY_MASK;
        let both = left_only | macos_window::NX_DEVICE_RALT_KEY_MASK;

        // Default (false, false): neither Option acts as Alt so non-US symbols & dead keys work.
        assert!(!macos_window::option_flags_act_as_alt(
            left_only, false, false
        ));
        assert!(!macos_window::option_flags_act_as_alt(
            right_only, false, false
        ));

        // Left-only Option-as-Alt: Left sends Alt, Right preserves macOS composed characters.
        assert!(macos_window::option_flags_act_as_alt(
            left_only, true, false
        ));
        assert!(!macos_window::option_flags_act_as_alt(
            right_only, true, false
        ));

        // Right-only Option-as-Alt: Right sends Alt, Left preserves macOS composed characters.
        assert!(!macos_window::option_flags_act_as_alt(
            left_only, false, true
        ));
        assert!(macos_window::option_flags_act_as_alt(
            right_only, false, true
        ));

        // Both held or synthetic generic Option bit follows OR of preferences.
        assert!(macos_window::option_flags_act_as_alt(both, true, false));
        assert!(macos_window::option_flags_act_as_alt(opt_bit, false, true));
        assert!(!macos_window::option_flags_act_as_alt(0, true, true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scroll_delta_scaling_preserves_fractional_deltas_and_scales_horizontal_dx() {
        // Small fractional trackpad deltas (< 0.01 after scaling) must NOT be dropped.
        let small = macos_window::scale_scroll_deltas(0.06, 0.06, true);
        assert!(matches!(
            small,
            Some((dx, dy)) if (dx - 0.005).abs() < 1e-9 && (dy - 0.005).abs() < 1e-9
        ));
        // Horizontal-only trackpad scroll must flow through even when dy == 0.
        let horiz = macos_window::scale_scroll_deltas(12.0, 0.0, true);
        assert!(matches!(
            horiz,
            Some((dx, dy)) if (dx - 1.0).abs() < 1e-9 && dy == 0.0
        ));
        // Discrete wheel scales both axes by 3x; zero/NaN returns None.
        let wheel = macos_window::scale_scroll_deltas(-1.0, 2.0, false);
        assert!(matches!(
            wheel,
            Some((dx, dy)) if (dx + 3.0).abs() < 1e-9 && (dy - 6.0).abs() < 1e-9
        ));
        assert_eq!(macos_window::scale_scroll_deltas(0.0, 0.0, true), None);
        assert_eq!(
            macos_window::scale_scroll_deltas(f64::NAN, f64::INFINITY, true),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn window_capture_target_shares_single_metal_renderer_and_registers_memory_pressure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let shared = Arc::new(Mutex::new(MetalSceneRenderer::new()?));
        let target = macos_window::WindowCaptureTarget::new(Arc::clone(&shared));
        assert!(Arc::ptr_eq(target.shared_renderer(), &shared));
        assert_eq!(Arc::strong_count(&shared), 2);
        assert!(!target.backend_name().is_empty());

        let guard = macos_window::register_memory_pressure_source()?;
        drop(guard);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ime_composition_state_skips_preedit_clear_when_already_empty() {
        let mut ime = macos_window::ImeCompositionState {
            marked_text: String::new(),
            handled_keydown: false,
            is_repeat: true,
        };
        assert!(
            !ime.clear_marked(),
            "empty marked_text must skip sync_ime_preedit_to_runtime(None)"
        );
        assert!(ime.handled_keydown);
        assert!(ime.is_repeat);

        ime.marked_text = "かな".to_owned();
        ime.handled_keydown = false;
        assert!(
            ime.clear_marked(),
            "non-empty marked_text must clear IME preedit on commit/unmark"
        );
        assert!(ime.marked_text.is_empty());
        assert!(ime.handled_keydown);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn needs_pty_poll_driver_wakes_on_unarmed_kqueue_or_queued_outbound_bytes() {
        assert!(!macos_window::needs_pty_poll_driver(true, 0));
        assert!(macos_window::needs_pty_poll_driver(true, 1));
        assert!(macos_window::needs_pty_poll_driver(false, 0));
        assert!(macos_window::needs_pty_poll_driver(false, 8));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn classify_input_wake_action_defers_pre_echo_for_pure_pty_and_marks_dirty_on_local_ui_delta() {
        use owo_ctl::InjectEvent;
        use owo_mux::headless::DispatchedInput;
        use owo_mux::left_rail::KeybarKeyId;
        use owo_mux::shell::{PanelFocus, ShellInjectOutcome};
        use owo_mux::MonitorOverlay;

        let base_snap = macos_window::LocalUiInputSnapshot {
            attached: true,
            scroll_offset: 0,
            overlay_fp: 42,
            focused_panel: None,
            cursor_blink_visible: true,
            hold_delete_active: false,
            pressed_keycap: None,
            right_panel_open: false,
            term_generation: 10,
            has_pending_chords: false,
            display_awake_active: false,
            screensaver_phase: owo_mux::screensaver::ScreensaverPhase::Inactive,
        };
        let make_outcome = |actions: &[&str]| ShellInjectOutcome {
            dispatched: actions
                .iter()
                .map(|a| DispatchedInput {
                    timestamp_ms: 1,
                    action: (*a).to_owned(),
                    hit_target_id: Some("terminal_viewport".to_owned()),
                    point: None,
                })
                .collect(),
            end_clock_ms: 1,
            focused_id: Some("terminal_viewport".to_owned()),
            monitor_overlay: MonitorOverlay::Closed,
            settings_open: false,
            command_palette_open: false,
            helper_modal_open: false,
            session_picker_open: false,
            buddy_picker_open: false,
            ticket_modal_open: false,
            auth_popover_open: false,
            right_panel_open: false,
            hold_delete_triggered: false,
        };

        let text_ev = [InjectEvent::Text {
            text: "a".to_owned(),
        }];
        assert_eq!(
            macos_window::classify_input_wake_action(
                &text_ev,
                &make_outcome(&["text:pty_stream"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::RecordPtyActivityOnly
        );
        let tap_ev = [InjectEvent::KeyTap {
            key: "Enter".to_owned(),
            modifiers: Vec::new(),
            count: 1,
        }];
        for action in [
            "key_tap:enter->pty",
            "key_tap:backspace->pty",
            "ctrl:c->pty",
            "alt:b->pty",
            "chord:cmd+backspace->pty_kill_line",
        ] {
            assert_eq!(
                macos_window::classify_input_wake_action(
                    &tap_ev,
                    &make_outcome(&[action]),
                    base_snap,
                    base_snap,
                    false,
                ),
                macos_window::InputWakeAction::RecordPtyActivityOnly,
                "pure PTY action {action} must defer pre-echo dirty repaint"
            );
        }
        let esc_ev = [
            InjectEvent::KeyDown {
                key: "Escape".to_owned(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyTap {
                key: "Escape".to_owned(),
                modifiers: Vec::new(),
                count: 1,
            },
        ];
        assert_eq!(
            macos_window::classify_input_wake_action(
                &esc_ev,
                &make_outcome(&["key_down:escape", "key_tap:escape->pty"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::RecordPtyActivityOnly
        );

        let key_up_ev = [InjectEvent::KeyUp {
            key: "a".to_owned(),
            modifiers: Vec::new(),
        }];
        assert_eq!(
            macos_window::classify_input_wake_action(
                &key_up_ev,
                &make_outcome(&["key_up:a"]),
                base_snap,
                base_snap,
                true,
            ),
            macos_window::InputWakeAction::RecordPtyActivityOnly
        );
        assert_eq!(
            macos_window::classify_input_wake_action(
                &key_up_ev,
                &make_outcome(&["key_up:a"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::NoOp
        );
        let cmd_key_up_ev = [InjectEvent::KeyUp {
            key: "k".to_owned(),
            modifiers: vec!["cmd".to_owned()],
        }];
        assert_eq!(
            macos_window::classify_input_wake_action(
                &cmd_key_up_ev,
                &make_outcome(&["key_up:k"]),
                base_snap,
                base_snap,
                true,
            ),
            macos_window::InputWakeAction::NoOp
        );

        let mutated_snapshots = [
            (
                "overlay_fp",
                macos_window::LocalUiInputSnapshot {
                    overlay_fp: 99,
                    ..base_snap
                },
            ),
            (
                "scroll_offset",
                macos_window::LocalUiInputSnapshot {
                    scroll_offset: 12,
                    ..base_snap
                },
            ),
            (
                "cursor_blink",
                macos_window::LocalUiInputSnapshot {
                    cursor_blink_visible: false,
                    ..base_snap
                },
            ),
            (
                "focused_panel",
                macos_window::LocalUiInputSnapshot {
                    focused_panel: Some(PanelFocus::LeftRail),
                    ..base_snap
                },
            ),
            (
                "detached",
                macos_window::LocalUiInputSnapshot {
                    attached: false,
                    ..base_snap
                },
            ),
            (
                "hold_delete",
                macos_window::LocalUiInputSnapshot {
                    hold_delete_active: true,
                    ..base_snap
                },
            ),
            (
                "pressed_keycap",
                macos_window::LocalUiInputSnapshot {
                    pressed_keycap: Some(KeybarKeyId::CmdK),
                    ..base_snap
                },
            ),
            (
                "display_awake",
                macos_window::LocalUiInputSnapshot {
                    display_awake_active: true,
                    ..base_snap
                },
            ),
            (
                "screensaver_phase",
                macos_window::LocalUiInputSnapshot {
                    screensaver_phase: owo_mux::screensaver::ScreensaverPhase::Active,
                    ..base_snap
                },
            ),
        ];
        for (label, changed) in mutated_snapshots {
            assert_eq!(
                macos_window::classify_input_wake_action(
                    &text_ev,
                    &make_outcome(&["text:pty_stream"]),
                    base_snap,
                    changed,
                    false,
                ),
                macos_window::InputWakeAction::MarkDirty,
                "local UI change '{label}' must force MarkDirty"
            );
        }

        assert_eq!(
            macos_window::classify_input_wake_action(
                &text_ev,
                &make_outcome(&["text:command_palette"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::MarkDirty
        );
        assert_eq!(
            macos_window::classify_input_wake_action(
                &tap_ev,
                &make_outcome(&["key_tap:pageup->scroll"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::MarkDirty
        );
        let click_ev = [InjectEvent::PointerClick {
            x: 10.0,
            y: 10.0,
            button: Some("left".to_owned()),
            count: 1,
            target_id: None,
            meta: false,
        }];
        assert_eq!(
            macos_window::classify_input_wake_action(
                &click_ev,
                &make_outcome(&["text:pty_stream"]),
                base_snap,
                base_snap,
                false,
            ),
            macos_window::InputWakeAction::MarkDirty
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_app_icon_decodes_as_valid_multi_rep_nsimage() {
        let reps = macos_window::embedded_app_icon_rep_count();
        assert!(
            matches!(reps, Ok(n) if n >= 5),
            "embedded AppIcon.icns must decode into a valid multi-size NSImage, got {reps:?}"
        );
    }

    #[test]
    fn resolve_app_bundle_for_relaunch_prefers_enclosing_or_installed_app_bundle() {
        let root =
            std::env::temp_dir().join(format!("owo-mux-relaunch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let app_dir = root.join("OwO Mux.app");
        let macos_dir = app_dir.join("Contents").join("MacOS");
        assert!(std::fs::create_dir_all(&macos_dir).is_ok());
        let bundled_bin = macos_dir.join("owo-mux");
        let _ = std::fs::write(&bundled_bin, b"");
        let bare_bin = root
            .join("releases")
            .join("current")
            .join("bin")
            .join("owo-mux");
        let symlink_target = root
            .join("releases")
            .join("current")
            .join("bin")
            .join("owo-mux-link");
        if let Some(parent) = symlink_target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&bundled_bin, &symlink_target);

        // 1. Target inside `.app/Contents/MacOS/owo-mux` resolves directly to `.app`.
        assert_eq!(
            resolve_app_bundle_for_relaunch(&bundled_bin, None, &[]),
            Some(app_dir.clone())
        );
        // 2. Bare target with `current_exe` inside `.app` resolves to enclosing `.app`.
        assert_eq!(
            resolve_app_bundle_for_relaunch(&bare_bin, Some(&bundled_bin), &[]),
            Some(app_dir.clone())
        );
        // 3. Symlinked target resolving to `.app/Contents/MacOS/owo-mux` finds `OwO Mux.app` in search dirs.
        assert_eq!(
            resolve_app_bundle_for_relaunch(
                &symlink_target,
                Some(&bare_bin),
                std::slice::from_ref(&root)
            ),
            Some(app_dir.clone())
        );
        // 4. Unrelated bare dev binary does NOT hijack to `/Applications/OwO Mux.app`.
        assert_eq!(
            resolve_app_bundle_for_relaunch(
                &bare_bin,
                Some(&bare_bin),
                std::slice::from_ref(&root)
            ),
            None
        );
        // 5. Bare target with no `.app` anywhere returns None (falls back to exec).
        assert_eq!(
            resolve_app_bundle_for_relaunch(&bare_bin, Some(&bare_bin), &[]),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
