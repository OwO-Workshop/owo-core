//! Integration spike proving real Apple Silicon offscreen `MTLTexture` rendering and CPU
//! pixel readback under `NSApplicationActivationPolicyProhibited`, plus `mux.capture`
//! atomic `0600` PNG output, `mux.inject`, `MuxSlotBridge`, and deterministic `Clock`
//! (`OwO-Workshop/owo-core-v2#7`, `CHARTER.md` §9).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{CaptureRequest, Clock, InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::headless::{
    AUTH_PILL_HEIGHT, DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN, HeadlessMuxHost, RIGHT_PANEL_WIDTH,
    SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT, sha256_hex,
};
use owo_mux::render_target::{
    ActivationPolicy, ColorRgba, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE,
    DEFAULT_CAPTURE_WIDTH, MetalOffscreenTarget, MuxRenderTarget, MuxSlotBridge, RenderError,
    SceneQuad, SlotDescriptor, ensure_prohibited_activation_policy,
};
use owo_mux::{DisplayMode, MonitorOverlay};

/// RAII temporary directory under `std::env::temp_dir()` cleaned up on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, RenderError> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("owo-mux-mtl-spike-{pid}-{tag}-{id}"));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Validates PNG signature, `IHDR` dimensions, and trailing `IEND` chunk.
fn assert_valid_png(bytes: &[u8], expected_w: u32, expected_h: u32) {
    assert!(bytes.len() > 33, "PNG too small: {} bytes", bytes.len());
    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        "missing PNG magic signature"
    );
    assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert_eq!(width, expected_w, "PNG IHDR width mismatch");
    assert_eq!(height, expected_h, "PNG IHDR height mismatch");
    assert_eq!(
        &bytes[bytes.len() - 12..bytes.len() - 4],
        &[0, 0, 0, 0, b'I', b'E', b'N', b'D'],
        "PNG must terminate with IEND chunk"
    );
}

/// Test `MuxSlotBridge` that renders an animated bright-orange marker in Fun mode only.
struct TestFunSlotBridge {
    pack_rev: u64,
    frame_seq: u64,
}

impl TestFunSlotBridge {
    const fn new() -> Self {
        Self {
            pack_rev: 1,
            frame_seq: 0,
        }
    }
}

impl MuxSlotBridge for TestFunSlotBridge {
    fn slot_id(&self) -> &str {
        "habitat"
    }

    fn sync_frame(
        &mut self,
        now_ms: u64,
        display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        if display_mode != DisplayMode::Fun {
            return Ok(None);
        }
        self.frame_seq = self.frame_seq.saturating_add(1);
        let offset_x = 16.0 + ((now_ms / 100) % 4) as f64 * 12.0;
        let bounds = LayoutRect {
            id: "slot_habitat".into(),
            x: 0.0,
            y: 40.0,
            width: 288.0,
            height: 92.0,
            kind: Some("slot".into()),
            extra: serde_json::Map::new(),
        };
        Ok(Some(SlotDescriptor {
            slot_id: "habitat".into(),
            bounds,
            pack_rev: self.pack_rev,
            display_mode,
            frame_seq: self.frame_seq,
            quads: vec![SceneQuad::new(
                "slot_habitat_sprite",
                "slot_layer",
                offset_x,
                56.0,
                40.0,
                40.0,
                ColorRgba::rgb(255, 140, 32),
            )],
        }))
    }

    fn on_pack_rev(&mut self, pack_rev: u64) {
        self.pack_rev = pack_rev;
    }
}

