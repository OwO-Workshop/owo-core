//! `owo-mux` binary entrypoint wiring [`MuxSlotBridge`] (`SlotCanvas` + `AtlasCache`),
//! [`MuxSkin`], [`MuxAudioEngine`], [`FramePacer`], and [`BoringShell`] for both
//! headless (`--headless`, `--headless-capture`) and windowed (`--window`) execution
//! (`OwO-Workshop/owo-core-v2#12`, `CHARTER.md` §§5, 9, 10).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_ctl::{CaptureRequest, Clock, UptimeClock, resolve_socket_path};
use owo_mux::TARGET_REFRESH_HZ;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::render_target::{
    ActivationPolicy, MetalOffscreenTarget, MuxRenderTarget, RenderBackendInfo, RenderError,
    RenderScene, RenderedFrame, validate_dimensions,
};
use owo_mux::runtime_bridge::{MuxRuntime, run_owod_mux_loop};
use serde_json::{Map, Value};

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    headless_capture: Option<Option<String>>,
    headless: bool,
    window: bool,
    socket: Option<PathBuf>,
    owo_home: Option<PathBuf>,
    buddy_installed: bool,
    fun_mode: bool,
    boring_mode: bool,
    show_version: bool,
    show_help: bool,
}

fn parse_args(args: &[String]) -> Result<CliOpts, String> {
    let mut opts = CliOpts::default();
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
            "--buddy-installed" => {
                opts.buddy_installed = true;
                idx += 1;
            }
            "--fun" => {
                opts.fun_mode = true;
                opts.boring_mode = false;
                idx += 1;
            }
            "--boring" => {
                opts.boring_mode = true;
                opts.fun_mode = false;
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
                let next_val = args
                    .get(idx + 1)
                    .filter(|s| !s.starts_with('-'))
                    .cloned();
                idx += if next_val.is_some() { 2 } else { 1 };
                opts.headless_capture = Some(next_val);
            }
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
    }
    if opts.headless && opts.window {
        return Err("--headless and --window cannot be combined".to_owned());
    }
    Ok(opts)
}

const USAGE: &str = "\
owo-mux — 120Hz Apple Silicon Variant #16 display viewer (service_id = \"mux\")

Usage:
  owo-mux [OPTIONS]

Options:
  --headless                    Connect to owod.sock headlessly with MetalOffscreenTarget + MuxSlotBridge
  --window                      Launch live macOS AppKit NSWindow host wired with MuxSlotBridge
  --headless-capture [out.png]  Render one offscreen Metal PNG via wired BoringShell + MuxSlotBridge
  --socket <path>               Path to owod.sock (defaults to resolved owo-ctl socket)
  --owo-home <path>             Override $OWO_HOME for captures directory
  --buddy-installed             Mark optional owo-buddy component present
  --fun                         Request Fun display.mode (requires --buddy-installed)
  --boring                      Force 100% Boring display.mode (default)
  -V, --version                 Print version and protocol metadata
  -h, --help                    Print this help message";

/// Software scene rasterizer used by `--window` mode so windowed presentation runs under
/// `NSApplicationActivationPolicyRegular` without conflicting with `MetalOffscreenTarget`'s
/// `Prohibited` activation policy, while still honoring [`MuxRenderTarget`] for RPC capture.
struct WindowSceneRasterTarget;

