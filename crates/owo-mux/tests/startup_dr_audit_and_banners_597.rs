//! Tiers 1-4 regression, integration, headless render, and fuzzing tests for `#597`:
//! - Tri-state `TccDrState` (`Unaudited` vs `Stable` vs `Unstable`) and fail-closed invariants
//! - `owo-authd` startup auto-audit + `owo-mux` one-shot startup fallback + `⌘R` audit-and-unlock chaining
//! - Immediate `refresh_monitor_health_and_surfaces` reconciliation and exact-1 `workspace_refresh`
//! - Wrapped 3-part Right Panel Tickets/Artifacts cards + clickable CTAs at narrow `220px` width
//! - Wrapped `⌘M` Health pending/unstable DR and latch banners with zero horizontal clipping
//! - Strict fail-closed ad-hoc signature counterexample (0 probes, 0 helper spawns, offending bundles named)

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_authd::{
    evaluate_dr_stability, AuthConfig, AuthDaemon, AuthError, AuthService, AuthStore,
    BundleAuditEntry, BundleAuditor, BundleSigningInspection, MemoryKeychainBackend,
};
use owo_ctl::{
    InjectBatchParams, InjectEvent, TccDrState, TccGateBlockReason, TccGateDecision,
    TccProtectedFolder, UptimeClock,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::headless::encode_rgba_png;
use owo_mux::monitor_wire::{MonitorWireState, PermissionHealthRow};
use owo_mux::palette::PaletteRegistry;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::{MetalOffscreenTarget, MuxRenderTarget, RenderScene, TextAlign};
use owo_mux::right_panel::{RightPanelState, RightPanelTab, RightPanelTccCard};
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::MonitorOverlay;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(ref val) = self.prev {
            std::env::set_var(self.key, val);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> TestResult<Self> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("owo-597-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn until_msg(timeout: Duration, msg: &str, mut pred: impl FnMut() -> bool) -> TestResult {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(format!("condition timed out: {msg}").into())
}

fn until(timeout: Duration, pred: impl FnMut() -> bool) -> TestResult {
    until_msg(timeout, "unspecified", pred)
}

struct ConfigurableAuditor {
    stable: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl BundleAuditor for ConfigurableAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let name = bundle_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let bundle_id = match name {
            "OwO Mux.app" => "dev.owo.mux",
            "OwO Pty.app" => "dev.owo.ptyd",
            "owo-authd" => "dev.owo.authd",
            _ => "dev.owo.unknown",
        };
        let is_stable = self.stable.load(Ordering::SeqCst);
        let inspection = if is_stable {
            BundleSigningInspection {
                bundle_id: bundle_id.to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: false,
                signing_identifier: Some(bundle_id.to_owned()),
                team_identifier: Some("TEAM597OK".to_owned()),
                cdhash_bytes: Some(vec![0x11, 0x22, 0x33, 0x44]),
                designated_requirement: Some(format!(
                    "identifier \"{bundle_id}\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM597OK\""
                )),
            }
        } else {
            BundleSigningInspection {
                bundle_id: bundle_id.to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: true,
                signing_identifier: Some(bundle_id.to_owned()),
                team_identifier: None,
                cdhash_bytes: Some(vec![0xde, 0xad, 0xbe, 0xef]),
                designated_requirement: Some(format!("cdhash H\"deadbeef\" /* {bundle_id} */")),
            }
        };
        Ok(evaluate_dr_stability(
            bundle_path,
            &inspection,
            expected_team_id,
        ))
    }
}

fn create_counting_workspace_helper(root: &Path, calls_file: &Path) -> TestResult<PathBuf> {
    let helper = root.join("counting-auth-probe.sh");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho call >> '{}'\nprintf '{{\"issues\":[{{\"number\":597,\"title\":\"Auto-audited DR unlocks tickets\",\"state\":\"OPEN\"}}],\"profiles\":[],\"quota\":null}}\\n'\n",
            calls_file.display()
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    Ok(helper)
}

#[test]
fn right_panel_and_monitor_health_wrap_tcc_banners_without_clipping_at_narrow_widths() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");
    let capture_dir = std::env::var_os("OWO_597_CAPTURE_DIR").map(PathBuf::from);
    if let Some(ref dir) = capture_dir {
        fs::create_dir_all(dir)?;
    }

    let cases: [(&str, RightPanelTab, RightPanelTccCard, &[&str]); 5] = [
        (
            "tickets-dr-unaudited",
            RightPanelTab::Tickets,
            RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnaudited,
                unstable_bundles: Vec::new(),
            },
            &["right_tickets_empty_cta", "right_tickets_empty_health"],
        ),
        (
            "tickets-dr-unstable",
            RightPanelTab::Tickets,
            RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnstable,
                unstable_bundles: vec!["OwO Mux".to_owned(), "owo-authd".to_owned()],
            },
            &["right_tickets_empty_audit", "right_tickets_empty_health"],
        ),
        (
            "tickets-unapproved",
            RightPanelTab::Tickets,
            RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::PermissionUnapproved,
                unstable_bundles: Vec::new(),
            },
            &["right_tickets_empty_cta", "right_tickets_empty_health"],
        ),
        (
            "tickets-eperm",
            RightPanelTab::Tickets,
            RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::EpermLatched,
                unstable_bundles: Vec::new(),
            },
            &["right_tickets_empty_health"],
        ),
        (
            "files-dr-unstable",
            RightPanelTab::Files,
            RightPanelTccCard {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::DrUnstable,
                unstable_bundles: vec!["OwO Mux".to_owned(), "owo-ptyd".to_owned()],
            },
            &["right_files_empty_audit", "right_files_empty_health"],
        ),
    ];

    for (slug, tab, card, expected_ctas) in cases {
        let mut panel = RightPanelState::empty_live();
        panel.active_tab = tab;
        panel.tcc_card = Some(card.clone());
        let panel_w = 220.0;
        let panel_h = 540.0;
        let mut scene = RenderScene::new(
            240,
            560,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(10.0, 10.0, panel_w, panel_h, &theme, &mut scene, &mut hits);

        let prefix = if tab == RightPanelTab::Tickets {
            "right_tickets_empty"
        } else {
            "right_files_empty"
        };
        let card_quad = scene
            .quads
            .iter()
            .find(|q| q.id == prefix)
            .ok_or_else(|| format!("{slug}: missing card quad {prefix}"))?;
        assert!(
            card_quad.height > 110.0,
            "{slug}: expected dynamically expanded wrapped card height > 110px, got {}",
            card_quad.height
        );

        let card_texts: Vec<_> = scene
            .texts
            .iter()
            .filter(|t| t.id == format!("{prefix}_txt") || t.id.starts_with(&format!("{prefix}_line_")))
            .collect();
        assert!(
            card_texts.len() >= 4,
            "{slug}: expected multi-line wrapped 3-part card (>=4 lines), got {}",
            card_texts.len()
        );
        let combined: String = card_texts
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(combined.contains("Cause:"), "{slug}: missing Cause line in {combined}");
        assert!(combined.contains("Fix:"), "{slug}: missing Fix line in {combined}");
        for bundle in &card.unstable_bundles {
            assert!(
                combined.contains(bundle),
                "{slug}: unstable bundle '{bundle}' must appear without truncation in '{combined}'"
            );
        }
        for line in &card_texts {
            assert_eq!(line.align, TextAlign::Left, "{slug}: wrapped line must be left-aligned");
            assert!(
                line.x >= card_quad.x && line.x + line.width <= card_quad.x + card_quad.width + 0.5,
                "{slug}: line '{}' overflows card bounds",
                line.text
            );
            let est_w = (line.text.chars().count() as f64) * (line.font_size * 0.62);
            assert!(
                est_w <= line.width + 2.0,
                "{slug}: line '{}' (est {est_w:.1}px) exceeds box width {:.1}px",
                line.text,
                line.width
            );
        }
        for cta in expected_ctas {
            assert!(
                hits.iter().any(|h| h.id == *cta),
                "{slug}: missing clickable CTA hit_rect '{cta}'"
            );
        }

        // Verify headless raster renders cleanly with zero errors.
        let mut raster = SceneRasterTarget::new()?;
        let frame = raster.render_frame(&scene)?;
        assert!(frame.has_non_empty_pixels(), "{slug}: rendered frame empty");
        let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
        assert!(png.len() > 200, "{slug}: rendered PNG unexpectedly small");
        if let Some(ref dir) = capture_dir {
            fs::write(dir.join(format!("{slug}-220px.png")), &png)?;
        }
    }

    // Verify plain long error strings (when tcc_card is None) also wrap without clipping.
    {
        let mut panel = RightPanelState::empty_live();
        panel.active_tab = RightPanelTab::Files;
        panel.artifact_list_error = Some(
            "Documents access paused (code signature not yet verified). Open ⌘M Health to audit and unlock workspace artifacts."
                .to_owned(),
        );
        let mut scene = RenderScene::new(
            240,
            400,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(10.0, 10.0, 220.0, 380.0, &theme, &mut scene, &mut hits);
        let lines: Vec<_> = scene
            .texts
            .iter()
            .filter(|t| t.id == "right_files_empty_txt" || t.id.starts_with("right_files_empty_line_"))
            .collect();
        assert!(
            lines.len() >= 3,
            "plain long artifact_list_error must wrap across >=3 lines at 220px width, got {}",
            lines.len()
        );
        for line in &lines {
            assert_eq!(line.align, TextAlign::Left);
        }
    }

    // Verify ⌘M Health renders explicit wrapped pending banner when unaudited AND wrapped offending
    // bundle names when unstable, at both standard (1440x900) and narrow (640x760) viewports.
    for (label, dr_state, perms, expected_quad, expected_snippet) in [
        (
            "monitor-dr-pending",
            TccDrState::Unaudited,
            Vec::new(),
            "monitor_perm_dr_pending_banner",
            "CODE SIGNING AUDIT PENDING",
        ),
        (
            "monitor-dr-unstable",
            TccDrState::Unstable,
            vec![
                PermissionHealthRow {
                    service_id: "mux".into(),
                    bundle_id: "dev.owo.mux".into(),
                    app_name: "OwO Mux".into(),
                    id: "code_signing".into(),
                    label: "Code Signing".into(),
                    required: true,
                    status: "denied".into(),
                    requires_restart: false,
                    dr_stable: Some(false),
                    dr_fingerprint: Some("cdhash:deadbeef".into()),
                    settings_url: None,
                    is_bare_daemon: false,
                    latched: false,
                    from_service_permissions: false,
                    from_auth_registry: true,
                },
                PermissionHealthRow {
                    service_id: "auth".into(),
                    bundle_id: "dev.owo.authd".into(),
                    app_name: "owo-authd".into(),
                    id: "code_signing".into(),
                    label: "Code Signing".into(),
                    required: true,
                    status: "denied".into(),
                    requires_restart: false,
                    dr_stable: Some(false),
                    dr_fingerprint: Some("cdhash:cafebabe".into()),
                    settings_url: None,
                    is_bare_daemon: true,
                    latched: false,
                    from_service_permissions: false,
                    from_auth_registry: true,
                },
            ],
            "monitor_perm_dr_banner",
            "owo-authd",
        ),
    ] {
        let mut mw = MonitorWireState::new_live();
        mw.on_cmd_m(false);
        assert_eq!(mw.mode(), MonitorOverlay::Monitor);
        mw.snapshot_mut().dr_state = dr_state;
        mw.snapshot_mut().permissions = perms;
        mw.scroll_monitor_by(2_000.0);

        let mut scene = RenderScene::new(
            640,
            760,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        mw.append_modal_scene(640.0, 760.0, &theme, &mut scene, &mut hits);
        let banner_quad = scene
            .quads
            .iter()
            .find(|q| q.id == expected_quad)
            .ok_or_else(|| format!("{label}: missing quad {expected_quad}"))?;
        let banner_text: String = scene
            .texts
            .iter()
            .filter(|t| {
                t.id.starts_with("monitor_perm_dr_pending")
                    || t.id.starts_with("monitor_perm_dr_banner")
            })
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            banner_text.contains(expected_snippet),
            "{label}: expected '{expected_snippet}' in '{banner_text}'"
        );
        assert!(
            hits.iter().any(|h| h.id == "monitor_perm_audit_banner"),
            "{label}: missing clickable Audit DR banner CTA"
        );
        for t in scene.texts.iter().filter(|t| {
            t.id.starts_with("monitor_perm_dr_pending")
                || t.id.starts_with("monitor_perm_dr_banner")
        }) {
            assert!(
                t.x >= banner_quad.x && t.x + t.width <= banner_quad.x + banner_quad.width + 0.5,
                "{label}: banner text '{}' exceeds banner bounds",
                t.text
            );
        }
        let mut raster = SceneRasterTarget::new()?;
        let frame = raster.render_frame(&scene)?;
        assert!(frame.has_non_empty_pixels(), "{label}: rendered frame empty");
        let png = encode_rgba_png(frame.width, frame.height, &frame.rgba_pixels)?;
        assert!(png.len() > 200);
        if let Some(ref dir) = capture_dir {
            fs::write(dir.join(format!("{label}-640px.png")), &png)?;
        }
    }

    Ok(())
}

#[test]
fn fresh_db_startup_auto_audits_dr_and_right_panel_cta_unlocks_documents_tickets() -> TestResult {
    let _env_lock = ENV_LOCK.lock().map_err(|_| "env lock")?;
    let tmp = ScratchDir::new("startup-unlock")?;
    let fake_home = tmp.path().join("home");
    let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
    fs::create_dir_all(docs_repo.join(".git"))?;
    let apps = tmp.path().join("Apps");
    let libexec = tmp.path().join("libexec");
    let mux_app = apps.join("OwO Mux.app");
    let authd_bin = libexec.join("owo-authd");
    fs::create_dir_all(&mux_app)?;
    fs::create_dir_all(&libexec)?;
    fs::write(&authd_bin, b"stub")?;
    let calls_file = tmp.path().join("helper-calls.log");
    let helper = create_counting_workspace_helper(tmp.path(), &calls_file)?;

    let socket = tmp.path().join("owod.sock");
    let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let dr_stable = Arc::new(AtomicBool::new(true));
    let audit_calls = Arc::new(AtomicUsize::new(0));
    let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.set_workspace_helper(helper, Duration::from_secs(3));
    owner.set_workspace_tcc_home_override(Some(fake_home.clone()));
    owner.set_bundle_auditor(Box::new(ConfigurableAuditor {
        stable: Arc::clone(&dr_stable),
        calls: Arc::clone(&audit_calls),
    }));
    owner.set_startup_audit_bundle_paths(Some(vec![
        mux_app.to_string_lossy().into_owned(),
        authd_bin.to_string_lossy().into_owned(),
    ]));

    // Default startup_perm_audit == true runs automatically on AuthDaemon::connect!
    let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(3), owner)?;
    assert_eq!(
        audit_calls.load(Ordering::SeqCst),
        2,
        "startup auto-audit must inspect configured bundles before publishing permissions.local"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let auth_stop = Arc::clone(&stop);
    let auth_h = thread::spawn(move || daemon.run_until(&auth_stop));

    let probe_calls = Arc::new(AtomicUsize::new(0));
    let probe_ref = Arc::clone(&probe_calls);
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(docs_repo.clone()),
    )?
    .with_owo_home(tmp.path().to_owned());
    rt.set_tcc_home_override(Some(fake_home));
    rt.set_mux_tcc_probe_override(Vec::new());
    rt.set_tcc_folder_probe(Arc::new(move |_path| {
        probe_ref.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));

    let shared = Arc::new(Mutex::new(rt));
    let mux_stop = Arc::clone(&stop);
    let mux_rt = Arc::clone(&shared);
    let mux_sock = socket.clone();
    let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop));

    let res = (|| -> TestResult {
        // 1. Fresh DB auto-audit publishes stable DR -> Mux transitions from DrUnaudited to
        //    PermissionUnapproved with structured Right Panel card and 0 probe/helper calls.
        until(Duration::from_secs(5), || {
            shared.lock().ok().is_some_and(|g| {
                g.tcc_gate().dr_state() == TccDrState::Stable
                    && g.shell().right_panel().tcc_card.as_ref().is_some_and(|c| {
                        c.folder == TccProtectedFolder::Documents
                            && c.reason == TccGateBlockReason::PermissionUnapproved
                    })
            })
        })?;
        assert_eq!(probe_calls.load(Ordering::SeqCst), 0);
        assert!(!calls_file.exists());
        // Mux fallback must NOT re-run perm_audit because startup already audited dev.owo.mux.
        assert_eq!(audit_calls.load(Ordering::SeqCst), 2);

        // 2. Clicking inline Right Panel CTA (`right_tickets_empty_cta` = "Unlock & Retry")
        //    probes once, unlocks Documents, reports granted, clears tcc_card, and loads tickets
        //    with EXACTLY ONE workspace_refresh helper invocation!
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 10_000)?;
            assert!(
                rects.iter().any(|r| r.id == "right_tickets_empty_cta"),
                "expected clickable right_tickets_empty_cta in Right Panel"
            );
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("right_tickets_empty_cta".into()),
                    meta: false,
                }],
                extra: Map::new(),
            })?;
        }
        until(Duration::from_secs(5), || {
            shared.lock().ok().is_some_and(|g| {
                g.shell().right_panel().tcc_card.is_none()
                    && g.shell()
                        .right_panel()
                        .tickets
                        .iter()
                        .any(|t| t.id == "#597")
            })
        })?;
        // Settle briefly to confirm no second duplicate workspace_refresh fires on the next tick.
        thread::sleep(Duration::from_millis(250));
        assert_eq!(probe_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fs::read_to_string(&calls_file)?.lines().count(),
            1,
            "CTA unlock must dispatch exactly 1 workspace_refresh (no duplicate refresh)"
        );
        Ok(())
    })();

    stop.store(true, Ordering::Release);
    let mux_join = mux_h.join().map_err(|_| "mux loop thread panicked")?;
    let auth_join = auth_h.join().map_err(|_| "authd thread panicked")?;
    server.stop();
    res?;
    mux_join?;
    auth_join?;
    Ok(())
}

