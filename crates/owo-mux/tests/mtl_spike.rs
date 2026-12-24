//! Integration spike proving real Apple Silicon offscreen `MTLTexture` rendering and CPU
//! pixel readback under `NSApplicationActivationPolicyProhibited`, plus `mux.capture`
//! atomic `0600` PNG output, `mux.inject`, `MuxSlotBridge`, and deterministic `Clock`
//! (`OwO-Workshop/owo-core-v2#7`, `CHARTER.md` §9).

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{CaptureRequest, Clock, InjectBatchParams, InjectEvent, LayoutRect};
use owo_mux::clock::ManualClock;
use owo_mux::headless::{
    AUTH_PILL_HEIGHT, HeadlessMuxHost, RIGHT_PANEL_WIDTH, SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT,
    TOP_BAR_HEIGHT, sha256_hex,
};
use owo_mux::metal_renderer::MetalSceneRenderer;
use owo_mux::render_target::{
    ActivationPolicy, ColorRgba, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE,
    DEFAULT_CAPTURE_WIDTH, MuxRenderTarget, MuxSlotBridge, RenderError, SceneQuad, SlotDescriptor,
    ensure_prohibited_activation_policy,
};
use owo_mux::shell::{BoringShell, MuxSlotId};
use owo_mux::{ChromeStyle, MonitorOverlay};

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

/// Test `MuxSlotBridge` rendering an animated bright-orange marker in Fun mode only.
struct TestFunSlotBridge {
    pack_rev: u64,
    sync_calls: Arc<AtomicU64>,
}