impl WindowSceneRasterTarget {
    fn rasterize_rgba(scene: &RenderScene) -> Result<(u32, u32, Vec<u8>), RenderError> {
        let (phys_w, phys_h) = validate_dimensions(scene.logical_width, scene.logical_height, scene.scale)?;
        let len = (phys_w as usize)
            .checked_mul(phys_h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(RenderError::InvalidDimensions {
                width: scene.logical_width,
                height: scene.logical_height,
                scale: scene.scale,
            })?;
        let mut rgba = vec![0u8; len];
        let clear = [
            scene.clear_color.r,
            scene.clear_color.g,
            scene.clear_color.b,
            scene.clear_color.a,
        ];
        for px in rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&clear);
        }
        let scale = scene.scale;
        for q in &scene.quads {
            if !q.x.is_finite() || !q.y.is_finite() || !q.width.is_finite() || !q.height.is_finite() {
                continue;
            }
            let x0 = ((q.x * scale).floor().max(0.0) as usize).min(phys_w as usize);
            let y0 = ((q.y * scale).floor().max(0.0) as usize).min(phys_h as usize);
            let x1 = (((q.x + q.width) * scale).ceil().max(0.0) as usize).min(phys_w as usize);
            let y1 = (((q.y + q.height) * scale).ceil().max(0.0) as usize).min(phys_h as usize);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let fg = [q.color.r, q.color.g, q.color.b, q.color.a];
            for py in y0..y1 {
                let row_off = py * (phys_w as usize);
                for px in x0..x1 {
                    let dst = (row_off + px) * 4;
                    rgba[dst..dst + 4].copy_from_slice(&fg);
                }
            }
        }
        Ok((phys_w, phys_h, rgba))
    }
}

impl MuxRenderTarget for WindowSceneRasterTarget {
    fn render_frame(&mut self, scene: &RenderScene) -> Result<RenderedFrame, RenderError> {
        let started = std::time::Instant::now();
        let (width, height, rgba_pixels) = Self::rasterize_rgba(scene)?;
        let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
        Ok(RenderedFrame {
            width,
            height,
            logical_width: scene.logical_width,
            logical_height: scene.logical_height,
            scale: scene.scale,
            rgba_pixels,
            render_ms,
            backend: RenderBackendInfo {
                device_name: "WindowSceneRasterTarget".to_owned(),
                activation_policy: ActivationPolicy::Prohibited,
            },
        })
    }

    fn backend_name(&self) -> &str {
        "WindowSceneRasterTarget"
    }
}

#[cfg(target_os = "macos")]
mod macos_window {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use owo_ctl::UptimeClock;
    use owo_mux::audio_queue::CoreAudioBackend;
    use owo_mux::frame_pacing::{FrameAction, WindowOcclusionState};
    use owo_mux::render_target::{
        DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, RenderError, RenderScene,
    };
    use owo_mux::runtime_bridge::MuxRuntime;
    use owo_mux::shell::WindowSurfaceSeam;

    use super::WindowSceneRasterTarget;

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

    unsafe extern "C" fn release_rgba_buffer(
        _info: Option<NonNull<c_void>>,
        data: *const c_void,
        size: usize,
    ) {
        if !data.is_null() && size > 0 {
            // SAFETY: Allocated with `Vec::into_boxed_slice` + `Box::into_raw`.
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(data.cast_mut().cast::<u8>(), size);
            let _ = unsafe { Box::from_raw(slice_ptr) };
        }
    }

    /// Live macOS AppKit `NSWindow` surface implementing [`WindowSurfaceSeam`].
    struct AppKitWindowSurface {
        image_view_ptr: usize,
        window_ptr: usize,
        logical_w: u32,
        logical_h: u32,
        scale: f64,
    }

    impl AppKitWindowSurface {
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
    }

    impl WindowSurfaceSeam for AppKitWindowSurface {
        fn logical_size(&self) -> (u32, u32) {
            (self.logical_w, self.logical_h)
        }

        fn backing_scale(&self) -> f64 {
            self.scale
        }