#[test]
fn offscreen_mtl_texture_renders_under_prohibited_policy_with_non_empty_pixels()
-> Result<(), RenderError> {
    let policy = ensure_prohibited_activation_policy()?;
    assert_eq!(policy, ActivationPolicy::Prohibited);

    let target = MetalOffscreenTarget::new()?;
    assert_eq!(target.activation_policy(), ActivationPolicy::Prohibited);
    assert!(
        !target.backend_name().is_empty(),
        "Metal device name must be non-empty"
    );

    let clock = ManualClock::new(10_000);
    let mut host = HeadlessMuxHost::new(target, clock);
    let (scene, rects) = host.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        DEFAULT_CAPTURE_SCALE,
    )?;
    assert!(!rects.is_empty());

    let mut target = MetalOffscreenTarget::new()?;
    let frame = target.render_frame(&scene)?;
    assert_eq!(frame.width, 2_880);
    assert_eq!(frame.height, 1_800);
    assert_eq!(frame.backend.activation_policy, ActivationPolicy::Prohibited);
    assert!(
        frame.has_non_empty_pixels(),
        "offscreen MTLTexture readback must yield non-empty RGBA pixels"
    );

    // Sample distinct UI regions in physical pixels (2x scale) to prove real GPU rasterization:
    // 1. Auth pill at logical (120..252, 7..33) -> physical center (372, 40) = rgb(36, 98, 72)
    let auth_px = frame.pixel_at(372, 40);
    assert_eq!(auth_px, Some(ColorRgba::rgb(36, 98, 72)));

    // 2. Terminal pane center at logical (700, 450) -> physical (1400, 900) = rgb(14, 16, 20)
    let term_px = frame.pixel_at(1_400, 900);
    assert_eq!(term_px, Some(ColorRgba::rgb(14, 16, 20)));

    // 3. Session tile 0 at logical (140, 170) -> physical (280, 340) = rgb(38, 44, 56)
    let tile_px = frame.pixel_at(280, 340);
    assert_eq!(tile_px, Some(ColorRgba::rgb(38, 44, 56)));

    Ok(())
}

#[test]
fn mux_capture_writes_atomic_0600_png_under_captures_and_rejects_unsafe_paths()
-> Result<(), RenderError> {
    let tmp = TempDir::new("capture")?;
    let target = MetalOffscreenTarget::new()?;
    let clock = ManualClock::new(50_000);
    let mut host = HeadlessMuxHost::new(target, clock).with_owo_home(tmp.path().to_path_buf());

    // 1. Default capture path resolves to <owo_home>/global/captures/ with 0700 dir & 0600 PNG.
    let req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: serde_json::Map::new(),
    };
    let res = host.capture(&req)?;
    res.validate()?;
    assert_eq!(res.width, DEFAULT_CAPTURE_WIDTH);
    assert_eq!(res.height, DEFAULT_CAPTURE_HEIGHT);
    assert_eq!(res.skin, DEFAULT_BORING_SKIN);
    assert_eq!(res.display_mode, "boring");

    let expected_dir = tmp.path().join("global").join("captures");
    let captured_path = PathBuf::from(&res.png_path);
    assert_eq!(captured_path.parent(), Some(expected_dir.as_path()));
    assert_eq!(fs::metadata(&expected_dir)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&captured_path)?.permissions().mode() & 0o777, 0o600);

    let png_bytes = fs::read(&captured_path)?;
    assert_valid_png(&png_bytes, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT);
    assert_eq!(sha256_hex(&png_bytes), res.sha256);

    // Optional proof dump hook used by Step 6 Proof Artifact generation (zero impact when unset).
    if let Ok(proof_out) = std::env::var("OWO_MUX_SPIKE_PROOF_PNG") {
        if !proof_out.is_empty() {
            fs::write(&proof_out, &png_bytes)?;
        }
    }

    // 2. Fail-closed path validation: traversal (`..`), relative paths, and symlink destinations.
    let traversal = CaptureRequest {
        out_path: Some(format!("{}/../escape.png", expected_dir.display())),
        ..req.clone()
    };
    assert!(
        host.capture(&traversal).is_err(),
        "path traversal '..' must be rejected"
    );

    let relative = CaptureRequest {
        out_path: Some("relative/mux.png".into()),
        ..req.clone()
    };
    assert!(
        host.capture(&relative).is_err(),
        "relative capture path must be rejected"
    );

    let symlink_target = tmp.path().join("outside.png");
    let symlink_dest = expected_dir.join("evil-link.png");
    symlink(&symlink_target, &symlink_dest)?;
    let sym_req = CaptureRequest {
        out_path: Some(symlink_dest.to_string_lossy().into_owned()),
        ..req
    };
    assert!(
        host.capture(&sym_req).is_err(),
        "symlink capture destination must be rejected fail-closed"
    );
    assert!(
        !symlink_target.exists(),
        "rejected symlink capture must never create target file"
    );

    Ok(())
}