impl TestFunSlotBridge {
    fn new(sync_calls: Arc<AtomicU64>) -> Self {
        Self {
            pack_rev: 1,
            sync_calls,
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
        habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        let frame_seq = self.sync_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if !habitat_active {
            return Ok(None);
        }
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
            chrome_style: ChromeStyle::Pixel,
            frame_seq,
            quads: vec![SceneQuad::new(
                "slot_habitat_sprite",
                "slot_layer",
                offset_x,
                56.0,
                40.0,
                40.0,
                ColorRgba::rgb(255, 140, 32),
            )],
            sprites: Vec::new(),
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

    let target = MetalSceneRenderer::new()?;
    assert!(
        !target.backend_name().is_empty(),
        "Metal device name must be non-empty"
    );

    let clock = ManualClock::new(10_000);
    let mut host = HeadlessMuxHost::new(target, clock);
    let mut shell = BoringShell::new();
    let (scene, rects) = shell.build_scene(
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
        DEFAULT_CAPTURE_SCALE,
        host.clock().now_ms(),
    )?;
    assert!(!rects.is_empty());

    let frame = host.target_mut().render_frame(&scene)?;
    assert_eq!(frame.width, 2_880);
    assert_eq!(frame.height, 1_800);
    assert_eq!(frame.backend.activation_policy, ActivationPolicy::Prohibited);
    assert!(
        frame.has_non_empty_pixels(),
        "offscreen MTLTexture readback must yield non-empty RGBA pixels"
    );

    Ok(())
}

#[test]
fn mux_capture_writes_atomic_0600_png_under_captures_and_rejects_unsafe_paths()
-> Result<(), RenderError> {
    let tmp = TempDir::new("capture")?;
    // Pre-create captures dir with loose 0755 permissions to verify tightening to 0700.
    let expected_dir = tmp.path().join("global").join("captures");
    fs::create_dir_all(&expected_dir)?;
    fs::set_permissions(&expected_dir, fs::Permissions::from_mode(0o755))?;

    let target = MetalSceneRenderer::new()?;
    let clock = ManualClock::new(50_000);
    let mut host = HeadlessMuxHost::new(target, clock).with_owo_home(tmp.path().to_path_buf());
    let mut shell = BoringShell::new();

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
    let res = shell.capture_with_host(&mut host, &req)?;
    res.validate()?;
    assert_eq!(res.width, DEFAULT_CAPTURE_WIDTH);
    assert_eq!(res.height, DEFAULT_CAPTURE_HEIGHT);
    assert_eq!(res.skin, shell.skin());
    assert_eq!(res.display_mode, "boring");

    let captured_path = PathBuf::from(&res.png_path);
    assert_eq!(captured_path.parent(), Some(expected_dir.as_path()));
    assert_eq!(
        fs::metadata(&expected_dir)?.permissions().mode() & 0o777,
        0o700,
        "pre-existing loose captures dir must be tightened to 0700"
    );
    assert_eq!(
        fs::metadata(&captured_path)?.permissions().mode() & 0o777,
        0o600
    );

    let png_bytes = fs::read(&captured_path)?;
    assert_valid_png(&png_bytes, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT);
    assert_eq!(sha256_hex(&png_bytes), res.sha256);

    // Fail-closed validation: `..`, `.`, relative paths, target symlinks, and ancestor symlinks.
    for bad in [
        format!("{}/../escape.png", expected_dir.display()),
        format!("{}/./dot.png", expected_dir.display()),
        "relative/mux.png".to_owned(),
    ] {
        let bad_req = CaptureRequest {
            out_path: Some(bad.clone()),
            ..req.clone()
        };
        assert!(
            shell.capture_with_host(&mut host, &bad_req).is_err(),
            "must reject '{bad}'"
        );
    }

    let symlink_target = tmp.path().join("outside.png");
    let symlink_dest = expected_dir.join("evil-link.png");
    symlink(&symlink_target, &symlink_dest)?;
    assert!(
        shell
            .capture_with_host(
                &mut host,
                &CaptureRequest {
                    out_path: Some(symlink_dest.to_string_lossy().into_owned()),
                    ..req.clone()
                },
            )
            .is_err(),
        "symlink destination must be rejected"
    );
    assert!(!symlink_target.exists());

    // Ancestor symlink two levels up: <captures>/link_dir/sub/out.png
    let real_outside = tmp.path().join("real_outside");
    fs::create_dir_all(real_outside.join("sub"))?;
    let ancestor_link = expected_dir.join("link_dir");
    symlink(&real_outside, &ancestor_link)?;
    assert!(
        shell
            .capture_with_host(
                &mut host,
                &CaptureRequest {
                    out_path: Some(
                        ancestor_link
                            .join("sub")
                            .join("escaped.png")
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    ..req.clone()
                },
            )
            .is_err(),
        "ancestor symlink must be rejected fail-closed"
    );

    // Mismatched surface must fail closed.
    assert!(
        shell
            .capture_with_host(
                &mut host,
                &CaptureRequest {
                    surface: Some("hw".into()),
                    ..req
                },
            )
            .is_err(),
        "non-mux surface must be rejected"
    );

    Ok(())
}

#[test]
fn mux_inject_and_deterministic_clock_drive_visual_state_and_layout_invariant()
-> Result<(), RenderError> {
    let tmp = TempDir::new("inject")?;
    let target = MetalSceneRenderer::new()?;
    let clock = ManualClock::new(1_000);
    let shared_clock = clock.clone();
    let mut host = HeadlessMuxHost::new(target, clock).with_owo_home(tmp.path().to_path_buf());
    let mut shell = BoringShell::new();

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
    let boring_cap = shell.capture_with_host(&mut host, &base_req)?;
    let boring_rects = boring_cap
        .layout_rects
        .as_ref()
        .ok_or_else(|| RenderError::CommandExecution("missing layout_rects".into()))?;
    fn find_rect<'a>(rects: &'a [LayoutRect], id: &str) -> Option<&'a LayoutRect> {
        rects.iter().find(|r| r.id == id)
    }

    assert_eq!(
        find_rect(boring_rects, "top_bar").map(|r| r.height),
        Some(TOP_BAR_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "top_bar_auth").map(|r| r.height),
        Some(AUTH_PILL_HEIGHT)
    );
    assert_eq!(
        find_rect(boring_rects, "habitat_stage").map(|r| r.height),
        Some(STATUS_STRIP_HEIGHT)
    );
    let session_tiles: Vec<&LayoutRect> = boring_rects
        .iter()
        .filter(|r| r.kind.as_deref() == Some("session_tile"))
        .collect();
    assert!(
        session_tiles.len() >= 2,
        "expected >=2 session_tile layout rects, got {}",
        session_tiles.len()
    );
    for tile in &session_tiles {
        assert_eq!(tile.height, SESSION_TILE_HEIGHT);
    }
    let click_target_id = session_tiles[1].id.clone();
    assert_eq!(
        find_rect(boring_rects, "right_panel").map(|r| r.width),
        Some(RIGHT_PANEL_WIDTH)
    );

    // Switching to an unloaded biome fails closed on slate-dark;
    // loading shipped packs + selecting ancient-temple switches to Pixel while keeping §3.4 layout geometry identical.
    assert!(!shell.select_biome("ancient-temple"));
    assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
    assert_eq!(
        shell.capture_with_host(&mut host, &base_req)?.skin,
        boring_cap.skin
    );

    common::load_shipped_packs_into_shell(&mut shell);
    assert!(shell.select_biome("ancient-temple"));
    assert_eq!(shell.chrome_style(), ChromeStyle::Pixel);
    let fun_cap = shell.capture_with_host(&mut host, &base_req)?;
    assert_eq!(fun_cap.display_mode, "fun");
    assert_ne!(fun_cap.sha256, boring_cap.sha256);
    let fun_rects = fun_cap
        .layout_rects
        .as_ref()
        .ok_or_else(|| RenderError::CommandExecution("missing fun layout_rects".into()))?;
    for id in [
        "top_bar",
        "top_bar_auth",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let b = find_rect(boring_rects, id)
            .ok_or_else(|| RenderError::CommandExecution(format!("missing minimal rect {id}")))?;
        let f = find_rect(fun_rects, id)
            .ok_or_else(|| RenderError::CommandExecution(format!("missing pixel rect {id}")))?;
        assert_eq!(
            (b.x, b.y, b.width, b.height),
            (f.x, f.y, f.width, f.height),
            "§3.4 Strict Layout Invariant: Pixel and Minimal {id} geometry must be identical"
        );
    }

    // Attach `MuxSlotBridge`: verify Fun slot renders and animates on isolated Clock advance.
    let sync_calls = Arc::new(AtomicU64::new(0));
    shell.register_slot_bridge(
        MuxSlotId::HabitatStrip,
        Box::new(TestFunSlotBridge::new(Arc::clone(&sync_calls))),
    );
    shell.notify_pack_rev(42);
    let slot_cap_t0 = shell.capture_with_host(&mut host, &base_req)?;
    assert_ne!(
        slot_cap_t0.sha256, fun_cap.sha256,
        "MuxSlotBridge quads must visibly render into offscreen MTLTexture in Fun mode"
    );
    let syncs_before_clock = sync_calls.load(Ordering::Relaxed);
    shared_clock.advance_ms(200);
    let slot_cap_t1 = shell.capture_with_host(&mut host, &base_req)?;
    assert_ne!(
        slot_cap_t1.sha256, slot_cap_t0.sha256,
        "isolated Clock advance must animate MuxSlotBridge frame on GPU"
    );
    let syncs_before_inject = sync_calls.load(Ordering::Relaxed);
    assert_eq!(syncs_before_inject, syncs_before_clock + 1);

    // Inject full keyboard/pointer/clock batch strictly in-process through `BoringShell`.
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(click_target_id),
                meta: false,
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
        ],
        extra: serde_json::Map::new(),
    };
    let report = shell.inject_batch(&batch, &shared_clock)?;
    assert_eq!(report.monitor_overlay, MonitorOverlay::WireInspector);
    assert_eq!(report.end_clock_ms, 1_400);
    assert_eq!(shared_clock.now_ms(), 1_400);
    assert_eq!(
        sync_calls.load(Ordering::Relaxed),
        syncs_before_inject,
        "inject_batch() must not call slot_bridge.sync_frame() as a side effect"
    );

    let after_inject_cap = shell.capture_with_host(&mut host, &base_req)?;
    assert_ne!(
        after_inject_cap.sha256, slot_cap_t1.sha256,
        "post-inject WireInspector overlay must visibly change GPU frame"
    );

    Ok(())
}