        fn present_scene(&mut self, scene: &RenderScene) -> Result<(), RenderError> {
            let (phys_w, phys_h, rgba) = WindowSceneRasterTarget::rasterize_rgba(scene)?;
            let len = rgba.len();
            let boxed: Box<[u8]> = rgba.into_boxed_slice();
            let raw_ptr = Box::into_raw(boxed).cast::<u8>().cast_const().cast::<c_void>();

            // SAFETY: `release_rgba_buffer` reclaims the boxed slice when CoreGraphics finishes.
            let Some(provider) =
                (unsafe { CGDataProviderCreateWithData(None, raw_ptr, len, release_rgba_buffer) })
            else {
                unsafe { release_rgba_buffer(None, raw_ptr, len) };
                return Err(RenderError::CommandExecution("CGDataProviderCreateWithData failed".into()));
            };
            // SAFETY: Standard device RGB color space.
            let Some(space) = (unsafe { CGColorSpaceCreateDeviceRGB() }) else {
                unsafe { CGDataProviderRelease(provider) };
                return Err(RenderError::CommandExecution("CGColorSpaceCreateDeviceRGB failed".into()));
            };
            let bytes_per_row = (phys_w as usize) * 4;
            // SAFETY: `provider` holds exact `phys_w * phys_h * 4` RGBA8 pixels.
            let cg_image = unsafe {
                CGImageCreate(
                    phys_w as usize,
                    phys_h as usize,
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
                return Err(RenderError::CommandExecution("CGImageCreate failed".into()));
            };

            let ns_img_cls = get_class(c"NSImage")?;
            let sel_alloc = get_sel(c"alloc")?;
            let sel_init_cg = get_sel(c"initWithCGImage:size:")?;
            let sel_set_img = get_sel(c"setImage:")?;
            let size = NSSize {
                width: f64::from(scene.logical_width),
                height: f64::from(scene.logical_height),
            };
            let Some(image_view) = NonNull::new(self.image_view_ptr as *mut c_void) else {
                unsafe { CGImageRelease(cg_img) };
                return Err(RenderError::CommandExecution("null NSImageView handle".into()));
            };
            // SAFETY: Allocates NSImage from `cg_img`, sets on `NSImageView`, releases both.
            unsafe {
                if let Some(alloc_img) = msg_send!(ns_img_cls, sel_alloc => Option<NonNull<c_void>>) {
                    if let Some(ns_img) = msg_send!(
                        alloc_img,
                        sel_init_cg,
                        (cg_img, NonNull<c_void>),
                        (size, NSSize) => Option<NonNull<c_void>>
                    ) {
                        msg_send!(image_view, sel_set_img, (ns_img, NonNull<c_void>) => ());
                        objc_release(ns_img);
                    }
                }
                CGImageRelease(cg_img);
            }
            Ok(())
        }
    }

    struct ActiveWindowUi {
        runtime: Arc<Mutex<MuxRuntime<WindowSceneRasterTarget, UptimeClock, CoreAudioBackend>>>,
        surface: AppKitWindowSurface,
        app_ptr: usize,
        timer_ptr: usize,
        shutdown: Arc<AtomicBool>,
        started_at: std::time::Instant,
    }

    static ACTIVE_MUX_UI: OnceLock<Mutex<Option<ActiveWindowUi>>> = OnceLock::new();
    static MUX_TARGET_CLS: OnceLock<Result<usize, String>> = OnceLock::new();