#[test]
fn mux_inject_and_deterministic_clock_drive_visual_state_and_layout_invariant()
-> Result<(), RenderError> {
    let tmp = TempDir::new("inject")?;
    let target = MetalOffscreenTarget::new()?;
    let clock = ManualClock::new(1_000);
    let shared_clock = clock.clone();
    let mut host = HeadlessMuxHost::new(target, clock).with_owo_home(tmp.path().to_path_buf());

    let base_req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: serde_json::Map::new(),
    };

    // Baseline Boring capture + §3.4 layout geometry verification.
    let boring_cap = host.capture(&base_req)?;
    let boring_rects = boring_cap
        .layout_rects
        .as_ref()
        .ok_or_else(|| RenderError::CommandExecution("missing layout_rects".into()))?;
    fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
        rects.iter().find(|r| r.id == id)
    }

    assert_eq!(
        find_rect(boring_rects, "auth_pill").map(|r| r.height),
        Some(AUTH_PILL_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "status_strip").map(|r| r.height),
        Some(STATUS_STRIP_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "session_tile_0").map(|r| r.height),
        Some(SESSION_TILE_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "session_tile_1").map(|r| r.height),
        Some(SESSION_TILE_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "right_panel").map(|r| r.width),
        Some(RIGHT_PANEL_WIDTH)
    );

    // Fun mode without `owo-buddy` installed stays Boring; with `owo-buddy` installed switches to Fun
    // while keeping §3.4 layout_rects 100% identical!
    host.set_display(DEFAULT_FUN_SKIN, DisplayMode::Fun, false);
    assert_eq!(host.effective_display_mode(), DisplayMode::Boring);

    host.set_display(DEFAULT_FUN_SKIN, DisplayMode::Fun, true);
    assert_eq!(host.effective_display_mode(), DisplayMode::Fun);
    let fun_cap = host.capture(&base_req)?;
    assert_eq!(fun_cap.skin, DEFAULT_FUN_SKIN);
    assert_eq!(fun_cap.display_mode, "fun");
    assert_ne!(
        fun_cap.sha256, boring_cap.sha256,
        "Fun and Boring palettes must produce distinct GPU frames"
    );
    assert_eq!(
        fun_cap.layout_rects.as_ref(),
        Some(boring_rects),
        "§3.4 Strict Layout Invariant: Fun and Boring layout_rects must be identical"
    );

    // Attach `MuxSlotBridge` and verify Fun slot renders onto the Metal texture and animates on Clock advance.
    host.set_slot_bridge(Box::new(TestFunSlotBridge::new()));
    host.notify_pack_rev(42);
    let slot_cap_t0 = host.capture(&base_req)?;
    assert_ne!(
        slot_cap_t0.sha256, fun_cap.sha256,
        "MuxSlotBridge quads must visibly render into offscreen MTLTexture in Fun mode"
    );

    // Inject full keyboard/pointer/hold/text/scroll/drop/clock batch strictly in-process.
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("session_tile_0".into()),
            },
            InjectEvent::KeyTap {
                key: "m".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::AdvanceMs { ms: 200 },
            InjectEvent::KeyTap {
                key: "m".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::Text {
                text: "owo status".into(),
            },
            InjectEvent::Scroll {
                x: 600.0,
                y: 400.0,
                dx: 0.0,
                dy: -24.0,
            },
            InjectEvent::DropFiles {
                x: 0.0,
                y: 0.0,
                paths: vec!["/var/owo/drop-sample.txt".into()],
                target_id: Some("terminal_pane".into()),
            },
            InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: vec![],
                duration_ms: 1_600,
            },
        ],
        extra: serde_json::Map::new(),
    };
    let report = host.inject(&batch)?;
    assert_eq!(report.focused_id.as_deref(), Some("session_tile_0"));
    assert_eq!(report.monitor_overlay, MonitorOverlay::WireInspector);
    assert!(report.hold_delete_triggered);
    assert_eq!(report.end_clock_ms, 2_800);
    assert_eq!(shared_clock.now_ms(), 2_800);
    assert_eq!(host.injector().text_buffer, "owo status");
    assert_eq!(host.injector().scroll_offset, (0.0, -24.0));
    assert_eq!(host.injector().dropped_files.len(), 1);
    assert_eq!(
        host.injector().dropped_files[0].0.as_deref(),
        Some("terminal_pane")
    );

    let after_inject_cap = host.capture(&base_req)?;
    assert_ne!(
        after_inject_cap.sha256, slot_cap_t0.sha256,
        "post-inject WireInspector overlay + focus highlight must visibly change GPU frame"
    );

    Ok(())
}