#[test]
fn cmd_r_on_dr_unaudited_chains_audit_then_unlocks_while_adhoc_counterexample_stays_fail_closed()
-> TestResult {
    let _env_lock = ENV_LOCK.lock().map_err(|_| "env lock")?;

    // Part A1: Mux one-shot startup fallback auto-audits when authd publishes empty permissions.local.
    {
        let tmp = ScratchDir::new("mux-fallback")?;
        let fake_home = tmp.path().join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        fs::create_dir_all(docs_repo.join(".git"))?;
        let apps = tmp.path().join("Apps");
        let mux_app = apps.join("OwO Mux.app");
        fs::create_dir_all(&mux_app)?;
        let _bundle_env = EnvGuard::set("OWO_APP_BUNDLE_DIRS", &apps.to_string_lossy());

        let socket = tmp.path().join("owod.sock");
        let mut server =
            HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

        let dr_stable = Arc::new(AtomicBool::new(true));
        let audit_calls = Arc::new(AtomicUsize::new(0));
        let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        owner.set_workspace_tcc_home_override(Some(fake_home.clone()));
        owner.set_bundle_auditor(Box::new(ConfigurableAuditor {
            stable: Arc::clone(&dr_stable),
            calls: Arc::clone(&audit_calls),
        }));
        let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(3), owner)?;
        let stop = Arc::new(AtomicBool::new(false));
        let auth_stop = Arc::clone(&stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_stop));

        // Default auto_perm_audit_fallback == true must fire auth.perm_audit ONCE automatically!
        let mut rt = MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(docs_repo),
        )?
        .with_owo_home(tmp.path().to_owned());
        rt.set_tcc_home_override(Some(fake_home));
        rt.set_mux_tcc_probe_override(Vec::new());

        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::clone(&stop);
        let mux_rt = Arc::clone(&shared);
        let mux_sock = socket.clone();
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop));

        let res = (|| -> TestResult {
            until_msg(Duration::from_secs(5), "Part A1: Mux fallback -> Stable", || {
                shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.tcc_gate().dr_state() == TccDrState::Stable)
            })?;
            thread::sleep(Duration::from_millis(150));
            assert_eq!(
                audit_calls.load(Ordering::SeqCst),
                1,
                "Mux startup fallback must dispatch auth.perm_audit exactly once"
            );
            Ok(())
        })();

        stop.store(true, Ordering::Release);
        let mux_join = mux_h.join().map_err(|_| "mux loop thread panicked")?;
        let auth_join = auth_h.join().map_err(|_| "authd thread panicked")?;
        server.stop();
        res?;
        mux_join?;
        auth_join?;
    }

    // Part A2: Explicit Cmd+R while DrUnaudited triggers auth.perm_audit,
    // verifies stable DR, chains into folder probe unlock, and loads tickets with 1 helper call.
    {
        let tmp = ScratchDir::new("cmdr-unaudited")?;
        let fake_home = tmp.path().join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        fs::create_dir_all(docs_repo.join(".git"))?;
        let apps = tmp.path().join("Apps");
        let mux_app = apps.join("OwO Mux.app");
        let authd_app = apps.join("owo-authd");
        fs::create_dir_all(&mux_app)?;
        fs::write(&authd_app, b"stub")?;
        let _bundle_env = EnvGuard::set("OWO_APP_BUNDLE_DIRS", &apps.to_string_lossy());
        let calls_file = tmp.path().join("helper-calls.log");
        let helper = create_counting_workspace_helper(tmp.path(), &calls_file)?;

        let socket = tmp.path().join("owod.sock");
        let mut server =
            HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

        let dr_stable = Arc::new(AtomicBool::new(true));
        let audit_calls = Arc::new(AtomicUsize::new(0));
        let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        owner.set_workspace_helper(helper, Duration::from_secs(3));
        owner.set_workspace_tcc_home_override(Some(fake_home.clone()));
        owner.set_bundle_auditor(Box::new(ConfigurableAuditor {
            stable: Arc::clone(&dr_stable),
            calls: Arc::clone(&audit_calls),
        }));
        // Seed dev.owo.authd stable DR while leaving dev.owo.mux unaudited so authd allows
        // workspace_refresh once Cmd+R audits dev.owo.mux and reports documents_folder=granted.
        let _ = owner.perm_audit(&owo_authd::PermAuditRequest {
            host_id: Some("local".into()),
            bundle_paths: Some(vec![authd_app.to_string_lossy().into_owned()]),
            expected_team_id: None,
        })?;
        let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(3), owner)?;
        let stop = Arc::new(AtomicBool::new(false));
        let auth_stop = Arc::clone(&stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_stop));

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probe_ref = Arc::clone(&probe_calls);
        let mut rt = MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(docs_repo),
        )?
        .with_owo_home(tmp.path().to_owned());
        rt.set_tcc_home_override(Some(fake_home));
        rt.set_mux_tcc_probe_override(Vec::new());
        rt.set_auto_perm_audit_fallback(false);
        rt.set_tcc_folder_probe(Arc::new(move |_path| {
            probe_ref.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));

        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::clone(&stop);
        let mux_rt = Arc::clone(&shared);
        let mux_sock = socket.clone();
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop));

        let res = (|| -> TestResult {
            until_msg(Duration::from_secs(5), "Part A2: initial DrUnaudited card", || {
                shared.lock().ok().is_some_and(|g| {
                    g.tcc_gate().dr_state() == TccDrState::Unaudited
                        && g.shell().right_panel().tcc_card.as_ref().is_some_and(|c| {
                            c.folder == TccProtectedFolder::Documents
                                && c.reason == TccGateBlockReason::DrUnaudited
                        })
                })
            })?;
            assert_eq!(probe_calls.load(Ordering::SeqCst), 0);
            assert!(!calls_file.exists());

            // Press Cmd+R while DrUnaudited -> audits dev.owo.mux -> unlocks -> loads tickets!
            {
                let mut g = shared.lock().map_err(|_| "lock")?;
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::KeyTap {
                        key: "r".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }],
                    extra: Map::new(),
                })?;
            }
            until_msg(Duration::from_secs(5), "Part A2: Cmd+R audit+unlock -> #597 ticket", || {
                shared.lock().ok().is_some_and(|g| {
                    g.tcc_gate().dr_state() == TccDrState::Stable
                        && g.shell().right_panel().tcc_card.is_none()
                        && g.shell()
                            .right_panel()
                            .tickets
                            .iter()
                            .any(|t| t.id == "#597")
                })
            })?;
            thread::sleep(Duration::from_millis(250));
            assert_eq!(probe_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                fs::read_to_string(&calls_file)?.lines().count(),
                1,
                "Cmd+R audit+unlock chain must dispatch exactly 1 workspace_refresh"
            );
            Ok(())
        })();

        stop.store(true, Ordering::Release);
        let mux_join = mux_h.join().map_err(|_| "mux loop thread panicked")?;
        let auth_join = auth_h.join().map_err(|_| "authd thread panicked")?;
        server.stop();
        res?;
        mux_join?;
        auth_join?;
    }

    // Part B: Counterexample — ad-hoc signed OwO Mux + bare owo-authd stays strictly fail-closed.
    {
        let tmp = ScratchDir::new("adhoc-counterexample")?;
        let fake_home = tmp.path().join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        fs::create_dir_all(docs_repo.join(".git"))?;
        let apps = tmp.path().join("Apps");
        let libexec = tmp.path().join("libexec");
        let mux_app = apps.join("OwO Mux.app");
        let authd_bin = libexec.join("owo-authd");
        fs::create_dir_all(&mux_app)?;
        fs::create_dir_all(&libexec)?;
        fs::write(&authd_bin, b"stub")?;
        let calls_file = tmp.path().join("helper-calls.log");
        let helper = create_counting_workspace_helper(tmp.path(), &calls_file)?;

        let socket = tmp.path().join("owod.sock");
        let mut server =
            HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

        let dr_stable = Arc::new(AtomicBool::new(false));
        let audit_calls = Arc::new(AtomicUsize::new(0));
        let (store, _) = AuthStore::open(&tmp.path().join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_workspace_helper(helper, Duration::from_secs(3));
        owner.set_workspace_tcc_home_override(Some(fake_home.clone()));
        owner.set_bundle_auditor(Box::new(ConfigurableAuditor {
            stable: Arc::clone(&dr_stable),
            calls: Arc::clone(&audit_calls),
        }));
        owner.set_startup_audit_bundle_paths(Some(vec![
            mux_app.to_string_lossy().into_owned(),
            authd_bin.to_string_lossy().into_owned(),
        ]));
        let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(3), owner)?;

        let stop = Arc::new(AtomicBool::new(false));
        let auth_stop = Arc::clone(&stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_stop));

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probe_ref = Arc::clone(&probe_calls);
        let mut rt = MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(docs_repo.clone()),
        )?
        .with_owo_home(tmp.path().to_owned());
        rt.set_tcc_home_override(Some(fake_home));
        rt.set_mux_tcc_probe_override(Vec::new());
        rt.set_tcc_folder_probe(Arc::new(move |_path| {
            probe_ref.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));

        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::clone(&stop);
        let mux_rt = Arc::clone(&shared);
        let mux_sock = socket.clone();
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop));

        let res = (|| -> TestResult {
            until_msg(Duration::from_secs(5), "Part B: adhoc -> DrUnstable card", || {
                shared.lock().ok().is_some_and(|g| {
                    g.tcc_gate().dr_state() == TccDrState::Unstable
                        && g.shell().right_panel().tcc_card.as_ref().is_some_and(|c| {
                            c.reason == TccGateBlockReason::DrUnstable
                                && c.unstable_bundles.iter().any(|b| b == "OwO Mux")
                        })
                })
            })?;

            // Explicit Cmd+R while DrUnstable MUST NOT bypass, probe, or spawn helpers.
            {
                let mut g = shared.lock().map_err(|_| "lock")?;
                let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 11_000)?;
                assert!(
                    !rects.iter().any(|r| r.id == "right_tickets_empty_cta"),
                    "DrUnstable card must NOT render an Unlock bypass CTA"
                );
                assert!(rects.iter().any(|r| r.id == "right_tickets_empty_audit"));
                assert!(rects.iter().any(|r| r.id == "right_tickets_empty_health"));
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![
                        InjectEvent::KeyTap {
                            key: "r".into(),
                            modifiers: vec!["cmd".into()],
                            count: 1,
                        },
                        InjectEvent::PointerClick {
                            x: 0.0,
                            y: 0.0,
                            button: Some("left".into()),
                            count: 1,
                            target_id: Some("right_tickets_empty_health".into()),
                            meta: false,
                        },
                    ],
                    extra: Map::new(),
                })?;
                assert_eq!(
                    g.shell().monitor_wire().mode(),
                    MonitorOverlay::Monitor,
                    "clicking Open ⌘M Health CTA must open ⌘M Monitor"
                );
            }
            thread::sleep(Duration::from_millis(250));
            assert_eq!(probe_calls.load(Ordering::SeqCst), 0);
            assert!(!calls_file.exists());
            Ok(())
        })();

        stop.store(true, Ordering::Release);
        let mux_join = mux_h.join().map_err(|_| "mux loop thread panicked")?;
        let auth_join = auth_h.join().map_err(|_| "authd thread panicked")?;
        server.stop();
        res?;
        mux_join?;
        auth_join?;
    }

    Ok(())
}