    fn stop_runloop(app: NonNull<c_void>, timer: Option<NonNull<c_void>>) {
        if let Some(t) = timer {
            if let Ok(sel_inv) = get_sel(c"invalidate") {
                // SAFETY: Breaks timer retain cycle.
                unsafe { msg_send!(t, sel_inv => ()) };
            }
        }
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

    unsafe extern "C" fn on_window_close(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _notif: Option<NonNull<c_void>>,
    ) {
        let mut stop_info: Option<(NonNull<c_void>, Option<NonNull<c_void>>)> = None;
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    ui.shutdown.store(true, Ordering::Release);
                    let app = NonNull::new(ui.app_ptr as *mut c_void);
                    let timer = NonNull::new(ui.timer_ptr as *mut c_void);
                    ui.timer_ptr = 0;
                    if let Some(a) = app {
                        stop_info = Some((a, timer));
                    }
                }
            }
        }
        if let Some((app, timer)) = stop_info {
            stop_runloop(app, timer);
        }
    }

    unsafe extern "C" fn on_frame_timer(
        _this: NonNull<c_void>,
        _cmd: NonNull<c_void>,
        _timer: Option<NonNull<c_void>>,
    ) {
        let _pool = AutoreleasePool::push();
        let mut stop_info: Option<(NonNull<c_void>, Option<NonNull<c_void>>)> = None;
        if let Some(slot) = ACTIVE_MUX_UI.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(ref mut ui) = *guard {
                    if ui.shutdown.load(Ordering::Acquire) {
                        let app = NonNull::new(ui.app_ptr as *mut c_void);
                        let timer = NonNull::new(ui.timer_ptr as *mut c_void);
                        ui.timer_ptr = 0;
                        if let Some(a) = app {
                            stop_info = Some((a, timer));
                        }
                    } else {
                        let occ = ui.surface.query_occlusion();
                        let now_ns = u64::try_from(ui.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        if let Ok(mut rt) = ui.runtime.lock() {
                            rt.pacer_mut()
                                .set_occluded(occ == WindowOcclusionState::Occluded);
                            let demand = if rt.minigame_active() {
                                owo_mux::frame_pacing::ActivityDemand::InteractiveStream {
                                    desired_hz: 60,
                                }
                            } else {
                                owo_mux::frame_pacing::ActivityDemand::DiscreteDirty
                            };
                            if matches!(
                                rt.pacer_mut().poll_frame(now_ns, demand),
                                FrameAction::RenderNow { .. }
                            ) {
                                let _ = rt.render_window_frame(&mut ui.surface);
                                let done_ns =
                                    u64::try_from(ui.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
                                let _ = rt.pacer_mut().finish_frame(done_ns);
                            }
                        }
                    }
                }
            }
        }
        if let Some((app, timer)) = stop_info {
            stop_runloop(app, timer);
        }
    }

    fn ensure_target_class() -> Result<NonNull<c_void>, RenderError> {
        let cached = MUX_TARGET_CLS.get_or_init(|| {
            let root = get_class(c"NSObject").map_err(|e| e.to_string())?;
            let cls = unsafe { objc_allocateClassPair(root, c"OwoMuxWindowTarget".as_ptr(), 0) }
                .ok_or_else(|| "objc_allocateClassPair failed".to_owned())?;
            let sel_tick = get_sel(c"onFrameTimer:").map_err(|e| e.to_string())?;
            let sel_close = get_sel(c"windowWillClose:").map_err(|e| e.to_string())?;
            unsafe {
                let _ = class_addMethod(cls, sel_tick, on_frame_timer as *const c_void, c"v@:@".as_ptr());
                let _ = class_addMethod(cls, sel_close, on_window_close as *const c_void, c"v@:@".as_ptr());
                objc_registerClassPair(cls);
            }
            Ok(cls.as_ptr() as usize)
        });
        match cached {
            Ok(raw) => NonNull::new(*raw as *mut c_void)
                .ok_or_else(|| RenderError::CommandExecution("null target class".into())),
            Err(msg) => Err(RenderError::CommandExecution(msg.clone())),
        }
    }

    pub fn run_live_appkit_window(
        runtime: Arc<Mutex<MuxRuntime<WindowSceneRasterTarget, UptimeClock, CoreAudioBackend>>>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<(), RenderError> {
        let _pool = AutoreleasePool::push();
        let app_cls = get_class(c"NSApplication")?;
        let sel_shared = get_sel(c"sharedApplication")?;
        // SAFETY: Valid NSApplication singleton on main thread.
        let app = unsafe { msg_send!(app_cls, sel_shared => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("sharedApplication nil".into()))?;
        let sel_policy = get_sel(c"setActivationPolicy:")?;
        unsafe {
            let _: i8 = msg_send!(app, sel_policy, (NS_APPLICATION_ACTIVATION_POLICY_REGULAR, isize) => i8);
        }

        let target_cls = ensure_target_class()?;
        let sel_new = get_sel(c"new")?;
        // SAFETY: Allocates retained OwoMuxWindowTarget instance.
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
        let style = NS_WINDOW_STYLE_TITLED | NS_WINDOW_STYLE_CLOSABLE | NS_WINDOW_STYLE_MINIATURIZABLE;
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
        let title = rust_to_nsstring("OwO Mux")?;
        unsafe {
            msg_send!(window.as_non_null(), sel_set_title, (title, NonNull<c_void>) => ());
            msg_send!(window.as_non_null(), sel_set_rel, (0i8, i8) => ());
            msg_send!(window.as_non_null(), sel_set_del, (target.as_non_null(), NonNull<c_void>) => ());
        }

        let iv_cls = get_class(c"NSImageView")?;
        let iv_alloc = unsafe { msg_send!(iv_cls, sel_alloc => Option<NonNull<c_void>>) }
            .ok_or_else(|| RenderError::CommandExecution("NSImageView alloc nil".into()))?;
        let content_rect = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: f64::from(w),
                height: f64::from(h),
            },
        };
        let sel_init_frame = get_sel(c"initWithFrame:")?;
        let iv_ptr = unsafe {
            msg_send!(iv_alloc, sel_init_frame, (content_rect, NSRect) => Option<NonNull<c_void>>)
        }
        .ok_or_else(|| RenderError::CommandExecution("NSImageView init nil".into()))?;
        let image_view = OwnedObjc::from_owned(iv_ptr);

        let sel_content = get_sel(c"contentView")?;
        let sel_add_sub = get_sel(c"addSubview:")?;
        if let Some(cv) = unsafe { msg_send!(window.as_non_null(), sel_content => Option<NonNull<c_void>>) } {
            unsafe { msg_send!(cv, sel_add_sub, (image_view.as_non_null(), NonNull<c_void>) => ()) };
        }

        let mut surface = AppKitWindowSurface {
            image_view_ptr: image_view.as_non_null().as_ptr() as usize,
            window_ptr: window.as_non_null().as_ptr() as usize,
            logical_w: w,
            logical_h: h,
            scale: 1.0,
        };
        if let Ok(mut rt) = runtime.lock() {
            let _ = rt.render_window_frame(&mut surface);
        }

        let sel_timer = get_sel(c"scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:")?;
        let sel_tick = get_sel(c"onFrameTimer:")?;
        let timer_cls = get_class(c"NSTimer")?;
        let timer = unsafe {
            msg_send!(
                timer_cls,
                sel_timer,
                (1.0 / 120.0, f64),
                (target.as_non_null(), NonNull<c_void>),
                (sel_tick, NonNull<c_void>),
                (None, Option<NonNull<c_void>>),
                (1i8, i8) => Option<NonNull<c_void>>
            )
        }
        .ok_or_else(|| RenderError::CommandExecution("NSTimer schedule failed".into()))?;

        let slot = ACTIVE_MUX_UI.get_or_init(|| Mutex::new(None));
        {
            let mut guard = slot
                .lock()
                .map_err(|_| RenderError::CommandExecution("ui mutex poisoned".into()))?;
            *guard = Some(ActiveWindowUi {
                runtime,
                surface,
                app_ptr: app.as_ptr() as usize,
                timer_ptr: timer.as_ptr() as usize,
                shutdown: Arc::clone(&shutdown),
                started_at: std::time::Instant::now(),
            });
        }

        let sel_front = get_sel(c"makeKeyAndOrderFront:")?;
        let sel_run = get_sel(c"run")?;
        unsafe {
            msg_send!(window.as_non_null(), sel_front, (None, Option<NonNull<c_void>>) => ());
            msg_send!(app, sel_run => ());
        }
        shutdown.store(true, Ordering::Release);
        let mut leftover_timer: Option<NonNull<c_void>> = None;
        if let Ok(mut guard) = slot.lock() {
            if let Some(ui) = guard.take() {
                leftover_timer = NonNull::new(ui.timer_ptr as *mut c_void);
            }
        }
        if let Some(t) = leftover_timer {
            if let Ok(sel_inv) = get_sel(c"invalidate") {
                // SAFETY: Breaks timer retain cycle if run loop exited without `stop_runloop`.
                unsafe { msg_send!(t, sel_inv => ()) };
            }
        }
        // SAFETY: Detach window delegate before `target` drops.
        unsafe {
            msg_send!(window.as_non_null(), sel_set_del, (None, Option<NonNull<c_void>>) => ());
        }
        Ok(())
    }
}

fn build_capture_runtime<C: Clock>(
    opts: &CliOpts,
    clock: C,
) -> Result<MuxRuntime<MetalOffscreenTarget, C, MockAudioBackend>, RenderError> {
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new(clock, target, MockAudioBackend::new(), opts.buddy_installed)?;
    if let Some(ref home) = opts.owo_home {
        rt = rt.with_owo_home(home.clone());
    }
    if opts.fun_mode {
        let mut cfg = Map::new();
        cfg.insert("display.mode".into(), Value::String("fun".into()));
        let _ = rt.apply_config_map(&cfg)?;
    }
    Ok(rt)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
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
            "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal/GPUI viewer, protocol {})",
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
        let res = build_capture_runtime(&opts, UptimeClock::new())
            .and_then(|mut rt| rt.capture(&req))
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
        let rt = match build_capture_runtime(&opts, UptimeClock::new()) {
            Ok(r) => Arc::new(Mutex::new(r)),
            Err(err) => {
                eprintln!("owo-mux headless init error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        return match run_owod_mux_loop(&sock, rt, shutdown) {
            Ok(_) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("owo-mux headless loop error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    if opts.window {
        #[cfg(target_os = "macos")]
        {
            let mut rt = match MuxRuntime::new(
                UptimeClock::new(),
                WindowSceneRasterTarget,
                owo_mux::audio_queue::CoreAudioBackend::new(),
                opts.buddy_installed,
            ) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("owo-mux windowed init error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(ref home) = opts.owo_home {
                rt = rt.with_owo_home(home.clone());
            }
            if opts.fun_mode {
                let mut cfg = Map::new();
                cfg.insert("display.mode".into(), Value::String("fun".into()));
                if let Err(err) = rt.apply_config_map(&cfg) {
                    eprintln!("owo-mux windowed config error: {err}");
                    return ExitCode::FAILURE;
                }
            }
            let rt_arc = Arc::new(Mutex::new(rt));
            let shutdown = Arc::new(AtomicBool::new(false));
            let worker = opts.socket.clone().or_else(|| resolve_socket_path().ok()).and_then(|sock| {
                if !sock.exists() {
                    return None;
                }
                let worker_rt = Arc::clone(&rt_arc);
                let worker_stop = Arc::clone(&shutdown);
                thread::Builder::new()
                    .name("owo-mux-owod".to_owned())
                    .spawn(move || {
                        let _ = run_owod_mux_loop(&sock, worker_rt, worker_stop);
                    })
                    .ok()
            });
            let res = macos_window::run_live_appkit_window(rt_arc, Arc::clone(&shutdown));
            shutdown.store(true, Ordering::Release);
            if let Some(h) = worker {
                let _ = h.join();
            }
            return match res {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("owo-mux window error: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        #[cfg(not(target_os = "macos"))]
        {
            eprintln!("owo-mux --window requires macOS AppKit");
            return ExitCode::FAILURE;
        }
    }

    println!(
        "owo-mux {} ({TARGET_REFRESH_HZ}Hz Metal/GPUI viewer, protocol {})",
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
            "--buddy-installed".into(),
            "--fun".into(),
        ]);
        assert!(matches!(headless, Ok(o) if o.headless && o.buddy_installed && o.fun_mode));
        let windowed = parse_args(&["--window".into()]);
        assert!(matches!(windowed, Ok(o) if o.window && !o.headless));
    }
}