#[test]
fn split_brain_remote_tcc_pause_preserves_card_with_zero_refresh_spin_and_partial_audit_merge_keeps_bare_daemon_warnings()
-> TestResult {
    let tmp = ScratchDir::new("split-brain-and-merge")?;
    let fake_home = tmp.path().join("home");
    let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
    fs::create_dir_all(docs_repo.join(".git"))?;

    let mut rt = MuxRuntime::new_live(
        ManualClock::new(10_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(docs_repo.clone()),
    )?;
    rt.set_tcc_home_override(Some(fake_home));
    let sid = rt.shell().left_rail().active_session_id().to_owned();

    // 1. Local gate is Stable + Granted (`Allowed`), while peer `owo-authd` replies `tcc_paused: true,
    //    tcc_reason: "dr_unaudited"`. Mux must preserve `tcc_card` and NEVER queue a spin refresh.
    let local_allowed = json!({
        "schema_version": 1,
        "host_id": "local",
        "items": [
            { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" },
            { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
        ]
    });
    rt.apply_auth_permissions_payload(local_allowed.as_object().ok_or("obj")?);
    assert!(rt.tcc_gate().check_path(&docs_repo).is_allowed());
    assert!(rt.shell().right_panel().tcc_card.is_none());

    let remote_paused = json!({
        "refreshing": false,
        "failed": false,
        "stale": true,
        "tickets": null,
        "tcc_paused": true,
        "tcc_folder": "documents_folder",
        "tcc_reason": "dr_unaudited"
    });
    rt.apply_workspace_status(
        sid.clone(),
        &docs_repo.to_string_lossy(),
        remote_paused.as_object(),
    );
    assert_eq!(
        rt.shell()
            .right_panel()
            .tcc_card
            .as_ref()
            .map(|c| c.reason),
        Some(TccGateBlockReason::DrUnaudited),
        "remote daemon pause must remain visible in Right Panel even when local mux gate is Allowed"
    );
    assert!(
        !rt.take_live_refresh_request(),
        "remote daemon pause must NOT trigger a workspace_refresh spin loop"
    );

    // Non-paused reply clears the remote pause cleanly.
    let remote_ok = json!({
        "refreshing": false,
        "failed": false,
        "stale": false,
        "updated_unix_ms": 11_000,
        "tickets": [{ "number": 597, "title": "Resolved" }]
    });
    rt.apply_workspace_status(
        sid,
        &docs_repo.to_string_lossy(),
        remote_ok.as_object(),
    );
    assert!(rt.shell().right_panel().tcc_card.is_none());
    assert_eq!(rt.shell().right_panel().tickets.len(), 1);

    // 2. Partial `auth.perm_audit` result containing ONLY stable `dev.owo.mux` must NOT erase an
    //    existing unstable bare-daemon row (`dev.owo.authd`) already in `auth_permissions_local`.
    let unstable_daemon = json!({
        "schema_version": 1,
        "host_id": "local",
        "bare_daemon_warnings": ["dev.owo.authd"],
        "items": [
            { "bundle_id": "dev.owo.authd", "id": "code_signing", "status": "denied", "dr_stable": false, "dr_fingerprint": "cdhash:bad", "is_bare_daemon": true }
        ]
    });
    rt.apply_auth_permissions_payload(unstable_daemon.as_object().ok_or("obj")?);
    assert_eq!(rt.tcc_gate().dr_state(), TccDrState::Unstable);

    let partial_mux_only = json!({
        "items": [
            { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" }
        ]
    });
    rt.merge_auth_permissions_items(partial_mux_only.as_object().ok_or("obj")?);
    assert_eq!(
        rt.tcc_gate().dr_state(),
        TccDrState::Unstable,
        "partial PermAuditResult merge must preserve existing unstable bare-daemon warnings"
    );

    Ok(())
}

#[test]
fn right_panel_and_monitor_narrow_and_short_layout_boundaries_never_panic_or_overlap() -> TestResult {
    let reg = PaletteRegistry::new();
    let theme = reg.resolve("slate-dark");

    // Right Panel short/NaN heights must never panic or overlap footer / title / buttons.
    for h in [0.0_f64, 36.0, 40.0, 44.0, 70.0, 95.0, 140.0, f64::NAN] {
        let mut panel = RightPanelState::empty_live();
        panel.tickets_empty_reason = Some("\n\n\n\n\n\n\n\n\n\n\n\n\n".into());
        panel.tcc_card = Some(RightPanelTccCard {
            folder: TccProtectedFolder::Documents,
            reason: TccGateBlockReason::DrUnaudited,
            unstable_bundles: Vec::new(),
        });
        let mut scene = RenderScene::new(
            260,
            240,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(10.0, 10.0, 220.0, h, &theme, &mut scene, &mut hits);
        if let (Some(title), Some(btn)) = (
            scene.texts.iter().find(|t| t.id == "right_tickets_empty_txt"),
            hits.iter().find(|r| r.id == "right_tickets_empty_cta"),
        ) {
            assert!(
                btn.y >= title.y + title.height - 0.5,
                "height={h}: CTA button y={} overlaps title y={}..{}",
                btn.y,
                title.y,
                title.y + title.height
            );
        }
        if let (Some(card), Some(footer_rule)) = (
            scene.quads.iter().find(|q| q.id == "right_tickets_empty"),
            scene.quads.iter().find(|q| q.id == "right_tickets_footer_rule"),
        ) {
            assert!(
                card.y + card.height <= footer_rule.y + 0.5,
                "height={h}: card bottom={} overlaps footer rule y={}",
                card.y + card.height,
                footer_rule.y
            );
        }
    }

    // ⌘M Health narrow viewports (300x480 and 640x420): zero banner text/button overlap and
    // bottom permission row remains visible at max scroll after scrollbar width deduction.
    for (vw, vh) in [(300.0_f64, 480.0_f64), (640.0, 420.0)] {
        let mut mw = MonitorWireState::new_live();
        mw.on_cmd_m(false);
        mw.snapshot_mut().dr_state = TccDrState::Unstable;
        mw.snapshot_mut().permissions = vec![
            PermissionHealthRow {
                service_id: "auth".into(),
                bundle_id: "dev.owo.authd".into(),
                app_name: "owo-authd".into(),
                id: "code_signing".into(),
                label: "Code Signing".into(),
                required: true,
                status: "denied".into(),
                requires_restart: false,
                dr_stable: Some(false),
                dr_fingerprint: Some("cdhash:bad".into()),
                settings_url: None,
                is_bare_daemon: true,
                latched: false,
                from_service_permissions: false,
                from_auth_registry: true,
            },
            PermissionHealthRow {
                service_id: "mux".into(),
                bundle_id: "dev.owo.mux".into(),
                app_name: "OwO Mux".into(),
                id: "documents_folder".into(),
                label: "Documents Folder".into(),
                required: true,
                status: "paused".into(),
                requires_restart: false,
                dr_stable: Some(false),
                dr_fingerprint: None,
                settings_url: None,
                is_bare_daemon: false,
                latched: true,
                from_service_permissions: false,
                from_auth_registry: true,
            },
        ];
        // First layout pass populates exact max_scroll, then scroll to bottom and re-render.
        let mut scene1 = RenderScene::new(
            vw as u32,
            vh as u32,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits1 = Vec::new();
        mw.append_modal_scene(vw, vh, &theme, &mut scene1, &mut hits1);
        mw.scroll_monitor_by(10_000.0);

        let mut scene = RenderScene::new(
            vw as u32,
            vh as u32,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        mw.append_modal_scene(vw, vh, &theme, &mut scene, &mut hits);
        assert!(
            scene
                .quads
                .iter()
                .any(|q| q.id == "monitor_perm_row_dev.owo.mux:documents_folder"),
            "({vw}x{vh}): bottom permission row must be visible at max_scroll"
        );
        if let Some(btn) = hits.iter().find(|r| r.id == "monitor_perm_audit_banner") {
            for txt in scene
                .texts
                .iter()
                .filter(|t| t.id.starts_with("monitor_perm_dr_banner"))
            {
                let h_overlap = txt.x < btn.x + btn.width && txt.x + txt.width > btn.x;
                let v_overlap = txt.y < btn.y + btn.height && txt.y + txt.height > btn.y;
                assert!(
                    !(h_overlap && v_overlap),
                    "({vw}x{vh}): DR banner text '{}' overlaps Re-Audit DR button",
                    txt.text
                );
            }
        }
        if let Some(btn) = hits
            .iter()
            .find(|r| r.id.starts_with("monitor_perm_unlock_banner_"))
        {
            for txt in scene
                .texts
                .iter()
                .filter(|t| t.id.starts_with("monitor_perm_latch_banner_txt"))
            {
                let h_overlap = txt.x < btn.x + btn.width && txt.x + txt.width > btn.x;
                let v_overlap = txt.y < btn.y + btn.height && txt.y + txt.height > btn.y;
                assert!(
                    !(h_overlap && v_overlap),
                    "({vw}x{vh}): latch banner text '{}' overlaps Unlock button",
                    txt.text
                );
            }
        }
    }

    Ok(())
}

#[test]
fn fuzz_120_steps_permissions_transitions_and_rapid_cmd_r_keep_tcc_invariants() -> TestResult {
    let tmp = ScratchDir::new("fuzz-120")?;
    let fake_home = tmp.path().join("home");
    let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
    let safe_repo = tmp.path().join("unprotected-repo");
    fs::create_dir_all(docs_repo.join(".git"))?;
    fs::create_dir_all(safe_repo.join(".git"))?;

    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        Some(docs_repo.clone()),
    )?;
    rt.set_tcc_home_override(Some(fake_home));
    let docs_sid = rt.shell().left_rail().active_session_id().to_owned();
    let safe_sid = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "safe",
        "local",
        &safe_repo.to_string_lossy(),
    );
    let _ = rt.shell_mut().left_rail_mut().select_session(&docs_sid);
    let _ = rt.poll_live_data();

    let mut rng: u64 = 0x5970_F022_DEAD_BEEF;
    let mut next_rand = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    for step in 0..120usize {
        let choice = (next_rand() % 8) as usize;
        match choice {
            0 => {
                // Empty permissions.local (unaudited).
                let payload = json!({ "schema_version": 1, "host_id": "local", "items": [] });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            1 => {
                // Partial bundle audit (only ptyd audited; mux still unaudited).
                let payload = json!({
                    "schema_version": 1,
                    "host_id": "local",
                    "items": [
                        { "bundle_id": "dev.owo.ptyd", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" }
                    ]
                });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            2 => {
                // Bare daemon unstable while dev.owo.mux is stable -> MUST fail closed DrUnstable!
                let payload = json!({
                    "schema_version": 1,
                    "host_id": "local",
                    "bare_daemon_warnings": ["dev.owo.authd"],
                    "items": [
                        { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" },
                        { "bundle_id": "dev.owo.authd", "id": "code_signing", "status": "denied", "dr_stable": false, "dr_fingerprint": "cdhash:bad", "is_bare_daemon": true }
                    ]
                });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            3 => {
                // Stable DR, Documents not yet approved (PermissionUnapproved).
                let payload = json!({
                    "schema_version": 1,
                    "host_id": "local",
                    "items": [
                        { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" }
                    ]
                });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            4 => {
                // Stable DR + Documents granted -> Allowed!
                let payload = json!({
                    "schema_version": 1,
                    "host_id": "local",
                    "items": [
                        { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" },
                        { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
                    ]
                });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            5 => {
                // Stable DR + Documents denied.
                let payload = json!({
                    "schema_version": 1,
                    "host_id": "local",
                    "items": [
                        { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true, "dr_fingerprint": "team:OK" },
                        { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "denied", "dr_stable": true }
                    ]
                });
                rt.apply_auth_permissions_payload(payload.as_object().ok_or("obj")?);
            }
            6 => {
                // Switch active session between protected Documents repo and unprotected repo.
                let next_sid = if step % 2 == 0 {
                    &safe_sid
                } else {
                    &docs_sid
                };
                let _ = rt.shell_mut().left_rail_mut().select_session(next_sid);
                let _ = rt.poll_live_data();
            }
            _ => {
                // Rapid Cmd+R injection + unlock attempt.
                let _ = rt.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::KeyTap {
                        key: "r".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }],
                    extra: Map::new(),
                })?;
                if rt.tcc_gate().dr_state() != TccDrState::Stable {
                    assert!(
                        !rt.unlock_tcc_scope(TccProtectedFolder::Documents),
                        "step {step}: unlock_tcc_scope MUST return false when DR != Stable"
                    );
                }
            }
        }

        // Invariant 1: Whenever DR != Stable, Documents MUST remain paused (never Allowed).
        let gate_decision = rt.tcc_gate().check_path(&docs_repo);
        match rt.tcc_gate().dr_state() {
            TccDrState::Unaudited => {
                assert_eq!(
                    gate_decision,
                    TccGateDecision::Paused {
                        folder: TccProtectedFolder::Documents,
                        reason: TccGateBlockReason::DrUnaudited,
                    },
                    "step {step}: Unaudited must fail closed as DrUnaudited"
                );
            }
            TccDrState::Unstable => {
                assert_eq!(
                    gate_decision,
                    TccGateDecision::Paused {
                        folder: TccProtectedFolder::Documents,
                        reason: TccGateBlockReason::DrUnstable,
                    },
                    "step {step}: Unstable must fail closed as DrUnstable"
                );
            }
            TccDrState::Stable => {}
        }

        // Invariant 2: Right Panel tcc_card NEVER disagrees with active CWD's gate decision.
        let active_cwd = rt.shell().active_session_cwd().to_path_buf();
        if active_cwd == safe_repo {
            assert!(
                rt.shell().right_panel().tcc_card.is_none(),
                "step {step}: unprotected CWD must never retain stale tcc_card"
            );
        } else if active_cwd == docs_repo {
            match gate_decision {
                TccGateDecision::Allowed => {
                    assert!(
                        rt.shell().right_panel().tcc_card.is_none(),
                        "step {step}: Allowed Documents scope must clear tcc_card"
                    );
                }
                TccGateDecision::Paused { reason, .. } => {
                    if let Some(ref card) = rt.shell().right_panel().tcc_card {
                        assert_eq!(
                            card.reason, reason,
                            "step {step}: Right Panel tcc_card reason must match live gate"
                        );
                        if reason == TccGateBlockReason::DrUnstable {
                            assert!(
                                !card.unstable_bundles.is_empty(),
                                "step {step}: DrUnstable card must list offending bundles"
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
