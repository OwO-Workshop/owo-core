//! Unit and integration tests verifying 100% real dogfooding workspace readiness
//! (`OwO-Workshop/owo-core-v2#95`, Pillar 6 Truthful Omission) while preserving
//! `with_v16_demo_workspace()` visual regression parity.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::{ArtifactKind, ArtifactRef, InjectBatchParams, InjectEvent};
use owo_mux::atlas_cache::{BuddyBadge, BuddyPose};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::headless::{HeadlessCaptureState, RIGHT_PANEL_WIDTH, SESSION_TILE_HEIGHT};
use owo_mux::left_rail::{SessionLinkState, SessionStatus};
use owo_mux::live_data::{
    artifact_entry_from_ref, artifact_kind_from_path, canonical_auth_provider_key,
    classify_ticket_status, compute_cpu_sample, extract_artifact_refs, format_relative_age,
    format_ttl_remaining, is_external_open_artifact, local_hostname, map_auth_list_to_providers,
    map_ptyd_sessions, map_service_health_to_daemons, map_speak_dictations, merge_artifacts,
    merge_auth_providers, parse_gh_issues_json, resolve_artifacts_dir, resolve_git_repo_root,
    resolve_release_current_binary, resolve_workspace_root, sample_cpu_cores, sample_memory,
    sample_volumes, workspace_name_from_cwd, BinaryWatch, IssuesRefresh, LiveDataPoller,
    LiveDataUpdate, TicketStatus, GITHUB_ISSUES_INTERVAL,
};
use owo_mux::render_target::{
    MetalOffscreenTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::right_panel::{RightPanelTab, SpeakStatus};
use owo_mux::runtime_bridge::{
    build_helper_agent_argv, detect_busy_state_for_profile, format_helper_agent_prompt,
    parse_ctx_pct_for_profile, AgentActivitySignal, HelperAgentKind, HelperAgentPreference,
    HelperAgentRunner, MuxRuntime, DEFAULT_HELPER_AGENT_TIMEOUT, PTY_IDLE_PROMPT_SETTLE_MS,
    PTY_IDLE_TIMEOUT_MS,
};
use owo_mux::shell::{
    AuthShellAction, BoringShell, HelperAgentRequest, HelperLogKind, PtyShellAction, RefreshRequest,
};
use owo_mux::top_bar::{AuthFocusItem, AuthProviderStatus, AuthProviderSummary};
use owo_ptyd::artifacts::{
    read_file_preview, scan_artifacts_dir, scan_session_artifacts, validate_artifact_path,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FORBIDDEN_PLACEHOLDERS: &[&str] = &[
    "prod-api",
    "mini-shell",
    "prod-api needs you!",
    "owo-spec needs you!",
    "CTX 34%",
    "#140",
    "#141",
    "#139",
    "Warm launchd peer handoff",
    "plan.md",
    "critique-digest.md",
    "0xProto Font Spec",
    "AWS expiring",
    "aws-ssm",
    "config.set #118",
    "$ cargo test",
    "$ owo status",
    "$ owo session attach",
    "[OK] attached via stream.open socketpair",
    "Summarize open tickets #141",
    "OWO-MUX · CLAUDE",
    "reset 2h 14m",
    "612 GB / 1.8 TB",
    "fd=14",
    "fd=19",
];

const FORBIDDEN_DEMO_SESSION_CARDS: &[&str] = &["owo-hardware", "owo-speak", "owo-macros"];

fn all_scene_text(scene: &RenderScene) -> String {
    scene
        .texts
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_no_placeholders(label: &str, text: &str) {
    for needle in FORBIDDEN_PLACEHOLDERS {
        assert!(
            !text.contains(needle),
            "{label} must not contain placeholder '{needle}'; got:\n{text}"
        );
    }
}

fn make_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn live_workspace_has_zero_placeholder_strings_across_all_tabs_popovers_and_modals() -> TestResult {
    let dir = make_temp_dir("owo-live-ws")?;
    let mut shell = BoringShell::with_v16_live_workspace(Some(dir.clone()), Some("macbook".into()));

    // 1. Left rail: zero default folders; 1 clean top-level ungrouped shell session named after cwd + real host.
    assert!(shell.is_live_workspace());
    assert!(shell.left_rail().folders().is_empty());
    assert_eq!(shell.left_rail().sessions().len(), 1);
    let sess = &shell.left_rail().sessions()[0];
    assert_eq!(sess.folder_id(), None);
    assert_eq!(sess.name, workspace_name_from_cwd(&dir));
    assert_eq!(sess.host, "macbook");
    assert!(!shell.left_rail().habitat().is_alert);
    assert_eq!(shell.terminal().with_vt(|vt| vt.scrollback_len()), 0);

    // 2. Telemetry strip omits CTX / 5H / 7D when no real agent telemetry exists.
    let (base_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_000)?;
    assert!(
        !base_scene
            .quads
            .iter()
            .any(|q| q.id.starts_with("folder_hdr_")),
        "live workspace with zero folders must render zero folder header quads"
    );
    assert!(
        base_scene
            .quads
            .iter()
            .any(|q| q.id == "session_tile_local-1"),
        "live workspace must render top-level ungrouped session tile"
    );
    let base_text = all_scene_text(&base_scene);
    assert_no_placeholders("live base scene", &base_text);
    for card in FORBIDDEN_DEMO_SESSION_CARDS {
        assert!(
            !base_text.contains(card),
            "live left rail must not contain demo session card '{card}'"
        );
    }
    assert!(
        !base_scene.texts.iter().any(|t| matches!(
            t.id.as_str(),
            "telemetry_label_ctx" | "telemetry_label_5h" | "telemetry_label_7d"
        )),
        "live telemetry strip must omit CTX/5H/7D when no agent telemetry exists"
    );
    for id in [
        "telemetry_label_cpu",
        "telemetry_label_ram",
        "telemetry_label_ssd",
    ] {
        assert!(
            base_scene.texts.iter().any(|t| t.id == id),
            "live telemetry strip must render {id}"
        );
    }

    // 3. Right Panel: Tickets / Speak / Files empty states contain zero placeholders.
    assert!(base_text.contains("No open issues"));

    shell.right_panel_mut().set_tab(RightPanelTab::Speak);
    let (speak_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_100)?;
    let speak_text = all_scene_text(&speak_scene);
    assert_no_placeholders("live speak tab", &speak_text);
    assert!(speak_scene
        .texts
        .iter()
        .any(|t| t.id == "right_speak_controls_sec_title" && t.text == "OWO SPEAK"));
    assert!(speak_scene
        .texts
        .iter()
        .any(|t| t.id == "right_speak_controls_sec_count" && t.text == "OFFLINE"));
    assert!(speak_text.contains("Dictate"));
    assert!(speak_text.contains("Meeting"));
    assert!(speak_text.contains("No dictations yet"));

    shell.right_panel_mut().set_tab(RightPanelTab::Files);
    let (files_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_200)?;
    let files_text = all_scene_text(&files_scene);
    assert_no_placeholders("live artifacts tab", &files_text);
    assert!(files_text.contains("Artifacts"));
    assert!(files_text.contains("ARTIFACTS"));
    assert!(files_text.contains("No artifacts yet"));

    // 4. Top Bar Auth popover: clean unconfigured state, zero fake AWS/prod/staging/sandbox.
    shell.top_bar_mut().toggle_auth_popover();
    let (auth_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_300)?;
    let auth_text = all_scene_text(&auth_scene);
    assert_no_placeholders("live auth popover", &auth_text);
    assert!(auth_text.contains("No auth configured"));
    shell.top_bar_mut().close_popovers();

    // 5. System Monitor (Cmd+M): truthful offline daemons, omitted agent pace, no fake ext SSD.
    let _ = shell.monitor_wire_mut().on_cmd_m(false);
    let (mon_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_400)?;
    let mon_text = all_scene_text(&mon_scene);
    assert_no_placeholders("live monitor modal", &mon_text);
    assert!(mon_text.contains("0 / 7 ONLINE"));
    assert!(mon_text.contains("offline"));
    assert!(mon_text.contains("None mounted"));
    assert!(
        !mon_scene.quads.iter().any(|q| q.id == "monitor_pace_sec"),
        "live monitor without agent telemetry must omit monitor_pace_sec completely"
    );
    assert!(
        !mon_scene
            .texts
            .iter()
            .any(|t| t.id.starts_with("monitor_pace")),
        "live monitor without agent telemetry must emit zero monitor_pace texts"
    );

    // 6. Wire Inspector (Cmd+M x2): starts empty, zero synthetic frames, real detached PTY strip.
    let _ = shell.monitor_wire_mut().on_cmd_m(true);
    assert!(shell.monitor_wire().wire_frames().is_empty());
    let (wire_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_500)?;
    let wire_text = all_scene_text(&wire_scene);
    assert_no_placeholders("live wire modal", &wire_text);
    assert!(wire_text.contains("Waiting for live owod.sock frames"));
    assert!(wire_text.contains("detached"));
    shell.monitor_wire_mut().close();

    // 7. New Session Picker (Cmd+P) & Helper Modal /status.
    let clock = ManualClock::new(2_000);
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let (picker_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 2_100)?;
    let picker_text = all_scene_text(&picker_scene);
    assert_no_placeholders("live session picker", &picker_text);
    for card in FORBIDDEN_DEMO_SESSION_CARDS {
        assert!(
            !picker_text.contains(card),
            "live session picker must not contain demo template '{card}'"
        );
    }
    assert!(picker_text.contains("Local Shell (zsh)"));
    assert!(!picker_text.contains("Workspace Shell"));
    assert!(!picker_text.contains("Home Shell (~)"));
    assert!(picker_text.contains("+ New Folder"));

    // Pressing Enter in live Session Picker spawns a real session in active cwd with cwd set.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    assert_eq!(shell.left_rail().sessions().len(), 2);
    assert!(
        shell.left_rail().folders().is_empty(),
        "new live sessions must join as ungrouped top-level tiles without creating a folder"
    );
    assert!(
        shell
            .left_rail()
            .sessions()
            .iter()
            .all(|s| s.folder_id().is_none()),
        "all live sessions created via picker must start ungrouped"
    );
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession { cwd: Some(c), .. } if c == &dir.to_string_lossy()
        )),
        "expected CreateSession with real cwd, got: {actions:?}"
    );
    // Live mode must NOT synthesize mock wire frames for UI actions.
    assert!(shell.monitor_wire().wire_frames().is_empty());

    // Helper modal /status prints live daemons, CPU/RAM/SSD, and real sessions.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 2,
                },
                InjectEvent::Text {
                    text: "/status".into(),
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let helper_out = shell
        .helper_lines()
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert_no_placeholders("live helper /status", &helper_out);
    assert!(helper_out.contains("daemons 0/7 online"));
    assert!(helper_out.contains("CPU 0% RAM 0% SSD 0%"));
    assert!(helper_out.contains("2 sessions"));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn real_macos_samplers_return_sane_non_zero_metrics() {
    let mut prev = None;
    let cpu1 = sample_cpu_cores(&mut prev);
    assert!(cpu1.is_some(), "sample_cpu_cores must succeed on macOS");
    if let Some(c) = cpu1 {
        assert!(!c.per_core.is_empty(), "must detect >= 1 CPU core");
        assert!(c.overall_pct <= 100);
        assert!(c.per_core.iter().all(|&p| p <= 100));
    }
    let cpu2 = sample_cpu_cores(&mut prev);
    assert!(cpu2.is_some(), "second delta sample_cpu_cores must succeed");

    let mem = sample_memory();
    assert!(mem.is_some(), "sample_memory must succeed on macOS");
    if let Some(m) = mem {
        assert!(m.total_gb >= 1.0, "total RAM must be >= 1 GiB");
        assert!(m.active_gb > 0.0, "active RAM must be > 0 GiB");
        assert!(m.wired_gb > 0.0, "wired RAM must be > 0 GiB");
        assert!(m.used_pct <= 100);
    }

    let vols = sample_volumes();
    assert!(vols.is_some(), "sample_volumes must succeed on macOS");
    if let Some(v) = vols {
        assert!(v.sys_ssd_total_gb > 1.0, "system SSD total must be > 1 GB");
        assert!(v.ssd_used_pct <= 100);
    }

    assert!(!local_hostname().is_empty());
}

#[test]
fn compute_cpu_sample_handles_deltas_and_empty_safely() {
    assert!(compute_cpu_sample(&[], None).is_none());
    let t0 = vec![[100u32, 50, 850, 0], [200, 100, 700, 0]];
    let s0 = compute_cpu_sample(&t0, None);
    assert!(matches!(s0, Some(ref c) if c.per_core == vec![15, 30] && c.overall_pct == 22));

    let t1 = vec![[150u32, 100, 950, 0], [300, 100, 800, 0]];
    let s1 = compute_cpu_sample(&t1, Some(&t0));
    // Core 0: busy delta = 100, idle delta = 100 -> 50%; Core 1: busy delta = 100, idle delta = 100 -> 50%.
    assert!(matches!(s1, Some(ref c) if c.per_core == vec![50, 50] && c.overall_pct == 50));
}

#[test]
fn gh_issues_json_parser_maps_real_fields_labels_urls_and_errors() -> TestResult {
    let raw = r#"[
      {
        "number": 95,
        "title": "Remove placeholder demo data",
        "state": "OPEN",
        "labels": [{"name": "dogfood"}, {"name": "runbook:03-implement"}],
        "body": "Wire real workspace data across live mode.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/95"
      },
      {
        "number": 96,
        "title": "Crisp retina text",
        "state": "OPEN",
        "labels": [],
        "body": "",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/96"
      }
    ]"#;
    let tickets = parse_gh_issues_json(raw, None)?;
    assert_eq!(tickets.len(), 2);
    assert_eq!(tickets[0].id, "#95");
    assert_eq!(tickets[0].repo, "OwO-Workshop/owo-core-v2");
    assert_eq!(tickets[0].status, "in_progress");
    assert_eq!(tickets[0].labels, vec!["dogfood", "runbook:03-implement"]);
    assert_eq!(
        tickets[0].url.as_deref(),
        Some("https://github.com/OwO-Workshop/owo-core-v2/issues/95")
    );
    assert_eq!(tickets[1].status, "open");
    assert_eq!(tickets[1].body, "No description provided.");

    assert!(parse_gh_issues_json("not json", None).is_err());
    assert!(parse_gh_issues_json("{}", None).is_err());
    assert!(parse_gh_issues_json("[]", None)?.is_empty());
    Ok(())
}

#[test]
fn owo_artifacts_scanner_filters_non_artifacts_and_previews_handle_text_binary_and_missing(
) -> TestResult {
    assert_eq!(format_relative_age(12), "just now");
    assert_eq!(format_relative_age(125), "2m");
    assert_eq!(format_relative_age(3_700), "1h");
    assert_eq!(format_relative_age(260_000), "3d");

    // Headless tab parser accepts both "artifacts" and backwards-compatible "files".
    assert_eq!(
        HeadlessCaptureState::parse_tab("artifacts")
            .map_err(|e| format!("parse artifacts: {e}"))?,
        RightPanelTab::Files
    );
    assert_eq!(
        HeadlessCaptureState::parse_tab("files").map_err(|e| format!("parse files: {e}"))?,
        RightPanelTab::Files
    );

    // Missing and empty artifact directories return an empty list cleanly.
    let base = make_temp_dir("owo-artifacts-test")?;
    let missing_dir = base.join("does-not-exist");
    assert!(scan_artifacts_dir(&missing_dir, 25).is_empty());

    let artifacts_dir = resolve_artifacts_dir(Some(&base)).ok_or("resolve_artifacts_dir")?;
    assert_eq!(artifacts_dir, base.join("artifacts"));
    fs::create_dir_all(&artifacts_dir)?;
    assert!(scan_artifacts_dir(&artifacts_dir, 25).is_empty());

    // Populate real artifact files with distinct mtimes to verify newest-first sorting and ages.
    let now = SystemTime::now();
    let set_age = |path: &std::path::Path, secs_ago: u64| -> Result<(), std::io::Error> {
        let f = fs::File::options().write(true).open(path)?;
        let ts = now
            .checked_sub(std::time::Duration::from_secs(secs_ago))
            .unwrap_or(UNIX_EPOCH);
        f.set_modified(ts)
    };

    let md_path = artifacts_dir.join("plan.md");
    fs::write(&md_path, "# Release Plan\nAll checks green.\n")?;
    set_age(&md_path, 260_000)?; // 3d

    let json_path = artifacts_dir.join("summary.json");
    fs::write(&json_path, "{\"status\":\"ok\"}\n")?;
    set_age(&json_path, 3_700)?; // 1h

    let txt_path = artifacts_dir.join("big.txt");
    fs::write(&txt_path, "a".repeat(8_000))?;
    set_age(&txt_path, 125)?; // 2m

    let pdf_path = artifacts_dir.join("spec.pdf");
    fs::write(&pdf_path, b"%PDF-1.7\n")?;
    set_age(&pdf_path, 65)?; // 1m

    let png_path = artifacts_dir.join("capture.png");
    fs::write(&png_path, [0x89u8, b'P', b'N', b'G', 0x00, 0x01, 0x02])?;
    set_age(&png_path, 15)?; // just now

    let html_path = artifacts_dir.join("proof.html");
    fs::write(&html_path, "<!doctype html><h1>Proof</h1>")?;
    set_age(&html_path, 2)?; // newest

    // Non-artifact clutter that MUST NEVER appear in the Artifacts tab.
    fs::write(artifacts_dir.join("main.rs"), "fn main() {}\n")?;
    fs::write(artifacts_dir.join("Cargo.toml"), "[package]\n")?;
    fs::write(artifacts_dir.join("log.tsv"), "ts\tpath\n")?;
    fs::write(artifacts_dir.join(".last-opened"), "proof.html\n")?;
    fs::create_dir_all(artifacts_dir.join("subdir"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&html_path, artifacts_dir.join("latest.html"))?;

    let scanned = scan_artifacts_dir(&artifacts_dir, 25);
    let titles: Vec<&str> = scanned.iter().map(|a| a.title.as_str()).collect();
    assert_eq!(
        titles,
        vec![
            "proof.html",
            "capture.png",
            "spec.pdf",
            "big.txt",
            "summary.json",
            "plan.md",
        ],
        "artifacts must be sorted newest-first with zero non-artifact clutter"
    );
    assert_eq!(scanned[0].updated_label, "just now");
    assert_eq!(scanned[3].updated_label, "2m");
    assert_eq!(scanned[4].updated_label, "1h");
    assert_eq!(scanned[5].updated_label, "3d");
    assert_eq!(scan_artifacts_dir(&artifacts_dir, 2).len(), 2);
    assert!(scan_artifacts_dir(&artifacts_dir, 0).is_empty());
    assert_eq!(artifact_kind_from_path(&html_path), Some("HTML"));
    assert_eq!(artifact_kind_from_path(&md_path), Some("Markdown"));
    assert_eq!(artifact_kind_from_path(&txt_path), Some("Text"));
    assert_eq!(artifact_kind_from_path(&png_path), Some("PNG"));
    assert_eq!(artifact_kind_from_path(&json_path), Some("JSON"));
    assert_eq!(artifact_kind_from_path(&pdf_path), Some("PDF"));
    assert_eq!(
        artifact_kind_from_path(&artifacts_dir.join("main.rs")),
        None
    );

    assert!(is_external_open_artifact(&html_path));
    assert!(is_external_open_artifact(&png_path));
    assert!(is_external_open_artifact(&pdf_path));
    assert!(!is_external_open_artifact(&md_path));
    assert!(!is_external_open_artifact(&txt_path));
    assert!(!is_external_open_artifact(&json_path));

    // Bounded text previews and fail-closed external opener checks.
    let md_prev = read_file_preview(&md_path, 4096);
    assert!(md_prev.contains("# Release Plan"));
    let bin_prev = read_file_preview(&png_path, 4096);
    assert!(bin_prev.contains("[Binary file"));
    let big_prev = read_file_preview(&txt_path, 512);
    assert!(big_prev.contains("[truncated]"));
    let missing_prev = read_file_preview(&artifacts_dir.join("does-not-exist.md"), 512);
    assert_eq!(missing_prev, "[File unavailable]");

    assert!(validate_artifact_path(&artifacts_dir.join("main.rs")).is_err());
    assert!(validate_artifact_path(&artifacts_dir.join("latest.html")).is_err());
    assert!(validate_artifact_path(&artifacts_dir.join("../escape.html")).is_err());
    assert!(validate_artifact_path(&artifacts_dir.join("missing.html")).is_err());

    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn service_health_auth_list_speak_dictations_and_ptyd_hot_reload_mappings() -> TestResult {
    // 1. Service health mapping: stopped services truthfully show offline.
    let health_val = json!({
        "services": [
            { "service_id": "ptyd", "online": true },
            { "service_id": "auth", "online": true },
            { "service_id": "speak", "online": false }
        ]
    });
    let health_map = health_val.as_object().ok_or("health map")?;
    let (daemons, speak_on) = map_service_health_to_daemons(health_map, true);
    assert!(!speak_on);
    assert!(daemons.iter().any(|d| d.name == "owod" && d.online));
    assert!(daemons.iter().any(|d| d.name == "owo-ptyd" && d.online));
    assert!(daemons.iter().any(|d| d.name == "owo-authd" && d.online));
    assert!(daemons.iter().any(|d| d.name == "owo-speak" && !d.online));
    assert!(daemons.iter().any(|d| d.name == "owo-macros" && !d.online));

    // 2. Auth list mapping: empty & real profiles.
    let empty_auth = json!({ "enabled_providers": ["gh"], "profiles": [] });
    assert!(map_auth_list_to_providers(empty_auth.as_object().ok_or("obj")?, 10_000).is_empty());
    let now_ms = 1_700_000_000_000u64;
    let real_auth = json!({
        "enabled_providers": ["gh", "claude"],
        "profiles": [
            {
                "provider": "gh",
                "profile": "personal",
                "status": "fresh",
                "tier": "tier1_instant",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 7_200_000
            },
            {
                "provider": "claude",
                "profile": "team",
                "status": "expiring",
                "tier": "tier2_resume",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 600_000
            }
        ]
    });
    let providers = map_auth_list_to_providers(real_auth.as_object().ok_or("obj")?, now_ms);
    assert_eq!(providers.len(), 2);
    let gh = providers.iter().find(|p| p.id == "gh").ok_or("gh")?;
    assert_eq!(gh.status, AuthProviderStatus::Fresh);
    assert_eq!(gh.ttl_label, "2h");
    let claude = providers
        .iter()
        .find(|p| p.id == "claude")
        .ok_or("claude")?;
    assert_eq!(claude.status, AuthProviderStatus::Expiring);
    assert_eq!(claude.ttl_label, "10m");
    assert_eq!(format_ttl_remaining(None, now_ms), "—");
    assert_eq!(format_ttl_remaining(Some(now_ms - 1), now_ms), "expired");

    // 3. Speak dictation_list mapping.
    let speak_val = json!({
        "dictations": [
            {
                "id": "d-99",
                "text": "run cargo check",
                "duration_ms": 2400,
                "created_at_unix_ms": now_ms - 120_000
            }
        ]
    });
    let dicts = map_speak_dictations(speak_val.as_object().ok_or("obj")?, now_ms);
    assert_eq!(dicts.len(), 1);
    assert_eq!(dicts[0].id, "d-99");
    assert_eq!(dicts[0].text, "run cargo check");
    assert_eq!(dicts[0].duration_label, "2.4s");
    assert_eq!(dicts[0].time_label, "2m");

    // 4. owo-ptyd session_list hot-reload hydration preserves live sessions, skips dead ones.
    let pty_list = json!({
        "sessions": [
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "pty-live-1",
                    "title": "owo-core-v2",
                    "folder_id": "LOCAL",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            },
            {
                "live": false,
                "link_state": "disconnected",
                "session": {
                    "session_id": "pty-dead-2",
                    "title": "stale-shell"
                }
            }
        ]
    });
    let mapped = map_ptyd_sessions(pty_list.as_object().ok_or("obj")?, "my-mac");
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].session_id, "pty-live-1");
    assert_eq!(mapped[0].host, "my-mac");

    // 5. End-to-end runtime application.
    let target = MetalOffscreenTarget::new()?;
    let mut rt =
        MuxRuntime::new_live(ManualClock::new(100), target, MockAudioBackend::new(), None)?;
    let (auth_on, speak_is_on, ptyd_on) = rt.apply_service_health(health_map, true);
    assert!(auth_on);
    assert!(!speak_is_on);
    assert!(ptyd_on);
    assert!(!rt.shell().right_panel().speak_online);
    assert_eq!(rt.shell().right_panel().speak_status, SpeakStatus::Idle);

    rt.apply_auth_list(real_auth.as_object().ok_or("obj")?);
    assert_eq!(rt.shell().top_bar().auth_providers.len(), 2);

    rt.apply_speak_dictations(speak_val.as_object().ok_or("obj")?);
    assert!(rt.shell().right_panel().speak_online);
    assert_eq!(rt.shell().right_panel().dictations.len(), 1);

    assert!(rt.apply_live_ptyd_sessions(pty_list.as_object().ok_or("obj")?));
    assert_eq!(rt.shell().left_rail().active_session_id(), "pty-live-1");
    assert_eq!(rt.pty_id_for_session("pty-live-1"), Some("pty-live-1"));

    // Verify demo workspace constructor still remains intact for visual regression tests.
    let demo = BoringShell::with_v16_demo_workspace();
    assert!(!demo.is_live_workspace());
    assert_eq!(demo.left_rail().sessions().len(), 6);
    assert_eq!(demo.telemetry().ctx_pct, Some(34));

    let _: Value = json!({});
    Ok(())
}

fn sample_cli_auth_providers(gh_fresh: bool, with_tailnet: bool) -> Vec<AuthProviderSummary> {
    let ts_profile = if with_tailnet {
        "mbp · dev.ts.net".to_owned()
    } else {
        "mbp".to_owned()
    };
    let (gh_status, gh_profile, gh_ttl) = if gh_fresh {
        (AuthProviderStatus::Fresh, "octocat".to_owned(), "cli")
    } else {
        (
            AuthProviderStatus::NeedsLogin,
            "not signed in".to_owned(),
            "—",
        )
    };
    vec![
        AuthProviderSummary {
            id: "gemini".to_owned(),
            label: "Gemini (agy)".to_owned(),
            description: "Gemini / Antigravity CLI OAuth".to_owned(),
            tier: 2,
            profile: "dev@example.com".to_owned(),
            profiles: vec!["dev@example.com".to_owned()],
            status: AuthProviderStatus::Fresh,
            ttl_label: "cli".to_owned(),
            enabled: true,
        },
        AuthProviderSummary {
            id: "github".to_owned(),
            label: "GitHub (gh)".to_owned(),
            description: "GitHub CLI authentication".to_owned(),
            tier: 1,
            profiles: vec![gh_profile.clone()],
            profile: gh_profile,
            status: gh_status,
            ttl_label: gh_ttl.to_owned(),
            enabled: true,
        },
        AuthProviderSummary {
            id: "tailscale".to_owned(),
            label: "Tailscale".to_owned(),
            description: "Tailscale mesh identity".to_owned(),
            tier: 1,
            profiles: vec![ts_profile.clone()],
            profile: ts_profile,
            status: AuthProviderStatus::Fresh,
            ttl_label: "cli".to_owned(),
            enabled: true,
        },
    ]
}

#[test]
fn merge_auth_providers_dedups_aliases_and_lets_authd_override() -> TestResult {
    let cli = sample_cli_auth_providers(true, false);

    // Empty authd preserves all 3 CLI providers cleanly.
    let cli_only = merge_auth_providers(&cli, &[]);
    assert_eq!(cli_only.len(), 3);
    assert_eq!(cli_only[0].id, "gemini");
    assert_eq!(cli_only[1].id, "github");
    assert_eq!(cli_only[2].id, "tailscale");

    // authd with alias ID ("gh") + distinct providers ("agy", "claude") overrides matching CLI
    // entries without colliding `agy` onto `gemini`.
    let now_ms = 1_700_000_000_000u64;
    let authd_json = json!({
        "enabled_providers": ["gh", "agy", "gemini", "claude"],
        "profiles": [
            {
                "provider": "gh",
                "profile": "work-org",
                "status": "fresh",
                "tier": "tier1_instant",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 3_600_000
            },
            {
                "provider": "agy",
                "profile": "team-agy",
                "status": "expiring",
                "tier": "tier2_handoff",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 600_000
            },
            {
                "provider": "claude",
                "profile": "personal",
                "status": "fresh",
                "tier": "tier2_handoff",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 7_200_000
            }
        ]
    });
    let authd = map_auth_list_to_providers(authd_json.as_object().ok_or("obj")?, now_ms);
    let merged = merge_auth_providers(&cli, &authd);
    assert_eq!(merged.len(), 5);
    assert_eq!(merged[0].id, "gemini");
    assert_eq!(merged[1].id, "gh");
    assert_eq!(merged[1].profile, "work-org");
    assert_eq!(merged[2].id, "tailscale");
    assert_eq!(merged[2].profile, "mbp");
    assert_eq!(merged[3].id, "agy");
    assert_eq!(merged[3].profile, "team-agy");
    assert_eq!(merged[3].status, AuthProviderStatus::Expiring);
    assert_eq!(merged[4].id, "claude");
    Ok(())
}

#[test]
fn runtime_merges_cli_and_authd_providers_and_renders_topbar_and_popover() -> TestResult {
    let target = MetalOffscreenTarget::new()?;
    let mut rt =
        MuxRuntime::new_live(ManualClock::new(100), target, MockAudioBackend::new(), None)?;

    // Initial live state has zero fake providers.
    assert!(rt.shell().top_bar().auth_providers.is_empty());

    // Probed CLI auth providers populate Top Bar (3/3) and Cmd+U Fleet Auth popover.
    rt.apply_cli_auth_providers(sample_cli_auth_providers(true, true));
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (3, 3));
    assert_eq!(
        rt.shell().top_bar().auth_summary_status(),
        AuthProviderStatus::Fresh
    );

    rt.shell_mut().top_bar_mut().toggle_auth_popover();
    let (scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let text = all_scene_text(&scene);
    assert_no_placeholders("live cli fleet auth popover", &text);
    assert!(text.contains("3/3"));
    assert!(text.contains("FLEET AUTH · 3/3 FRESH"));
    assert!(text.contains("Gemini (agy)"));
    assert!(text.contains("GitHub (gh)"));
    assert!(text.contains("Tailscale"));
    assert!(text.contains("dev@example.com"));

    // Empty owo-authd auth.list MUST NOT wipe out CLI-probed providers.
    let empty_auth = json!({ "enabled_providers": [], "profiles": [] });
    rt.apply_auth_list(empty_auth.as_object().ok_or("obj")?);
    assert_eq!(rt.shell().top_bar().auth_providers.len(), 3);
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (3, 3));

    // authd providers merge without duplicating GitHub, and disappear cleanly if authd goes offline.
    let now_ms = 1_700_000_000_000u64;
    let authd_with_gh_and_claude = json!({
        "enabled_providers": ["gh", "claude"],
        "profiles": [
            {
                "provider": "gh",
                "profile": "work-gh",
                "status": "fresh",
                "tier": "tier1_instant",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 3_600_000
            },
            {
                "provider": "claude",
                "profile": "team",
                "status": "fresh",
                "tier": "tier2_resume",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 3_600_000
            }
        ]
    });
    rt.apply_auth_list(authd_with_gh_and_claude.as_object().ok_or("obj")?);
    assert_eq!(rt.shell().top_bar().auth_providers.len(), 4);
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (4, 4));
    assert!(rt
        .shell()
        .top_bar()
        .auth_providers
        .iter()
        .any(|p| p.id == "gh" && p.profile == "work-gh"));
    assert!(rt
        .shell()
        .top_bar()
        .auth_providers
        .iter()
        .any(|p| p.id == "claude" && p.profile == "team"));

    // Offline owo-authd in service.health drops authd-only providers while keeping CLI providers.
    let offline_health = json!({
        "services": [{ "service_id": "auth", "online": false }]
    });
    let (auth_on, _, _) = rt.apply_service_health(offline_health.as_object().ok_or("obj")?, true);
    assert!(!auth_on);
    assert_eq!(rt.shell().top_bar().auth_providers.len(), 3);
    assert!(rt
        .shell()
        .top_bar()
        .auth_providers
        .iter()
        .all(|p| p.id != "claude"));

    // One provider needing login flips aggregate status to NeedsLogin and 2/3 readout.
    rt.apply_cli_auth_providers(sample_cli_auth_providers(false, false));
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (2, 3));
    assert_eq!(
        rt.shell().top_bar().auth_summary_status(),
        AuthProviderStatus::NeedsLogin
    );
    Ok(())
}

#[test]
fn ticket_114_live_optional_folders_group_creation_and_empty_folder_auto_dissolve() -> TestResult {
    use owo_mux::left_rail::{InlineRenameTarget, LeftRailState};

    let mut rail = LeftRailState::live_local("owo-v2", "macbook", "owo-v2");
    assert!(rail.folders().is_empty());
    assert_eq!(rail.sessions().len(), 1);
    assert_eq!(rail.sessions()[0].folder_id(), None);
    let first_id = rail.sessions()[0].id.clone();

    // New live sessions join top-level ungrouped unless an explicit folder is provided.
    let second_id = rail.create_live_shell_session(None, "api", "macbook", "api");
    assert!(rail.folders().is_empty());
    assert!(rail.sessions().iter().all(|s| s.folder_id().is_none()));

    // Grouping first_id onto second_id creates "Group 1" with [second_id, first_id] and opens inline rename.
    let folder = rail
        .group_sessions_into_folder(&first_id, &second_id)
        .ok_or("expected new folder from grouping two ungrouped sessions")?;
    assert_eq!(folder, "Group 1");
    assert_eq!(rail.folders().len(), 1);
    assert_eq!(rail.folders()[0].name, "Group 1");
    assert_eq!(
        rail.inline_rename_target(),
        Some(InlineRenameTarget::Folder("Group 1".into()))
    );
    let group_members: Vec<&str> = rail
        .sessions()
        .iter()
        .filter(|s| s.folder_id() == Some("Group 1"))
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        group_members,
        vec![second_id.as_str(), first_id.as_str()],
        "new folder must order members as [target_id, dragged_id]"
    );

    // Creating a 3rd live session with folder=None still joins top-level ungrouped even when a folder exists.
    let third_id = rail.create_live_shell_session(None, "docs", "macbook", "docs");
    let third = rail
        .sessions()
        .iter()
        .find(|s| s.id == third_id)
        .ok_or("missing third session")?;
    assert_eq!(third.folder_id(), None);

    // Deleting one member keeps "Group 1" (1 session); deleting the last member auto-dissolves it.
    assert!(rail.delete_session(&first_id));
    assert_eq!(rail.folders().len(), 1);
    assert!(rail.delete_session(&second_id));
    assert!(
        rail.folders().is_empty(),
        "deleting the last session in a folder must dissolve the empty folder"
    );
    assert_eq!(rail.sessions().len(), 1);
    assert_eq!(rail.sessions()[0].id, third_id);
    assert_eq!(rail.sessions()[0].folder_id(), None);
    Ok(())
}

#[test]
fn ticket_109_cmd_r_and_keycap_r_queue_live_refresh_pty_resize_and_reconnect() -> TestResult {
    use std::os::unix::net::UnixStream;

    let dir = make_temp_dir("owo-109-cmd-r")?;
    let mut shell = BoringShell::with_v16_live_workspace(Some(dir.clone()), Some("macbook".into()));
    let clock = ManualClock::new(1_000);
    assert_eq!(shell.take_refresh_request(), None);
    let _ = shell.take_pty_actions();

    // 1. Plain Cmd+R on a detached live session queues LiveRefresh, ResizeSession, and ReconnectActive.
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "r".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Map::new(),
    };
    let out = shell.inject_batch(&batch, &clock)?;
    assert_eq!(
        out.dispatched.first().map(|d| d.action.as_str()),
        Some("chord:cmd+r->refresh")
    );
    assert_eq!(
        shell.take_refresh_request(),
        Some(RefreshRequest::LiveRefresh)
    );
    assert_eq!(shell.take_refresh_request(), None);
    let actions = shell.take_pty_actions();
    let active_sid = shell.left_rail().active_session_id().to_owned();
    let expected_cols = shell.terminal().with_vt(|vt| vt.cols());
    let expected_rows = shell.terminal().with_vt(|vt| vt.rows());
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::ResizeSession { session_id, cols, rows }
                if session_id == &active_sid && *cols == expected_cols && *rows == expected_rows
        )),
        "Cmd+R must queue PtyShellAction::ResizeSession; got {actions:?}"
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::ReconnectActive { session_id } if session_id == &active_sid
        )),
        "Cmd+R on detached live terminal must queue ReconnectActive; got {actions:?}"
    );

    // 2. When PTY is attached, clicking keycap_r queues LiveRefresh + ResizeSession without ReconnectActive.
    let (local_stream, _peer_stream) = UnixStream::pair()?;
    shell.attach_active_pty_stream(local_stream)?;
    let (_, rects) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_500)?;
    let keycap_r = rects
        .iter()
        .find(|r| r.id == "keycap_r")
        .ok_or("missing keycap_r rect")?;
    let click_batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: keycap_r.x + keycap_r.width * 0.5,
            y: keycap_r.y + keycap_r.height * 0.5,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }],
        extra: Map::new(),
    };
    let click_out = shell.inject_batch(&click_batch, &clock)?;
    assert_eq!(
        click_out.dispatched.first().map(|d| d.action.as_str()),
        Some("chord:cmd+r->refresh")
    );
    assert_eq!(
        shell.take_refresh_request(),
        Some(RefreshRequest::LiveRefresh)
    );
    let attached_actions = shell.take_pty_actions();
    assert!(
        attached_actions
            .iter()
            .any(|a| matches!(a, PtyShellAction::ResizeSession { .. })),
        "clicking keycap_r must queue ResizeSession; got {attached_actions:?}"
    );
    assert!(
        !attached_actions
            .iter()
            .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
        "clicking keycap_r on attached PTY must NOT queue ReconnectActive; got {attached_actions:?}"
    );

    // 3. Cmd+Shift+R queues unconditional ForceBinaryReload.
    let shift_batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "r".into(),
            modifiers: vec!["cmd".into(), "shift".into()],
            count: 1,
        }],
        extra: Map::new(),
    };
    let shift_out = shell.inject_batch(&shift_batch, &clock)?;
    assert_eq!(
        shift_out.dispatched.first().map(|d| d.action.as_str()),
        Some("chord:cmd+shift+r->reload")
    );
    assert_eq!(
        shell.take_refresh_request(),
        Some(RefreshRequest::ForceBinaryReload)
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_109_live_data_poller_wakes_immediately_on_trigger_refresh_without_waiting_30s(
) -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let metrics_calls = Arc::new(AtomicUsize::new(0));
    let m = Arc::clone(&metrics_calls);
    let poller = LiveDataPoller::spawn_with_metrics_probe(Box::new(move || {
        m.fetch_add(1, Ordering::SeqCst);
        (None, None, None)
    }));

    // Wait for initial boot cycle to complete.
    let boot_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < boot_deadline && metrics_calls.load(Ordering::SeqCst) < 1 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = poller.drain_updates();
    assert_eq!(metrics_calls.load(Ordering::SeqCst), 1);

    // Trigger immediate refresh: metrics probe must fire immediately without waiting for interval.
    let t0 = Instant::now();
    poller.trigger_refresh();
    let mut saw_metrics = false;
    let refresh_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < refresh_deadline {
        for upd in poller.drain_updates() {
            if matches!(upd, LiveDataUpdate::SystemMetrics { .. }) {
                saw_metrics = true;
            }
        }
        if saw_metrics {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let elapsed = t0.elapsed();
    assert!(
        saw_metrics,
        "trigger_refresh must immediately re-emit SystemMetrics (took {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "trigger_refresh must not wait interval; took {elapsed:?}"
    );
    drop(poller);
    Ok(())
}

#[test]
fn ticket_109_runtime_cmd_r_wakes_poller_requests_owod_sync_and_preserves_active_session(
) -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let dir = make_temp_dir("owo-109-runtime")?;
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(2_000),
        target,
        MockAudioBackend::new(),
        Some(dir.clone()),
    )?;

    let metrics_calls = Arc::new(AtomicUsize::new(0));
    let mc = Arc::clone(&metrics_calls);
    rt.start_live_poller_with_metrics_probe(Box::new(move || {
        mc.fetch_add(1, Ordering::SeqCst);
        (None, None, None)
    }));

    let boot_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < boot_deadline && metrics_calls.load(Ordering::SeqCst) < 1 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = rt.poll_live_data();
    assert_eq!(metrics_calls.load(Ordering::SeqCst), 1);
    assert!(!rt.take_owod_refresh_requested());

    // Inject Cmd+R through MuxRuntime: must wake LiveDataPoller + set owod refresh + expose request.
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "r".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&batch)?;
    assert!(
        rt.take_owod_refresh_requested(),
        "Cmd+R must request immediate owod service.health/auth.list/ptyd.session_list sync"
    );
    assert!(!rt.take_owod_refresh_requested());
    assert_eq!(rt.take_refresh_request(), Some(RefreshRequest::LiveRefresh));

    let wake_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wake_deadline && metrics_calls.load(Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        metrics_calls.load(Ordering::SeqCst) >= 2,
        "Cmd+R via MuxRuntime must immediately wake LiveDataPoller"
    );

    // Verify ptyd session_list refresh preserves the currently selected session rather than snapping to index 0.
    let ptyd_payload = json!({
        "sessions": [
            { "session_id": "s-1", "title": "first", "cwd": dir.to_string_lossy(), "live": true },
            { "session_id": "s-2", "title": "second", "cwd": dir.to_string_lossy(), "live": true }
        ]
    });
    let obj = ptyd_payload.as_object().ok_or("expected json object")?;
    assert!(rt.apply_live_ptyd_sessions(obj));
    assert!(rt.shell_mut().left_rail_mut().select_session("s-2"));
    assert_eq!(rt.shell().left_rail().active_session_id(), "s-2");
    assert!(rt.apply_live_ptyd_sessions(obj));
    assert_eq!(
        rt.shell().left_rail().active_session_id(),
        "s-2",
        "ptyd session_list refresh must preserve the active session selection"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_109_binary_watch_detects_atomic_mv_symlink_swap_and_force_reload() -> TestResult {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = make_temp_dir("owo-109-binwatch")?;
    let bin_path = dir.join("owo-mux");
    fs::write(&bin_path, b"v1")?;
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755))?;

    // 1. Unchanged executable reports no update, but force_reload_target returns it.
    let watch = BinaryWatch::capture(Some(bin_path.clone()), None);
    assert_eq!(watch.updated_binary_path(), None);
    assert_eq!(watch.force_reload_target(), Some(bin_path.clone()));

    // 2. Atomic replacement via write + rename changes inode -> detected immediately.
    let staged = dir.join("owo-mux.staged");
    fs::write(&staged, b"v2-atomic")?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fs::rename(&staged, &bin_path)?;
    assert_eq!(
        watch.updated_binary_path(),
        Some(bin_path.clone()),
        "atomic mv replacement must be detected via inode/mtime change"
    );

    // 3. Non-executable file on disk is ignored safely (never exec a non-executable artifact).
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o644))?;
    assert_eq!(watch.updated_binary_path(), None);
    assert_eq!(watch.force_reload_target(), None);

    // 4. Release-channel symlink swap (`global/releases/current -> rev2`) is detected even when
    //    `current_exe` still points at `rev1`.
    let rel_root = dir.join("global").join("releases");
    let rev1 = rel_root.join("rev1");
    let rev2 = rel_root.join("rev2");
    fs::create_dir_all(&rev1)?;
    fs::create_dir_all(&rev2)?;
    let rev1_bin = rev1.join("owo-mux");
    let rev2_bin = rev2.join("owo-mux");
    fs::write(&rev1_bin, b"release-1")?;
    fs::write(&rev2_bin, b"release-2")?;
    fs::set_permissions(&rev1_bin, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&rev2_bin, fs::Permissions::from_mode(0o755))?;

    let current_link = rel_root.join("current");
    symlink(&rev1, &current_link)?;
    let resolved_channel = resolve_release_current_binary(Some(&dir))
        .ok_or("expected resolved release current binary")?;
    assert_eq!(resolved_channel, current_link.join("owo-mux"));

    let rel_watch = BinaryWatch::capture(Some(rev1_bin.clone()), Some(resolved_channel.clone()));
    assert_eq!(rel_watch.updated_binary_path(), None);

    let next_link = rel_root.join("current.next");
    symlink(&rev2, &next_link)?;
    fs::rename(&next_link, &current_link)?;
    assert_eq!(
        rel_watch.updated_binary_path(),
        Some(resolved_channel.clone()),
        "release symlink flip must trigger reload of current channel binary"
    );
    assert_eq!(rel_watch.force_reload_target(), Some(resolved_channel));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_109_owod_loop_cmd_r_sends_immediate_health_auth_session_list_and_sigwinch_bounce(
) -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use owo_ctl::{
        read_frame, write_frame, Envelope, HelloResult, HelloSnapshot, ThemePreset,
        MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;

    let dir = make_temp_dir("owo-109-owod")?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let sock = dir.join("owod.sock");
    let listener = UnixListener::bind(&sock)?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let seen_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_resizes: Arc<Mutex<Vec<(u16, u16)>>> = Arc::new(Mutex::new(Vec::new()));
    let hub_stop = Arc::new(AtomicBool::new(false));
    let hub_calls = Arc::clone(&seen_calls);
    let hub_resizes = Arc::clone(&seen_resizes);
    let hub_stop_clone = Arc::clone(&hub_stop);

    let hub_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if hub_stop_clone.load(Ordering::Acquire) || Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        };
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_read_timeout(Some(Duration::from_millis(50)));
        while !hub_stop_clone.load(Ordering::Acquire) {
            let env = match read_frame(&mut conn, MAX_FRAME_BYTES) {
                Ok(e) => e,
                Err(_) => continue,
            };
            if let Envelope::Req { id, method, params } = env {
                let mut result = Map::new();
                match method.as_str() {
                    "hello" => {
                        let hr = HelloResult {
                            protocol: PROTOCOL_NAME.into(),
                            negotiated_protocol_version: PROTOCOL_VERSION,
                            server_protocol_version: PROTOCOL_VERSION,
                            server_min_protocol_version: MIN_PROTOCOL_VERSION,
                            protocol_compat: None,
                            daemon_version: "2.0.0-test".into(),
                            session_id: "ses_0123456789abcdef".into(),
                            max_frame_bytes: MAX_FRAME_BYTES as u32,
                            ping_interval_ms: 15_000,
                            idle_timeout_ms: 60_000,
                            capabilities: vec!["commands".into(), "state".into(), "events".into()],
                            snapshot: HelloSnapshot {
                                theme_preset: Some(ThemePreset::OwoBrass),
                                config_rev: 1,
                            },
                            features: vec!["scm_rights".into()],
                            client_id: Some("mux-test".into()),
                            hub_epoch: Some(1),
                        };
                        if let Ok(Value::Object(m)) = serde_json::to_value(hr) {
                            result = m;
                        }
                    }
                    "config.get" => {
                        result.insert("config".into(), json!({}));
                    }
                    "service.health" => {
                        if let Ok(mut g) = hub_calls.lock() {
                            g.push("service.health".into());
                        }
                        result.insert(
                            "services".into(),
                            json!([
                                { "service_id": "auth", "online": true },
                                { "service_id": "ptyd", "online": true }
                            ]),
                        );
                    }
                    "service.call" => {
                        let svc = params
                            .get("service_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let act = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Ok(mut g) = hub_calls.lock() {
                            g.push(format!("{svc}.{act}"));
                        }
                        if svc == "ptyd" && act == "session_list" {
                            result.insert(
                                "sessions".into(),
                                json!([{ "session_id": "local-1", "title": "zsh", "live": true }]),
                            );
                        } else if svc == "ptyd" && act == "session_resize" {
                            if let Some(args) = params.get("arguments").and_then(Value::as_object) {
                                let c =
                                    args.get("cols").and_then(Value::as_u64).unwrap_or(0) as u16;
                                let r =
                                    args.get("rows").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if let Ok(mut g) = hub_resizes.lock() {
                                    g.push((c, r));
                                }
                            }
                        } else if svc == "auth" && act == "list" {
                            result.insert("providers".into(), json!([]));
                        }
                    }
                    _ => {}
                }
                let _ = write_frame(&mut conn, &Envelope::ResOk { id, result }, MAX_FRAME_BYTES);
            }
        }
    });

    let target = MetalOffscreenTarget::new()?;
    let mut rt_raw = MuxRuntime::new_live(
        ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
        Some(dir.clone()),
    )?;
    // Pre-attach a local socketpair so `run_owod_mux_loop` sees an already-attached live PTY.
    let (local_pty, _peer_pty) = UnixStream::pair()?;
    rt_raw.attach_live_pty_for_session("local-1", "local-1".into(), local_pty)?;
    let (expected_cols, expected_rows) = {
        let scr = rt_raw.shell().terminal();
        (scr.with_vt(|vt| vt.cols()), scr.with_vt(|vt| vt.rows()))
    };
    let rt = Arc::new(Mutex::new(rt_raw));

    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_rt = Arc::clone(&rt);
    let mux_stop_clone = Arc::clone(&mux_stop);
    let mux_sock = sock.clone();
    let mux_thread = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_stop_clone));

    // Wait for initial boot `service.health` + `auth.list` (15s timer now armed!).
    let boot_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < boot_deadline {
        let ready = seen_calls.lock().ok().is_some_and(|g| {
            g.iter().any(|c| c == "service.health") && g.iter().any(|c| c == "auth.list")
        });
        if ready {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Clear recorded calls and inject Cmd+R right away (well inside the 2s/15s periodic intervals).
    if let Ok(mut g) = seen_calls.lock() {
        g.clear();
    }
    if let Ok(mut g) = seen_resizes.lock() {
        g.clear();
    }
    {
        let mut guard = rt.lock().map_err(|_| "rt lock poisoned")?;
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "r".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        };
        let _ = guard.inject(&batch)?;
    }

    let refresh_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < refresh_deadline {
        let done = seen_calls.lock().ok().is_some_and(|g| {
            g.iter().any(|c| c == "service.health")
                && g.iter().any(|c| c == "auth.list")
                && g.iter().any(|c| c == "ptyd.session_list")
        }) && seen_resizes.lock().ok().is_some_and(|r| r.len() >= 2);
        if done {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    mux_stop.store(true, Ordering::Release);
    let mux_res = mux_thread.join().map_err(|_| "mux thread panicked")?;
    hub_stop.store(true, Ordering::Release);
    let _ = hub_thread.join();
    assert!(mux_res.is_ok(), "run_owod_mux_loop failed: {mux_res:?}");

    let calls = seen_calls
        .lock()
        .map_err(|_| "calls lock poisoned")?
        .clone();
    let resizes = seen_resizes
        .lock()
        .map_err(|_| "resizes lock poisoned")?
        .clone();
    assert!(
        calls.iter().any(|c| c == "service.health"),
        "Cmd+R must immediately send service.health; got {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "auth.list"),
        "Cmd+R must immediately send auth.list; got {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "ptyd.session_list"),
        "Cmd+R must immediately send ptyd.session_list; got {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == "ptyd.stream_open"),
        "Cmd+R session_list on already-attached PTY must NOT disturb stream_open; got {calls:?}"
    );
    let bounce_cols = if expected_cols > 1 {
        expected_cols - 1
    } else {
        expected_cols + 1
    };
    assert_eq!(
        resizes,
        vec![(bounce_cols, expected_rows), (expected_cols, expected_rows)],
        "Cmd+R must emit 1-col SIGWINCH bounce followed by exact (cols, rows)"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_122_right_panel_artifacts_tab_scans_owo_home_merges_refs_and_handles_clicks() -> TestResult
{
    use std::time::{Duration, Instant};

    let root = make_temp_dir("owo-122-artifacts")?;
    let workspace_cwd = root.join("workspace-repo");
    let owo_home = root.join("owo-home");
    let artifacts_dir = owo_home.join("artifacts");
    fs::create_dir_all(&workspace_cwd)?;
    fs::create_dir_all(&artifacts_dir)?;

    // Put source files in workspace_cwd that MUST NEVER show up in Artifacts tab.
    fs::write(workspace_cwd.join("lib.rs"), "pub fn secret_source() {}\n")?;
    fs::write(
        workspace_cwd.join("Cargo.toml"),
        "[package]\nname=\"repo\"\n",
    )?;

    // Put real OwO artifacts in $OWO_HOME/artifacts/.
    let md_path = artifacts_dir.join("design-notes.md");
    fs::write(&md_path, "# Design Notes\nVariant #16 artifact preview.\n")?;
    let json_path = artifacts_dir.join("metrics.json");
    fs::write(&json_path, "{\"fps\":120,\"panel\":\"artifacts\"}\n")?;
    let html_path = artifacts_dir.join("audit-report.html");
    fs::write(&html_path, "<!doctype html><html><body>Audit</body></html>")?;
    fs::write(artifacts_dir.join("ignored.rs"), "// not an artifact\n")?;

    // The viewer's default poller must not scan. A real owner supplies files instead.
    let default_poller =
        LiveDataPoller::spawn_with_owo_home(workspace_cwd.clone(), Some(owo_home.clone()));
    let poller_deadline = Instant::now() + Duration::from_secs(2);
    let mut running = false;
    while !running && Instant::now() < poller_deadline {
        for upd in default_poller.drain_updates() {
            assert!(!matches!(
                upd,
                LiveDataUpdate::WorkspaceFiles { .. } | LiveDataUpdate::SessionArtifacts { .. }
            ));
            running = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(running);
    drop(default_poller);
    let mut owner = owo_ptyd::PtydService::open(owo_ptyd::PtydConfig::in_dir(&owo_home))?;
    let reply = owner.dispatch_action("artifact_list", Map::new())?;
    let polled_titles: Vec<String> =
        serde_json::from_value::<Vec<owo_ctl::artifacts::ArtifactEntry>>(reply["files"].clone())?
            .into_iter()
            .map(|a| a.title)
            .collect();
    assert!(polled_titles.iter().any(|t| t == "design-notes.md"));
    assert!(polled_titles.iter().any(|t| t == "metrics.json"));
    assert!(polled_titles.iter().any(|t| t == "audit-report.html"));
    assert!(
        !polled_titles
            .iter()
            .any(|t| matches!(t.as_str(), "lib.rs" | "Cargo.toml" | "ignored.rs")),
        "artifact owner must never include workspace source files; got {polled_titles:?}"
    );

    // Verify ArtifactRef conversion, extraction, and deduplicating merge.
    let live_png_path = owo_home.join("global").join("captures").join("shot.png");
    let valid_ref = ArtifactRef {
        artifact_id: "art_live_shot_01".into(),
        path: live_png_path.to_string_lossy().into_owned(),
        mime_type: "image/png".into(),
        byte_len: 1024,
        sha256: "a".repeat(64),
        expires_at_unix_ms: None,
        host_id: None,
        kind: Some(ArtifactKind::Screenshot),
        extra: Map::new(),
    };
    let ref_entry =
        artifact_entry_from_ref(&valid_ref, Some(1_000), 121_000).ok_or("valid ArtifactRef")?;
    assert_eq!(ref_entry.title, "shot.png");
    assert_eq!(ref_entry.kind, "PNG");
    assert_eq!(ref_entry.updated_label, "2m");

    let bad_ref_payload = json!({
        "artifact": {
            "artifact_id": "art_bad",
            "path": "/tmp/../etc/passwd",
            "mime_type": "text/plain",
            "byte_len": 10,
            "sha256": "b".repeat(64)
        }
    });
    let bad_map = bad_ref_payload.as_object().ok_or("bad map")?;
    assert!(
        extract_artifact_refs(bad_map).is_empty(),
        "path traversal ArtifactRef must be rejected fail-closed"
    );

    let dir_entries = scan_artifacts_dir(&artifacts_dir, 25);
    let merged = merge_artifacts(&dir_entries, std::slice::from_ref(&ref_entry), 25);
    assert_eq!(merged[0].title, "shot.png");
    assert!(merged.iter().any(|a| a.title == "design-notes.md"));
    assert!(merged.iter().any(|a| a.title == "audit-report.html"));
    assert!(!merged.iter().any(|a| a.title == "ignored.rs"));

    // Wire full live MuxRuntime rooted at workspace_cwd with explicit owo_home.
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(10_000),
        target,
        MockAudioBackend::new(),
        Some(workspace_cwd.clone()),
    )?
    .with_owo_home(owo_home.clone());

    rt.apply_live_data_update(LiveDataUpdate::WorkspaceFiles {
        cwd: workspace_cwd.clone(),
        files: scan_artifacts_dir(&artifacts_dir, 25),
    });

    // Publish an ArtifactRef via owod state.delta and another via event.emit.
    let state_payload = json!({
        "artifact": {
            "artifact_id": "art_state_01",
            "path": live_png_path.to_string_lossy(),
            "mime_type": "image/png",
            "byte_len": 2048,
            "sha256": "c".repeat(64),
            "kind": "screenshot"
        }
    });
    rt.apply_state_delta(
        Some("mux"),
        "artifact.latest_capture",
        false,
        state_payload.as_object(),
    );

    let event_pdf_path = owo_home.join("artifacts").join("exported.pdf");
    let event_payload = json!({
        "result_ref": {
            "artifact_id": "art_event_02",
            "path": event_pdf_path.to_string_lossy(),
            "mime_type": "application/pdf",
            "byte_len": 4096,
            "sha256": "d".repeat(64)
        }
    });
    let _ = rt.apply_event(
        "artifact.created",
        event_payload.as_object().ok_or("event map")?,
    );

    // Switch to Artifacts tab via headless click and verify scene + Variant #16 invariant.
    let click_tab = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("right_tab_files".into()),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_tab)?;
    assert_eq!(rt.shell().right_panel().active_tab, RightPanelTab::Files);

    let (scene, rects) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let rp_rect = rects
        .iter()
        .find(|r| r.id == "right_panel")
        .ok_or("missing right_panel")?;
    assert!((rp_rect.width - RIGHT_PANEL_WIDTH).abs() < f64::EPSILON);

    let scene_txt = all_scene_text(&scene);
    assert!(scene_txt.contains("Artifacts"));
    assert!(scene_txt.contains("ARTIFACTS"));
    assert!(scene_txt.contains("design-notes.md"));
    assert!(scene_txt.contains("audit-report.html"));
    assert!(scene_txt.contains("shot.png"));
    assert!(scene_txt.contains("exported.pdf"));
    assert!(!scene_txt.contains("lib.rs"));
    assert!(!scene_txt.contains("Cargo.toml"));
    assert!(!scene_txt.contains("ignored.rs"));

    // Click markdown artifact -> bounded inline preview, NO external open.
    let md_idx = rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .position(|a| a.title == "design-notes.md")
        .ok_or("missing design-notes.md")?;
    let click_md = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("right_artifact_{md_idx}")),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_md)?;
    let path = rt
        .take_pending_artifact_open()
        .ok_or("missing owner preview request")?;
    let sid = rt.shell().left_rail().active_session_id().to_owned();
    rt.apply_artifact_preview(&sid, &path, read_file_preview(&path, 6144));

    assert_eq!(rt.shell().right_panel().preview_artifact_idx, Some(md_idx));
    assert!(rt.shell().right_panel().artifacts[md_idx]
        .preview
        .contains("Variant #16 artifact preview."));
    assert!(rt.take_pending_artifact_open().is_none());

    // Click JSON artifact -> bounded inline preview, NO external open.
    let json_idx = rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .position(|a| a.title == "metrics.json")
        .ok_or("missing metrics.json")?;
    let click_json = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("right_artifact_{json_idx}")),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_json)?;
    let path = rt
        .take_pending_artifact_open()
        .ok_or("missing owner preview request")?;
    let sid = rt.shell().left_rail().active_session_id().to_owned();
    rt.apply_artifact_preview(&sid, &path, read_file_preview(&path, 6144));

    assert_eq!(
        rt.shell().right_panel().preview_artifact_idx,
        Some(json_idx)
    );
    assert!(rt.shell().right_panel().artifacts[json_idx]
        .preview
        .contains("\"panel\":\"artifacts\""));
    assert!(rt.take_pending_artifact_open().is_none());

    // Click HTML artifact -> triggers clean external open action.
    let html_idx = rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .position(|a| a.title == "audit-report.html")
        .ok_or("missing audit-report.html")?;
    let click_html = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("right_artifact_{html_idx}")),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_html)?;
    assert_eq!(rt.take_pending_artifact_open(), Some(html_path.clone()));
    // Click PNG and PDF ArtifactRef entries -> trigger clean external open actions too.
    let png_idx = rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .position(|a| a.title == "shot.png")
        .ok_or("missing shot.png")?;
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("right_artifact_{png_idx}")),
            meta: false,
        }],
        extra: Map::new(),
    })?;
    assert_eq!(rt.take_pending_artifact_open(), Some(live_png_path.clone()));

    let pdf_idx = rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .position(|a| a.title == "exported.pdf")
        .ok_or("missing exported.pdf")?;
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("right_artifact_{pdf_idx}")),
            meta: false,
        }],
        extra: Map::new(),
    })?;
    assert_eq!(
        rt.take_pending_artifact_open(),
        Some(event_pdf_path.clone())
    );

    // Background poller refresh MUST NOT re-trigger the external opener!
    rt.trigger_live_refresh();
    let refresh_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < refresh_deadline {
        if rt.poll_live_data() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        rt.take_pending_artifact_open().is_none(),
        "no external open on refresh"
    );

    // Removing the state.delta artifact drops it from the merged list.
    rt.apply_state_delta(Some("mux"), "artifact.latest_capture", true, None);
    assert!(!rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "shot.png"));

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn speak_dictation_list_parses_records_and_legacy_schemas() -> TestResult {
    let now_ms = 1_776_000_000_000u64;

    // 1. Real owo-speak-v2 payload: "records" sorted ascending by monotonic CLOCK_UPTIME_RAW ms,
    //    plus an empty/whitespace record that must be skipped.
    let owo_speak_uptime = json!({
        "records": [
            {
                "id": "rec-older",
                "kind": "dictation",
                "text": "cargo check --workspace",
                "created_at_ms": 12_500,
                "duration_ms": 1800,
                "language": "en"
            },
            {
                "id": "rec-blank",
                "kind": "dictation",
                "text": "   \n\t  ",
                "created_at_ms": 20_000,
                "duration_ms": 400,
                "language": "en"
            },
            {
                "id": "rec-newer",
                "kind": "dictation",
                "text": "open pull request for issue 125",
                "created_at_ms": 48_900,
                "duration_ms": 2400,
                "language": "en",
                "active_target": "owo-mux"
            }
        ]
    });
    let uptime_entries =
        map_speak_dictations(owo_speak_uptime.as_object().ok_or("uptime obj")?, now_ms);
    assert_eq!(uptime_entries.len(), 2);
    assert_eq!(
        uptime_entries[0].id, "rec-newer",
        "ascending owo-speak records must render newest-first"
    );
    assert_eq!(uptime_entries[0].text, "open pull request for issue 125");
    assert_eq!(uptime_entries[0].duration_label, "2.4s");
    assert_eq!(uptime_entries[0].time_label, "recent");
    assert_eq!(uptime_entries[1].id, "rec-older");
    assert_eq!(uptime_entries[1].duration_label, "1.8s");
    assert_eq!(uptime_entries[1].time_label, "recent");

    // 2. "records" with Unix-epoch created_at_ms computes relative age and guards future skew.
    let owo_speak_epoch = json!({
        "records": [
            {
                "id": "epoch-2m",
                "kind": "dictation",
                "text": "ship release notes",
                "created_at_ms": now_ms - 120_000,
                "duration_ms": 3100,
                "language": "en"
            },
            {
                "id": "epoch-future",
                "kind": "dictation",
                "text": "clock skew sample",
                "created_at_ms": now_ms + 30_000,
                "duration_ms": 900,
                "language": "en"
            }
        ]
    });
    let epoch_entries =
        map_speak_dictations(owo_speak_epoch.as_object().ok_or("epoch obj")?, now_ms);
    assert_eq!(epoch_entries.len(), 2);
    assert_eq!(epoch_entries[0].id, "epoch-future");
    assert_eq!(epoch_entries[0].time_label, "just now");
    assert_eq!(epoch_entries[1].id, "epoch-2m");
    assert_eq!(epoch_entries[1].time_label, "2m");
    assert_eq!(epoch_entries[1].duration_label, "3.1s");

    // 3. Legacy schemas ("dictations", "items", "entries" + "created_at_unix_ms", "ts_ms")
    //    and null-key fallback remain backwards compatible.
    let legacy_dictations = json!({
        "dictations": [
            {
                "id": "legacy-1",
                "text": "run clippy",
                "duration_ms": 1500,
                "created_at_unix_ms": now_ms - 3_600_000
            }
        ]
    });
    let legacy_1 = map_speak_dictations(legacy_dictations.as_object().ok_or("legacy 1")?, now_ms);
    assert_eq!(legacy_1.len(), 1);
    assert_eq!(legacy_1[0].id, "legacy-1");
    assert_eq!(legacy_1[0].time_label, "1h");
    assert_eq!(legacy_1[0].duration_label, "1.5s");

    let legacy_items = json!({
        "items": [
            {
                "id": "item-1",
                "transcript": "check logs",
                "ts_ms": now_ms - 180_000,
                "duration_secs": 4.25
            }
        ]
    });
    let legacy_2 = map_speak_dictations(legacy_items.as_object().ok_or("legacy 2")?, now_ms);
    assert_eq!(legacy_2.len(), 1);
    assert_eq!(legacy_2[0].id, "item-1");
    assert_eq!(legacy_2[0].text, "check logs");
    assert_eq!(legacy_2[0].time_label, "3m");
    assert_eq!(legacy_2[0].duration_label, "4.2s");

    let legacy_entries = json!({
        "dictations": null,
        "entries": [
            {
                "id": "entry-a",
                "text": "first untimestamped",
                "time_label": "5m"
            },
            {
                "id": "entry-b",
                "text": "second untimestamped",
                "time_label": "9m"
            }
        ]
    });
    let legacy_3 = map_speak_dictations(legacy_entries.as_object().ok_or("legacy 3")?, now_ms);
    assert_eq!(legacy_3.len(), 2);
    assert_eq!(legacy_3[0].id, "entry-a");
    assert_eq!(legacy_3[0].time_label, "5m");
    assert_eq!(legacy_3[1].id, "entry-b");
    assert_eq!(legacy_3[1].time_label, "9m");

    // 4. End-to-end MuxRuntime::apply_speak_dictations populates Right Panel Speak tab.
    let target = MetalOffscreenTarget::new()?;
    let mut rt =
        MuxRuntime::new_live(ManualClock::new(100), target, MockAudioBackend::new(), None)?;
    assert!(!rt.shell().right_panel().speak_online);
    assert!(rt.shell().right_panel().dictations.is_empty());

    rt.apply_speak_dictations(owo_speak_uptime.as_object().ok_or("rt obj")?);
    assert!(rt.shell().right_panel().speak_online);
    assert_eq!(rt.shell().right_panel().dictations.len(), 2);
    assert_eq!(rt.shell().right_panel().dictations[0].id, "rec-newer");
    assert_eq!(rt.shell().right_panel().dictations[0].time_label, "recent");
    assert_eq!(rt.shell().right_panel().dictations[1].id, "rec-older");

    Ok(())
}

#[test]
fn gh_issues_labels_map_runbook_wip_working_and_blocked_with_10s_poll_interval() -> TestResult {
    assert_eq!(
        GITHUB_ISSUES_INTERVAL,
        Duration::from_secs(10),
        "GitHub issues poll interval must be tightened to 10s"
    );

    assert_eq!(
        classify_ticket_status("OPEN", &["runbook:06-test".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["runbook:08-sign-off".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["WIP".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["working".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["in-progress".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["in_progress".into()]),
        TicketStatus::InProgress
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["blocked".into()]),
        TicketStatus::Blocked
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["runbook:06-test".into(), "needs-human".into()]),
        TicketStatus::Blocked,
        "needs-human/blocked must take precedence over runbook:* labels"
    );
    assert_eq!(
        classify_ticket_status("CLOSED", &["runbook:08-sign-off".into()]),
        TicketStatus::Done,
        "closed issues must remain Done even if stale runbook labels exist"
    );
    assert_eq!(
        classify_ticket_status("OPEN", &["bug".into()]),
        TicketStatus::Open
    );

    let raw = r#"[
      {
        "number": 120,
        "title": "Live ticket & buddy status",
        "state": "OPEN",
        "labels": [{"name": "runbook:06-test"}],
        "body": "Test runbook mapping.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/120"
      },
      {
        "number": 121,
        "title": "WIP label test",
        "state": "OPEN",
        "labels": [{"name": "wip"}],
        "body": "WIP issue.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/121"
      },
      {
        "number": 122,
        "title": "Working label test",
        "state": "OPEN",
        "labels": [{"name": "working"}],
        "body": "Working issue.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/122"
      },
      {
        "number": 123,
        "title": "Blocked ticket",
        "state": "OPEN",
        "labels": [{"name": "runbook:08-sign-off"}, {"name": "needs-human"}],
        "body": "Needs human approval.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/123"
      },
      {
        "number": 124,
        "title": "Explicitly blocked",
        "state": "OPEN",
        "labels": [{"name": "blocked"}],
        "body": "Blocked on upstream.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/124"
      },
      {
        "number": 125,
        "title": "Plain open ticket",
        "state": "OPEN",
        "labels": [{"name": "enhancement"}],
        "body": "Backlog item.",
        "url": "https://github.com/OwO-Workshop/owo-core-v2/issues/125"
      }
    ]"#;

    let tickets = parse_gh_issues_json(raw, None)?;
    assert_eq!(tickets.len(), 6);
    assert_eq!(tickets[0].status, "in_progress");
    assert_eq!(tickets[1].status, "in_progress");
    assert_eq!(tickets[2].status, "in_progress");
    assert_eq!(tickets[3].status, "blocked");
    assert_eq!(tickets[4].status, "blocked");
    assert_eq!(tickets[5].status, "open");

    // Loading a runbook:* ticket into RightPanelState enables the amber blinking pip.
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".into()));
    shell.right_panel_mut().is_open = true;
    shell.right_panel_mut().active_tab = RightPanelTab::Tickets;
    shell.right_panel_mut().tickets = vec![tickets[0].clone()];
    assert!(
        shell.right_panel().has_blinking_pip(),
        "runbook:* -> in_progress ticket must trigger amber blinking pip"
    );

    Ok(())
}

#[test]
fn live_pty_drives_working_idle_attn_focus_clear_error_and_layout_invariance() -> TestResult {
    assert_eq!(PTY_IDLE_TIMEOUT_MS, 12_000);
    assert_eq!(PTY_IDLE_PROMPT_SETTLE_MS, 1_500);

    let clock = ManualClock::new(1_000);
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(clock.clone(), target, MockAudioBackend::new(), None)?;

    // Create a second live session so we have both an active session (s1) and an unfocused session (s2).
    let s1 = rt.shell().left_rail().active_session_id().to_owned();
    let _ = rt.shell_mut().set_session_agent_profile(&s1, "agy");
    let s2 = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "worker",
        "mbp",
        "worker-ws",
    );
    assert!(rt.shell_mut().left_rail_mut().select_session(&s1));

    let (client_1, mut peer_1) = UnixStream::pair()?;
    let (client_2, mut peer_2) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&s1, "pty-1".into(), client_1)?;
    rt.attach_live_pty_for_session(&s2, "pty-2".into(), client_2)?;

    let find_sess = |rt: &MuxRuntime<_, _, _>, id: &str| {
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .cloned()
    };

    // 1. Freshly attached PTY output within < 4s -> Running (working, Typing pose).
    peer_1.write_all(b"cargo test\r\n")?;
    let n = rt.poll_active_terminal()?;
    assert!(n > 0);
    let st1 = find_sess(&rt, &s1).ok_or("missing s1")?;
    assert_eq!(st1.status, SessionStatus::Running);
    assert_eq!(st1.status.status_tag(), "working");
    assert_eq!(
        st1.buddy_pose_and_badge(),
        (BuddyPose::Typing, BuddyBadge::None)
    );

    // 2. Quiet PTY for >= 4s -> Idle (idle, Snoozing / Zz pose) and poll_live_data signals dirty.
    clock.advance_ms(PTY_IDLE_TIMEOUT_MS);
    let _ = rt.poll_active_terminal()?;
    assert!(
        rt.poll_live_data(),
        "poll_live_data must signal dirty after Running -> Idle transition"
    );
    assert!(
        !rt.poll_live_data(),
        "repeated idle poll_live_data with no change must stay clean"
    );
    let st1_idle = find_sess(&rt, &s1).ok_or("missing s1 idle")?;
    assert_eq!(st1_idle.status, SessionStatus::Idle);
    assert_eq!(st1_idle.status.status_tag(), "idle");
    assert_eq!(
        st1_idle.buddy_pose_and_badge(),
        (BuddyPose::Snoozing, BuddyBadge::SleepZz)
    );

    // 3. New PTY output wakes Idle back to Running (working).
    peer_1.write_all(b"running 42 tests\r\n")?;
    let n2 = rt.poll_active_terminal()?;
    assert!(n2 > 0);
    let st1_awake = find_sess(&rt, &s1).ok_or("missing s1 awake")?;
    assert_eq!(st1_awake.status, SessionStatus::Running);

    // 4. BEL (0x07) on unfocused session s2 -> NeedsAttention (attn, Waving / ! pose).
    //    BEL on focused session s1 does NOT set NeedsAttention.
    peer_1.write_all(b"\x07")?;
    peer_2.write_all(b"finished!\x07")?;
    let _ = rt.poll_active_terminal()?;
    let st1_focused_bel = find_sess(&rt, &s1).ok_or("missing s1 after bel")?;
    assert_eq!(
        st1_focused_bel.status,
        SessionStatus::Running,
        "BEL on focused session must not trigger NeedsAttention"
    );
    let st2_attn = find_sess(&rt, &s2).ok_or("missing s2 attn")?;
    assert_eq!(st2_attn.status, SessionStatus::NeedsAttention);
    assert_eq!(st2_attn.status.status_tag(), "attn");
    assert_eq!(
        st2_attn.buddy_pose_and_badge(),
        (BuddyPose::Waving, BuddyBadge::AlertBang)
    );
    assert!(rt.shell().left_rail().has_blinking_pip());

    // 5. Focusing s2 via inject click clears NeedsAttention automatically in runtime_bridge.rs!
    let click_s2 = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("session_tile_{s2}")),
            meta: false,
        }],
        surface: Some("mux".into()),
        extra: Map::new(),
    };
    let _ = rt.inject(&click_s2)?;
    assert_eq!(rt.shell().left_rail().active_session_id(), s2);
    let st2_cleared = find_sess(&rt, &s2).ok_or("missing s2 cleared")?;
    assert_eq!(
        st2_cleared.status,
        SessionStatus::Running,
        "focusing s2 must automatically clear NeedsAttention"
    );

    // 6. Disconnecting / closing peer_2 (EOF) -> Error (error, Alarmed / ? pose, Disconnected).
    drop(peer_2);
    let _ = rt.poll_active_terminal()?;
    let st2_err = find_sess(&rt, &s2).ok_or("missing s2 error")?;
    assert_eq!(st2_err.status, SessionStatus::Error);
    assert_eq!(st2_err.status.status_tag(), "error");
    assert_eq!(st2_err.link_state, SessionLinkState::Disconnected);
    assert!(st2_err.is_disconnected());
    assert_eq!(
        st2_err.buddy_pose_and_badge(),
        (BuddyPose::Alarmed, BuddyBadge::AlarmQuestion)
    );

    // 7. Re-attaching a fresh stream clears Error back to Running.
    let (client_2b, _peer_2b) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&s2, "pty-2".into(), client_2b)?;
    let st2_recovered = find_sess(&rt, &s2).ok_or("missing s2 recovered")?;
    assert_eq!(st2_recovered.status, SessionStatus::Running);
    assert!(!st2_recovered.is_disconnected());

    // 8. Verify 62px tile height & §3.4 Pixel vs Minimal LayoutRect invariance with status tags visible.
    let (boring_scene, boring_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    let _ = rt.apply_config_map(
        json!({ "display.biome": "ancient-temple" })
            .as_object()
            .ok_or("pixel cfg")?,
    )?;
    let (fun_scene, fun_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;

    for id in [
        "top_bar",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let min_r = boring_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing minimal rect")?;
        let pix_r = fun_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing pixel rect")?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
            "§3.4 layout invariance must hold for {id} with live status tags"
        );
    }
    for sid in [&s1, &s2] {
        let tile = boring_scene
            .quads
            .iter()
            .find(|q| q.id == format!("session_tile_{sid}"))
            .ok_or("missing session tile quad")?;
        assert!(
            (tile.height - SESSION_TILE_HEIGHT).abs() < f64::EPSILON,
            "session tile must keep exact 62px height"
        );
        assert!(
            boring_scene
                .texts
                .iter()
                .any(|t| t.id == format!("session_status_tag_{sid}")),
            "Boring mode must render compact status tag"
        );
        assert!(
            fun_scene
                .texts
                .iter()
                .any(|t| t.id == format!("session_status_tag_{sid}")),
            "Fun mode must render compact status tag"
        );
    }

    drop(peer_1);
    Ok(())
}

#[test]
fn ticket_118_map_ptyd_sessions_keeps_ungrouped_folder_id_none() -> TestResult {
    let pty_list = json!({
        "sessions": [
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "s-omitted",
                    "title": "zsh",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            },
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "s-null",
                    "title": "zsh",
                    "folder_id": null,
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            },
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "s-blank",
                    "title": "zsh",
                    "folder_id": "   ",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            },
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "s-grouped",
                    "title": "api",
                    "folder_id": "Work",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            }
        ]
    });

    let mapped = map_ptyd_sessions(pty_list.as_object().ok_or("obj")?, "my-mac");
    assert_eq!(mapped.len(), 4);
    assert_eq!(mapped[0].folder_id, None);
    assert_eq!(mapped[1].folder_id, None);
    assert_eq!(mapped[2].folder_id, None);
    assert_eq!(mapped[3].folder_id.as_deref(), Some("Work"));

    let mut shell = BoringShell::with_v16_live_workspace(None, Some("my-mac".into()));
    shell.hydrate_live_pty_sessions(&mapped);

    let folders: Vec<&str> = shell
        .left_rail()
        .folders()
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(
        folders,
        vec!["Work"],
        "ungrouped live sessions must never resurrect a LOCAL folder"
    );
    for ungrouped_id in ["s-omitted", "s-null", "s-blank"] {
        let item = shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == ungrouped_id)
            .ok_or("missing ungrouped session")?;
        assert_eq!(item.folder_id(), None);
        assert!(item.is_ungrouped());
    }
    let grouped = shell
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-grouped")
        .ok_or("missing grouped session")?;
    assert_eq!(grouped.folder_id(), Some("Work"));
    Ok(())
}

#[test]
fn ticket_118_close_session_emits_pty_close_action_on_both_hold_paths() -> TestResult {
    let clock = ManualClock::new(1_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("devbox".into()));
    let s1 = shell.left_rail().active_session_id().to_owned();

    // Create s2 via Cmd+N.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 300 },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let s2 = shell.left_rail().active_session_id().to_owned();
    assert_ne!(s1, s2);
    let _ = shell.take_pty_actions();

    // Path 1: PointerDown + AdvanceMs (1650ms) hold-to-delete on session_close_<s2>.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    target_id: Some(format!("session_close_{s2}")),
                },
                InjectEvent::AdvanceMs { ms: 1_650 },
                InjectEvent::PointerUp {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let actions_1 = shell.take_pty_actions();
    assert!(
        actions_1.iter().any(|a| matches!(
            a,
            PtyShellAction::CloseSession { session_id } if session_id == &s2
        )),
        "hold-to-delete must emit PtyShellAction::CloseSession for closed session"
    );
    assert_eq!(shell.left_rail().sessions().len(), 1);

    // Create s3 via Cmd+N and delete via PointerHold.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 300 },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let s3 = shell.left_rail().active_session_id().to_owned();
    let _ = shell.take_pty_actions();

    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerHold {
                x: 0.0,
                y: 0.0,
                duration_ms: 1_650,
                button: Some("left".into()),
                target_id: Some(format!("session_close_{s3}")),
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let actions_2 = shell.take_pty_actions();
    assert!(
        actions_2.iter().any(|a| matches!(
            a,
            PtyShellAction::CloseSession { session_id } if session_id == &s3
        )),
        "PointerHold delete must emit PtyShellAction::CloseSession for closed session"
    );
    assert_eq!(shell.left_rail().sessions().len(), 1);

    // Last session cannot be closed and emits no CloseSession.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerHold {
                x: 0.0,
                y: 0.0,
                duration_ms: 1_650,
                button: Some("left".into()),
                target_id: Some(format!("session_close_{s1}")),
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let actions_3 = shell.take_pty_actions();
    assert!(
        !actions_3
            .iter()
            .any(|a| matches!(a, PtyShellAction::CloseSession { .. })),
        "closing final remaining session must be rejected without CloseSession"
    );
    assert_eq!(shell.left_rail().sessions().len(), 1);
    Ok(())
}

#[test]
fn ticket_118_workspace_snapshot_roundtrip_and_live_merge_drops_closed_sessions() -> TestResult {
    use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
    use owo_mux::ChromeStyle;

    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(2_000),
        target,
        MockAudioBackend::new(),
        None,
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());

    // Configure display + workspace state.
    let _ = rt.apply_config_map(
        json!({
            "display.biome": "sakura-shrine",
            "display.audio": true,
            "display.reduce_motion": true,
            "mux.workspace": {
                "version": 1,
                "active_session_id": "pty-keep",
                "right_panel_open": false,
                "right_panel_tab": "speak",
                "folders": [
                    { "name": "Backend", "collapsed": false },
                    { "name": "Notes", "collapsed": true }
                ],
                "sessions": [
                    {
                        "session_id": "pty-keep",
                        "name": "api-server",
                        "folder": "Backend",
                        "buddy_id": "pincer",
                        "hat": "crown",
                        "accessory": "scarf"
                    },
                    {
                        "session_id": "pty-closed-gone",
                        "name": "closed-shell",
                        "folder": "Backend",
                        "buddy_id": "pixel"
                    }
                ],
                "habitat_buddy_id": "pincer",
                "habitat_hat": "crown",
                "habitat_accessory": "scarf"
            }
        })
        .as_object()
        .ok_or("cfg obj")?,
    )?;

    // Unified Settings (including Cmd+, shortcut) stays synced with restored config!
    assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
    assert_eq!(rt.shell().active_biome_id(), "sakura-shrine");
    assert!(rt.shell().reduce_motion());
    assert!(rt.display_audio_enabled());

    let setting_val = |key: &str| -> Option<Value> {
        rt.shell()
            .settings()
            .entries()
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.current_value.clone())
    };
    assert_eq!(setting_val("display.biome"), Some(json!("sakura-shrine")));
    assert_eq!(setting_val("display.reduce_motion"), Some(json!(true)));

    // Cmd+, opens Unified Settings modal.
    let res = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: ",".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }],
        extra: Map::new(),
    })?;
    assert!(res.settings_open, "Cmd+, must open Unified Settings");

    // Merge with authoritative ptyd.folder_list + ptyd.session_list containing ONLY pty-keep + one ungrouped session (pty-closed-gone is absent).
    rt.apply_live_ptyd_folders(
        json!({
            "folders": [
                { "folder_id": "Backend", "name": "Backend", "sort_order": 0 },
                { "folder_id": "Notes", "name": "Notes", "sort_order": 1 }
            ]
        })
        .as_object()
        .ok_or("folders obj")?,
    );
    let live_ptys = json!({
        "sessions": [
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "pty-keep",
                    "title": "api-server",
                    "folder_id": "Backend",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            },
            {
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "pty-fresh-ungrouped",
                    "title": "shell",
                    "host_id": "local",
                    "cwd": "/tmp"
                }
            }
        ]
    });
    assert!(rt.apply_live_ptyd_sessions(live_ptys.as_object().ok_or("pty obj")?));

    // Closed session never reopens; surviving session keeps custom name, folder, buddy/hat/accessory.
    let ids: Vec<&str> = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(ids, vec!["pty-keep", "pty-fresh-ungrouped"]);
    assert_eq!(rt.shell().left_rail().active_session_id(), "pty-keep");

    let kept = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "pty-keep")
        .ok_or("missing pty-keep")?;
    assert_eq!(kept.name, "api-server");
    assert_eq!(kept.folder_id(), Some("Backend"));
    assert_eq!(kept.buddy_id, "pincer");
    assert_eq!(kept.hat, BuddyHat::Crown);
    assert_eq!(kept.accessory, BuddyAccessory::Scarf);

    let ungrouped = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "pty-fresh-ungrouped")
        .ok_or("missing pty-fresh-ungrouped")?;
    assert_eq!(ungrouped.folder_id(), None);

    // User folders (including empty collapsed folder "Notes") are preserved; zero "LOCAL" folder!
    let folder_summary: Vec<(&str, bool)> = rt
        .shell()
        .left_rail()
        .folders()
        .iter()
        .map(|f| (f.name.as_str(), f.collapsed))
        .collect();
    assert_eq!(folder_summary, vec![("Backend", false), ("Notes", true)]);

    // Right panel + habitat restored.
    assert!(!rt.shell().right_panel().is_open);
    assert_eq!(rt.shell().right_panel().active_tab, RightPanelTab::Speak);
    assert_eq!(rt.shell().left_rail().habitat().helper_buddy_id(), "pincer");
    assert_eq!(rt.shell().left_rail().habitat().hat, BuddyHat::Crown);
    assert_eq!(
        rt.shell().left_rail().habitat().accessory,
        BuddyAccessory::Scarf
    );
    Ok(())
}

#[test]
fn ticket_118_e2e_hub_server_and_ptyd_persist_restore_and_close_pty() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    use owo_ctl::{
        ClientIdentity, ConfigSetEntry, CtlClient, HelloParams, PeerAuthPolicy, PeerRole,
        UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
        PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    };
    use owo_mux::px_icon::{BuddyAccessory, BuddyHat};
    use owo_mux::runtime_bridge::{run_owod_mux_loop, write_owod_global_config};
    use owo_mux::ChromeStyle;
    use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    let tmp = make_temp_dir("owo-118-e2e")?;
    common::stage_shipped_packs_in_owo_home(&tmp)?;
    let sock_path = tmp.join("owod.sock");

    // 1. Start real `owod` HubServer backed by SQLite `owo.db` and real `owo-ptyd` daemon.
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let ptyd_service = PtydService::open(PtydConfig::in_dir(&tmp.join("ptyd")))?;
    let mut ptyd_daemon = PtydDaemon::start(sock_path.clone(), ptyd_service)?;
    let ptyd_deadline = Instant::now() + Duration::from_secs(5);
    while !ptyd_daemon.is_connected() && Instant::now() < ptyd_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ptyd_daemon.is_connected(),
        "owo-ptyd must connect to HubServer"
    );

    // Helper: connect a real PeerRole::Client reader to inspect owod config & ptyd.session_list.
    let open_client =
        |instance: &str| -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
            let mut c = CtlClient::connect_with_policy(
                &sock_path,
                Duration::from_secs(3),
                &PeerAuthPolicy::default(),
            )?;
            let _ = c.handshake(&HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Client,
                client: ClientIdentity {
                    service_id: None,
                    version: "2.0.0".into(),
                    pid: std::process::id().max(1),
                    instance_id: instance.to_owned(),
                },
                capabilities: vec!["config.get".into(), "config.set".into()],
                features: vec![FEATURE_SCM_RIGHTS.into()],
                required_features: Vec::new(),
            })?;
            Ok(c)
        };

    // Sanity check direct PeerRole::Client config.set helper works against real HubServer.
    let _ = write_owod_global_config(
        &sock_path,
        "owo-118-probe",
        vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("graphite"),
            extra: Map::new(),
        }],
    )?;

    // 2. Boot MuxRuntime #1 + run_owod_mux_loop #1 against live HubServer + PtydDaemon.
    let target1 = MetalOffscreenTarget::new()?;
    let rt1 = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            target1,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop1 = Arc::new(AtomicBool::new(false));
    let loop1 = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&rt1);
        let stop = Arc::clone(&stop1);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    // Wait for initial live PTY session #1 to attach.
    let attach_deadline = Instant::now() + Duration::from_secs(6);
    let mut s1 = String::new();
    while Instant::now() < attach_deadline {
        if let Ok(guard) = rt1.lock() {
            if guard.shell().terminal().is_attached() && guard.live_pty_session_id().is_some() {
                s1 = guard.shell().left_rail().active_session_id().to_owned();
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!s1.is_empty(), "Mux #1 must attach initial live PTY");

    // 3. Create 2nd live session via Cmd+N and wait for ptyd to register 2 live sessions.
    let s2 = {
        let mut guard = rt1.lock().map_err(|_| "rt1 poisoned")?;
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 300 },
            ],
            extra: Map::new(),
        })?;
        guard.shell().left_rail().active_session_id().to_owned()
    };
    assert_ne!(s1, s2);

    let mut inspector = open_client("owo-118-inspector")?;
    let two_pty_deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_two_ptys = false;
    while Instant::now() < two_pty_deadline {
        let mut call_params = Map::new();
        call_params.insert("service_id".into(), json!("ptyd"));
        call_params.insert("action".into(), json!("session_list"));
        call_params.insert("arguments".into(), json!({}));
        if let Ok(res) = inspector.call("service.call", call_params) {
            let live_count = map_ptyd_sessions(&res, "mac").len();
            if live_count >= 2 {
                saw_two_ptys = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(saw_two_ptys, "ptyd must report 2 live sessions after Cmd+N");

    // 4. Customize display + workspace in Mux #1.
    {
        let mut guard = rt1.lock().map_err(|_| "rt1 poisoned")?;
        assert!(guard.shell_mut().select_biome_recorded("deep-ocean", 101));
        guard.shell_mut().set_reduce_motion(true, 103);
        guard.set_display_audio_enabled(true);

        // Put s1 into user folder "Backend", rename it via UI flow (routed to ptyd), and customize buddy/hat/accessory.
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            }],
            extra: Map::new(),
        })?;
        guard
            .shell_mut()
            .left_rail_mut()
            .set_inline_rename_draft("Backend");
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        })?;
        let backend_fid = guard
            .shell()
            .left_rail()
            .folders()
            .iter()
            .find(|f| f.name == "Backend")
            .map(|f| f.id.clone())
            .ok_or("missing Backend folder")?;
        let _ = guard.build_scene(1_440, 900, 1.0)?;
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("right".into()),
                    count: 1,
                    target_id: Some(format!("session_tile_{s1}")),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some(format!("ctx_menu_move_{backend_fid}")),
                    meta: false,
                },
            ],
            extra: Map::new(),
        })?;
        assert!(guard.shell_mut().left_rail_mut().start_rename_session(&s1));
        guard
            .shell_mut()
            .left_rail_mut()
            .set_inline_rename_draft("api-dev");
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        })?;
        assert!(guard.shell_mut().left_rail_mut().set_session_buddy(
            &s1,
            "pincer",
            BuddyHat::Crown,
            BuddyAccessory::Scarf
        ));
        guard.shell_mut().right_panel_mut().is_open = false;
        guard
            .shell_mut()
            .right_panel_mut()
            .set_tab(RightPanelTab::Speak);
    }

    // Wait for coalesced PeerRole::Client config.set to persist biome & workspace in owod!
    let persist_deadline = Instant::now() + Duration::from_secs(4);
    let mut persisted_ok = false;
    while Instant::now() < persist_deadline {
        if let Ok(cfg_res) = inspector.call("config.get", Map::new()) {
            if let Some(cfg) = cfg_res.get("config").and_then(Value::as_object) {
                if cfg.get("display.biome").and_then(Value::as_str) == Some("deep-ocean")
                    && cfg.get("display.reduce_motion").and_then(Value::as_bool) == Some(true)
                    && cfg.get("display.audio").and_then(Value::as_bool) == Some(true)
                    && cfg
                        .get("mux.workspace")
                        .and_then(Value::as_object)
                        .is_some()
                {
                    persisted_ok = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        persisted_ok,
        "run_owod_mux_loop must persist display.* and mux.workspace into owod global settings via PeerRole::Client"
    );

    // 5. Close session #2 via hold-to-delete and verify backing PTY is closed in owo-ptyd!
    {
        let mut guard = rt1.lock().map_err(|_| "rt1 poisoned")?;
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerHold {
                x: 0.0,
                y: 0.0,
                duration_ms: 1_650,
                button: Some("left".into()),
                target_id: Some(format!("session_close_{s2}")),
            }],
            extra: Map::new(),
        })?;
    }

    let close_deadline = Instant::now() + Duration::from_secs(4);
    let mut s2_closed_in_ptyd = false;
    while Instant::now() < close_deadline {
        let mut call_params = Map::new();
        call_params.insert("service_id".into(), json!("ptyd"));
        call_params.insert("action".into(), json!("session_list"));
        call_params.insert("arguments".into(), json!({}));
        if let Ok(res) = inspector.call("service.call", call_params) {
            let live = map_ptyd_sessions(&res, "mac");
            if live.len() == 1 && live.iter().all(|m| m.session_id != s2) {
                s2_closed_in_ptyd = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        s2_closed_in_ptyd,
        "closing second session in owo-mux must terminate backing PTY via ptyd.session_close"
    );

    // Shut down Mux #1 cleanly (flushing final workspace state).
    stop1.store(true, Ordering::Release);
    let loop1_res = loop1.join().map_err(|_| "loop1 panicked")?;
    assert!(loop1_res.is_ok(), "Mux #1 loop failed: {loop1_res:?}");

    // 6. Restart a brand new MuxRuntime #2 + run_owod_mux_loop #2 against the SAME HubServer + PtydDaemon.
    let target2 = MetalOffscreenTarget::new()?;
    let rt2 = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            target2,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop2 = Arc::new(AtomicBool::new(false));
    let loop2 = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&rt2);
        let stop = Arc::clone(&stop2);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    let restore_deadline = Instant::now() + Duration::from_secs(6);
    let mut restored_live = false;
    while Instant::now() < restore_deadline {
        if let Ok(guard) = rt2.lock() {
            if guard.shell().terminal().is_attached()
                && guard.shell().active_biome_id() == "deep-ocean"
                && guard
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == s1 && s.name == "api-dev")
            {
                restored_live = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        restored_live,
        "Mux #2 restart must restore persisted biome, workspace metadata, and live PTY"
    );

    {
        let guard = rt2.lock().map_err(|_| "rt2 poisoned")?;
        assert_eq!(guard.chrome_style(), ChromeStyle::Pixel);
        assert_eq!(guard.shell().active_biome_id(), "deep-ocean");
        assert!(guard.shell().reduce_motion());
        assert!(guard.display_audio_enabled());

        // Closed session s2 must NEVER return!
        assert_eq!(guard.shell().left_rail().sessions().len(), 1);
        let restored_s1 = &guard.shell().left_rail().sessions()[0];
        assert_eq!(restored_s1.id, s1);
        assert_eq!(restored_s1.name, "api-dev");
        assert!(
            restored_s1.folder_id().is_some_and(|fid| {
                guard
                    .shell()
                    .left_rail()
                    .folders()
                    .iter()
                    .any(|f| f.id == fid && f.name == "Backend")
            }),
            "restored session must belong to the Backend folder"
        );
        assert_eq!(restored_s1.buddy_id, "pincer");
        assert_eq!(restored_s1.hat, BuddyHat::Crown);
        assert_eq!(restored_s1.accessory, BuddyAccessory::Scarf);
        assert!(
            !guard
                .shell()
                .left_rail()
                .folders()
                .iter()
                .any(|f| f.name == "LOCAL"),
            "restart must never resurrect a default LOCAL folder"
        );
        assert!(!guard.shell().right_panel().is_open);
        assert_eq!(guard.shell().right_panel().active_tab, RightPanelTab::Speak);
    }

    stop2.store(true, Ordering::Release);
    let loop2_res = loop2.join().map_err(|_| "loop2 panicked")?;
    assert!(loop2_res.is_ok(), "Mux #2 loop failed: {loop2_res:?}");
    ptyd_daemon.stop();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_139_settings_sync_keeps_cli_probed_github_and_gemini_enabled() -> TestResult {
    assert_eq!(canonical_auth_provider_key("gh"), "github");
    assert_eq!(canonical_auth_provider_key("GitHub"), "github");
    assert_eq!(canonical_auth_provider_key("agy"), "agy");
    assert_eq!(canonical_auth_provider_key("GEMINI"), "gemini");
    assert_ne!(
        canonical_auth_provider_key("agy"),
        canonical_auth_provider_key("gemini")
    );
    assert_eq!(canonical_auth_provider_key("ts"), "tailscale");
    assert_eq!(canonical_auth_provider_key("tailscale"), "tailscale");

    let target = MetalOffscreenTarget::new()?;
    let mut rt =
        MuxRuntime::new_live(ManualClock::new(100), target, MockAudioBackend::new(), None)?;

    rt.apply_cli_auth_providers(sample_cli_auth_providers(true, true));

    // Default Settings `auth.enabled_providers` includes both "agy" and "gemini" separately.
    // Syncing from Settings must match canonical keys so CLI-probed "gemini" and "github" stay enabled!
    rt.shell_mut().sync_shell_from_settings();
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (3, 3));
    assert!(rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "gemini"));
    assert!(rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "github"));
    assert!(rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "tailscale"));

    // Restricting Settings to ["gh", "ts"] keeps github + tailscale enabled and disables gemini.
    rt.shell_mut()
        .settings_mut()
        .set_value("auth.enabled_providers", json!(["gh", "ts"]), 200)?;
    rt.shell_mut().sync_shell_from_settings();
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (2, 2));
    assert!(rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "github"));
    assert!(rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "tailscale"));
    assert!(!rt
        .shell()
        .top_bar()
        .enabled_auth_providers()
        .iter()
        .any(|p| p.id == "gemini"));

    // `map_auth_list_to_providers` matches canonical aliases (`gh`/`github`, `ts`/`tailscale`)
    // while keeping `agy` and `gemini` distinct.
    let now_ms = 1_700_000_000_000u64;
    let alias_list = json!({
        "enabled_providers": ["gh", "gemini", "ts"],
        "profiles": [
            { "provider": "github", "profile": "work", "status": "fresh", "tier": "tier1_instant", "is_active": true },
            { "provider": "gemini", "profile": "team", "status": "fresh", "tier": "tier2_handoff", "is_active": true },
            { "provider": "agy", "profile": "antigrav", "status": "fresh", "tier": "tier2_handoff", "is_active": true },
            { "provider": "tailscale", "profile": "corp", "status": "fresh", "tier": "tier1_instant", "is_active": true }
        ]
    });
    let mapped = map_auth_list_to_providers(alias_list.as_object().ok_or("obj")?, now_ms);
    assert_eq!(mapped.len(), 4);
    assert!(mapped
        .iter()
        .find(|p| p.id == "github")
        .is_some_and(|p| p.enabled));
    assert!(mapped
        .iter()
        .find(|p| p.id == "gemini")
        .is_some_and(|p| p.enabled));
    assert!(mapped
        .iter()
        .find(|p| p.id == "tailscale")
        .is_some_and(|p| p.enabled));
    assert!(
        mapped
            .iter()
            .find(|p| p.id == "agy")
            .is_some_and(|p| !p.enabled),
        "enabling gemini must not silently enable agy"
    );
    Ok(())
}

#[test]
fn ticket_139_simulate_expired_gated_out_of_live_workspace_but_active_in_demo() -> TestResult {
    let clock = ManualClock::new(1_000);
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
        None,
    )?;

    assert!(rt.shell().top_bar().live_mode);

    rt.apply_cli_auth_providers(sample_cli_auth_providers(true, false));
    rt.shell_mut().top_bar_mut().toggle_auth_popover();

    // Live workspace mode MUST omit SimulateExpired from focusable items, rendered text, and hit rects.
    assert!(!rt
        .shell()
        .top_bar()
        .auth_focusable_items()
        .contains(&AuthFocusItem::SimulateExpired));
    let (scene, hits) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let text = all_scene_text(&scene);
    assert!(
        !text.contains("Simulate Expired"),
        "live workspace Auth popover must not render Simulate Expired"
    );
    assert!(
        !hits.iter().any(|h| h.id == "auth_action_expire"),
        "live workspace Auth popover must not expose auth_action_expire hit target"
    );
    assert!(hits.iter().any(|h| h.id == "auth_action_relogin"));
    assert!(hits.iter().any(|h| h.id == "auth_action_configure"));

    // Injecting a synthetic click on `auth_action_expire` or calling `simulate_expired_active_provider`
    // in live mode must neither mutate provider status nor enqueue a Logout RPC.
    let _ = rt.shell_mut().take_auth_actions();
    let click_expire = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            target_id: Some("auth_action_expire".to_owned()),
            x: 0.0,
            y: 0.0,
            button: Some("left".to_owned()),
            count: 1,
            meta: false,
        }],
        surface: None,
        extra: Map::new(),
    };
    let expire_click_res = rt.shell_mut().inject_batch(&click_expire, &clock);
    assert!(
        expire_click_res.is_err(),
        "live workspace must reject auth_action_expire as an unknown target_id"
    );
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (3, 3));
    let actions = rt.shell_mut().take_auth_actions();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, AuthShellAction::Logout { .. })),
        "live workspace must not dispatch Logout via Simulate Expired"
    );
    assert!(!rt
        .shell_mut()
        .top_bar_mut()
        .simulate_expired_active_provider());
    assert_eq!(rt.shell().top_bar().fresh_auth_counts(), (3, 3));

    // Demo/fixture mode MUST keep Simulate Expired rendered, focusable, and functional.
    let mut demo = BoringShell::with_v16_demo_workspace();
    assert!(!demo.top_bar().live_mode);
    demo.top_bar_mut().toggle_auth_popover();
    assert!(demo.top_bar_mut().select_auth_provider("gh"));
    assert!(demo
        .top_bar()
        .auth_focusable_items()
        .contains(&AuthFocusItem::SimulateExpired));
    let (demo_scene, demo_hits) =
        demo.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_000)?;
    assert!(demo_scene
        .texts
        .iter()
        .any(|t| t.text == "Simulate Expired"));
    assert!(demo_hits.iter().any(|h| h.id == "auth_action_expire"));
    let _ = demo.inject_batch(&click_expire, &clock)?;
    let gh = demo
        .top_bar()
        .auth_providers
        .iter()
        .find(|p| p.id == "gh")
        .ok_or("missing demo gh")?;
    assert_eq!(gh.status, AuthProviderStatus::NeedsLogin);
    Ok(())
}

struct MockHelperRunner {
    available: Mutex<Vec<HelperAgentKind>>,
    gate_rx: Mutex<Option<mpsc::Receiver<Result<String, String>>>>,
    seen_requests: Mutex<Vec<HelperAgentRequest>>,
    started_tx: Mutex<Option<mpsc::Sender<u64>>>,
}

impl MockHelperRunner {
    fn new(
        available: Vec<HelperAgentKind>,
        gate_rx: mpsc::Receiver<Result<String, String>>,
        started_tx: mpsc::Sender<u64>,
    ) -> Self {
        Self {
            available: Mutex::new(available),
            gate_rx: Mutex::new(Some(gate_rx)),
            seen_requests: Mutex::new(Vec::new()),
            started_tx: Mutex::new(Some(started_tx)),
        }
    }

    fn seen_requests(&self) -> Vec<HelperAgentRequest> {
        self.seen_requests
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl HelperAgentRunner for MockHelperRunner {
    fn resolve_agent(&self, preference: HelperAgentPreference) -> Option<HelperAgentKind> {
        let avail = self.available.lock().ok()?;
        match preference {
            HelperAgentPreference::Off => None,
            HelperAgentPreference::Force(kind) => avail.contains(&kind).then_some(kind),
            HelperAgentPreference::Auto => [
                HelperAgentKind::Agy,
                HelperAgentKind::Claude,
                HelperAgentKind::Codex,
            ]
            .into_iter()
            .find(|k| avail.contains(k)),
        }
    }

    fn run(
        &self,
        req: &HelperAgentRequest,
        preference: HelperAgentPreference,
        _timeout: Duration,
    ) -> Result<(HelperAgentKind, String), String> {
        if let Ok(mut seen) = self.seen_requests.lock() {
            seen.push(req.clone());
        }
        if let Ok(guard) = self.started_tx.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(req.request_id);
            }
        }
        let Some(kind) = self.resolve_agent(preference) else {
            return Err(
                "No local agent CLI found (install agy, claude, or codex, or configure helper.agent)"
                    .to_owned(),
            );
        };
        let reply = {
            let guard = self
                .gate_rx
                .lock()
                .map_err(|_| "mock gate lock poisoned".to_owned())?;
            if let Some(ref rx) = *guard {
                rx.recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "mock gate timed out".to_owned())?
            } else {
                Err("mock gate closed".to_owned())
            }
        };
        reply.map(|text| (kind, text))
    }
}

fn poll_until_helper_reply<T, C, B>(rt: &mut MuxRuntime<T, C, B>) -> bool
where
    T: owo_mux::render_target::MuxRenderTarget,
    C: owo_ctl::Clock,
    B: owo_mux::audio_queue::AudioOutputBackend,
{
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if rt.poll_live_data() && !rt.shell().is_helper_thinking() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn ticket_189_helper_agent_argv_and_prompt_context_are_exact() {
    let req = HelperAgentRequest {
        request_id: 7,
        prompt: "why is build failing?".to_owned(),
        cwd: PathBuf::from("workspace/demo"),
        workspace_summary: "mode=fun biome=space sessions=1 (main) cwd=workspace/demo".to_owned(),
    };
    let formatted = format_helper_agent_prompt(&req);
    assert!(formatted.contains("mode=fun biome=space"));
    assert!(formatted.contains("owo config set"));
    assert!(formatted.contains("why is build failing?"));
    assert!(!formatted.starts_with('-'));

    let (prog, args) = build_helper_agent_argv(
        HelperAgentKind::Agy,
        &formatted,
        None,
        DEFAULT_HELPER_AGENT_TIMEOUT,
    );
    assert_eq!(prog, "agy");
    assert_eq!(
        args,
        vec![
            "--output-format",
            "text",
            "--effort",
            "low",
            "--print-timeout",
            "90s",
            "--print",
            formatted.as_str(),
        ]
    );

    let (prog_conv, args_conv) = build_helper_agent_argv(
        HelperAgentKind::Agy,
        &formatted,
        Some("conv-42"),
        Duration::from_secs(45),
    );
    assert_eq!(prog_conv, "agy");
    assert_eq!(
        args_conv,
        vec![
            "--output-format",
            "text",
            "--effort",
            "low",
            "--print-timeout",
            "45s",
            "--conversation",
            "conv-42",
            "--print",
            formatted.as_str(),
        ]
    );

    let (claude_prog, claude_args) = build_helper_agent_argv(
        HelperAgentKind::Claude,
        &formatted,
        None,
        DEFAULT_HELPER_AGENT_TIMEOUT,
    );
    assert_eq!(claude_prog, "claude");
    assert_eq!(
        claude_args,
        vec!["--output-format", "text", "-p", formatted.as_str()]
    );

    let (codex_prog, codex_args) = build_helper_agent_argv(
        HelperAgentKind::Codex,
        &formatted,
        None,
        DEFAULT_HELPER_AGENT_TIMEOUT,
    );
    assert_eq!(codex_prog, "codex");
    assert_eq!(codex_args, vec!["exec", formatted.as_str()]);
}

#[test]
fn ticket_189_helper_real_agent_runner_e2e_thinking_async_reply_and_badge() -> TestResult {
    let dir = make_temp_dir("ticket189_e2e")?;
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(10_000),
        target,
        MockAudioBackend::new(),
        Some(dir.clone()),
    )?;
    let _ = rt.apply_config_map(
        json!({ "helper.agent": "auto" })
            .as_object()
            .ok_or("cfg obj")?,
    )?;

    let (gate_tx, gate_rx) = mpsc::channel();
    let (started_tx, started_rx) = mpsc::channel();
    let mock = Arc::new(MockHelperRunner::new(
        vec![
            HelperAgentKind::Agy,
            HelperAgentKind::Claude,
            HelperAgentKind::Codex,
        ],
        gate_rx,
        started_tx,
    ));
    rt.set_helper_agent_runner(mock.clone());

    // 1. Open Master OwO Helper via Cmd+K x2 and verify `BRAIN: AGY` header badge.
    let open_res = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "k".into(),
            modifiers: vec!["cmd".into()],
            count: 2,
        }],
        extra: Map::new(),
    })?;
    assert!(open_res.helper_modal_open);

    let (scene_open, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let brain_text = scene_open
        .texts
        .iter()
        .find(|t| t.id == "helper_brain_txt")
        .map(|t| t.text.as_str());
    assert_eq!(brain_text, Some("BRAIN: AGY"));

    // 2. Local slash `/status` stays zero-latency and does NOT invoke the agent runner.
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "/status".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    assert!(!rt.shell().is_helper_thinking());
    assert!(mock.seen_requests().is_empty());

    // 3. Natural-language prompt queues async request, enters thinking state without blocking UI.
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "why is my build failing?".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    assert!(rt.shell().is_helper_thinking());
    // Under #321 single bubble author, Mux does not synthesize local "thinking..." bubble text.
    assert!(rt.shell().helper_bubble_text().is_empty());
    assert!(rt.shell_mut().tick_animations(10_016));

    // Confirm background worker received the request with workspace context.
    let started_id = started_rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(started_id, 1);

    let (thinking_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let bubble_text = thinking_scene
        .texts
        .iter()
        .find(|t| t.id == "helper_hallway_bubble_txt")
        .map(|t| t.text.as_str());
    assert_eq!(bubble_text, None);
    assert!(rt
        .shell()
        .helper_lines()
        .iter()
        .any(|l| l.text.contains("thinking...")));

    // 4. Release mock reply -> non-blocking poll appends wrapped lines and returns buddy to idle.
    gate_tx.send(Ok(
        "Build failed in owo-mux.\nRun `cargo test -p owo-mux` and inspect the clippy warning on the helper state machine to resolve it cleanly.".to_owned(),
    ))?;
    assert!(
        poll_until_helper_reply(&mut rt),
        "poll_live_data must deliver async Helper agent reply"
    );
    assert!(!rt.shell().is_helper_thinking());
    assert_ne!(rt.shell().helper_bubble_text(), "thinking...");
    assert!(
        !rt.shell()
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("[...] thinking...")),
        "thinking placeholder must be cleared once reply arrives"
    );
    let transcript = rt
        .shell()
        .helper_lines()
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(transcript.contains("Build failed in owo-mux."));
    assert!(transcript.contains("cargo test -p owo-mux"));
    assert!(
        rt.shell()
            .helper_lines()
            .iter()
            .filter(|l| l.kind == HelperLogKind::Ok)
            .all(|l| l.text.chars().count() <= 160),
        "wrapped reply lines must remain bounded in width"
    );

    let seen = mock.seen_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].prompt, "why is my build failing?");
    assert_eq!(seen[0].cwd, dir);
    assert!(seen[0].workspace_summary.contains("mode=minimal"));
    assert!(seen[0].workspace_summary.contains("theme=minimal"));
    assert!(seen[0].workspace_summary.contains("sessions="));

    // 5. `helper.agent` config switches badge to CLAUDE, CODEX, and CODE · 0 MB when off.
    for (cfg_val, expected_badge) in [
        ("claude", "BRAIN: CLAUDE"),
        ("codex", "BRAIN: CODEX"),
        ("off", "BRAIN: CODE · 0 MB"),
    ] {
        let _ = rt.apply_config_map(
            json!({ "helper.agent": cfg_val })
                .as_object()
                .ok_or("cfg obj")?,
        )?;
        let (sc, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let badge = sc
            .texts
            .iter()
            .find(|t| t.id == "helper_brain_txt")
            .map(|t| t.text.as_str());
        assert_eq!(badge, Some(expected_badge));
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_189_helper_agent_error_timeout_and_offline_fail_closed() -> TestResult {
    let dir = make_temp_dir("ticket189_err")?;
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(20_000),
        target,
        MockAudioBackend::new(),
        Some(dir.clone()),
    )?;

    // 1. Offline / no CLI installed: badge is `BRAIN: CODE · 0 MB` and prompt fails closed cleanly.
    let (_gate_tx_off, gate_rx_off) = mpsc::channel();
    let (started_tx_off, started_rx_off) = mpsc::channel();
    let offline_mock = Arc::new(MockHelperRunner::new(
        Vec::new(),
        gate_rx_off,
        started_tx_off,
    ));
    rt.set_helper_agent_runner(offline_mock);

    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            },
            InjectEvent::Text {
                text: "summarize workspace".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    let (sc_off, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert_eq!(
        sc_off
            .texts
            .iter()
            .find(|t| t.id == "helper_brain_txt")
            .map(|t| t.text.as_str()),
        Some("BRAIN: CODE · 0 MB")
    );
    let _ = started_rx_off.recv_timeout(Duration::from_secs(2))?;
    assert!(poll_until_helper_reply(&mut rt));
    assert!(!rt.shell().is_helper_thinking());
    assert!(
        rt.shell()
            .helper_lines()
            .iter()
            .any(|l| l.kind == HelperLogKind::Err && l.text.contains("No local agent CLI")),
        "offline Helper must show crisp [ERR] line"
    );

    // 2. Subprocess timeout/error returns crisp [ERR] line and restores idle state.
    let (gate_tx_err, gate_rx_err) = mpsc::channel();
    let (started_tx_err, started_rx_err) = mpsc::channel();
    let timeout_mock = Arc::new(MockHelperRunner::new(
        vec![HelperAgentKind::Agy],
        gate_rx_err,
        started_tx_err,
    ));
    rt.set_helper_agent_runner(timeout_mock);

    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "check flaky daemon".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    let _ = started_rx_err.recv_timeout(Duration::from_secs(2))?;
    gate_tx_err.send(Err("agy timed out after 90s".to_owned()))?;
    assert!(poll_until_helper_reply(&mut rt));
    assert!(!rt.shell().is_helper_thinking());
    assert!(
        rt.shell()
            .helper_lines()
            .iter()
            .any(|l| l.kind == HelperLogKind::Err && l.text.contains("timed out after 90s")),
        "timeout must render crisp [ERR] line"
    );

    // 3. `/clear` while a prompt is in-flight cancels thinking state and drops stale replies.
    let (gate_tx_clr, gate_rx_clr) = mpsc::channel();
    let (started_tx_clr, started_rx_clr) = mpsc::channel();
    let clear_mock = Arc::new(MockHelperRunner::new(
        vec![HelperAgentKind::Agy],
        gate_rx_clr,
        started_tx_clr,
    ));
    rt.set_helper_agent_runner(clear_mock);
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "slow query before clear".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    let _ = started_rx_clr.recv_timeout(Duration::from_secs(2))?;
    assert!(rt.shell().is_helper_thinking());
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "/clear".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    assert!(!rt.shell().is_helper_thinking());
    gate_tx_clr.send(Ok("stale reply that must be ignored".to_owned()))?;
    std::thread::sleep(Duration::from_millis(30));
    let _ = rt.poll_live_data();
    assert!(
        !rt.shell()
            .helper_lines()
            .iter()
            .any(|l| l.text.contains("stale reply")),
        "/clear must suppress stale in-flight Helper replies"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ticket_192_agent_profile_parser_parity_between_ptyd_and_mux() {
    let ctx_cases: &[(&str, &str, Option<u8>)] = &[
        ("agy", "42% ctx", Some(42)),
        ("agy", "ctx: 42%", Some(42)),
        ("agy", "ctx 42%", Some(42)),
        ("agy", "gemini-2.5-pro (92% context left)", Some(8)),
        ("agy", "45k/1M tokens", Some(5)),
        ("claude", "Context: 42%", Some(42)),
        ("claude", "Context left until auto-compact: 18%", Some(82)),
        ("claude", "84.5k / 200k tokens", Some(42)),
        ("codex", "42% context", Some(42)),
        ("codex", "73% context left", Some(27)),
        ("codex", "120,000/200,000 tokens", Some(60)),
        ("kimi", "42% of context", Some(42)),
        ("kimi", "context: 42% remaining", Some(58)),
        ("grok", "context window: 42%", Some(42)),
        ("grok", "ctx 120k/200k", Some(60)),
        ("generic_shell", "\x1b[36mctx:\x1b[0m 67%", None),
        ("generic_shell", "CPU 45% RAM 60% SSD 55%", None),
        ("agy", "battery 42% left", None),
        ("agy", "42% left", None),
        ("grok", "120k/200k", None),
        ("codex", "120k/0k tokens", None),
    ];

    for &(profile_id, sample, expected) in ctx_cases {
        let ptyd_profile = owo_ptyd::profile_by_id(profile_id);
        assert!(ptyd_profile.is_some());
        if let Some(p) = ptyd_profile {
            assert_eq!(p.parse_ctx_pct(sample), expected);
        }
        assert_eq!(
            owo_ptyd::parse_ctx_pct_for_profile(profile_id, sample),
            expected
        );
        assert_eq!(parse_ctx_pct_for_profile(profile_id, sample), expected);
    }

    let busy_cases: &[(
        &str,
        &[&str],
        owo_ptyd::AgentActivitySignal,
        AgentActivitySignal,
    )] = &[
        (
            "agy",
            &["⠋ Thinking... (8s · esc to interrupt)", "> ", "42% ctx"],
            owo_ptyd::AgentActivitySignal::Busy,
            AgentActivitySignal::Busy,
        ),
        (
            "claude",
            &["Working...", "Esc to cancel"],
            owo_ptyd::AgentActivitySignal::Busy,
            AgentActivitySignal::Busy,
        ),
        (
            "agy",
            &["Done editing.", "────────", "> ", "42% ctx · agy"],
            owo_ptyd::AgentActivitySignal::IdlePrompt,
            AgentActivitySignal::IdlePrompt,
        ),
        (
            "generic_shell",
            &["cargo test", "test result: ok.", "user@mbp ~/repo $ "],
            owo_ptyd::AgentActivitySignal::IdlePrompt,
            AgentActivitySignal::IdlePrompt,
        ),
        (
            "generic_shell",
            &["cargo test", "running 42 tests"],
            owo_ptyd::AgentActivitySignal::Neutral,
            AgentActivitySignal::Neutral,
        ),
    ];

    for &(profile_id, lines, expected_ptyd, expected_mux) in busy_cases {
        assert_eq!(
            owo_ptyd::detect_busy_state_for_profile(profile_id, lines),
            expected_ptyd
        );
        assert_eq!(
            detect_busy_state_for_profile(profile_id, lines),
            expected_mux
        );
    }
}

#[test]
fn ticket_192_anti_flicker_hysteresis_and_live_ctx_telemetry_strip_and_monitor() -> TestResult {
    let clock = ManualClock::new(10_000);
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(clock.clone(), target, MockAudioBackend::new(), None)?;

    let s1 = rt.shell().left_rail().active_session_id().to_owned();
    let _ = rt.shell_mut().set_session_agent_profile(&s1, "agy");
    let s2 = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "plain-shell",
        "mbp",
        "plain-ws",
    );
    assert!(rt.shell_mut().left_rail_mut().select_session(&s1));

    let (client_1, mut peer_1) = UnixStream::pair()?;
    let (client_2, mut peer_2) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&s1, "pty-agy-1".into(), client_1)?;
    rt.attach_live_pty_for_session(&s2, "pty-shell-2".into(), client_2)?;

    let status_of = |rt: &MuxRuntime<_, _, _>, id: &str| {
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.status)
    };

    // 1. Before any real context output: Pillar 6 omits CTX from bottom strip & System Monitor.
    assert_eq!(rt.shell().telemetry().ctx_pct, None);
    let _ = rt.shell_mut().monitor_wire_mut().on_cmd_m(false);
    let (init_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(!init_scene
        .texts
        .iter()
        .any(|t| t.id == "telemetry_label_ctx"));
    assert!(!init_scene.quads.iter().any(|q| q.id == "monitor_pace_sec"));
    assert!(!init_scene
        .texts
        .iter()
        .any(|t| t.id.starts_with("monitor_pace")));
    rt.shell_mut().monitor_wire_mut().close();

    // 2. Neutral agy output + 5s..8s silent pause MUST NOT flicker to Idle (12s sustained window).
    peer_1.write_all(b"Inspecting workspace files...\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &s1), Some(SessionStatus::Running));

    clock.advance_ms(5_000);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &s1),
        Some(SessionStatus::Running),
        "5s pause during active turn must stay working"
    );

    clock.advance_ms(3_000); // 8s total
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &s1),
        Some(SessionStatus::Running),
        "8s pause during active turn must stay working"
    );

    // 3. Active spinner + live ANSI ctx_pct keeps status Running EVEN past 12s quiet pause!
    peer_1.write_all(
        b"\x1b[2J\x1b[H\xe2\xa0\x8b Thinking... (esc to interrupt)\r\n\x1b[36mctx:\x1b[0m 42%\r\n",
    )?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(42));
    assert_eq!(status_of(&rt, &s1), Some(SessionStatus::Running));

    clock.advance_ms(20_000);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &s1),
        Some(SessionStatus::Running),
        "active spinner / Thinking indicator must keep working even past 12s silence"
    );

    // 4. Token-ratio update (`120k/200k tokens` -> 60%) + idle prompt settles cleanly after 1_500ms
    //    (not before!), and retains latest observed ctx_pct across non-context lines.
    peer_1
        .write_all(b"\x1b[2J\x1b[HAll edits applied.\r\n> \r\n120k/200k tokens \xc2\xb7 agy\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(60));
    assert_eq!(status_of(&rt, &s1), Some(SessionStatus::Running));

    clock.advance_ms(1_000);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &s1),
        Some(SessionStatus::Running),
        "IdlePrompt must not flicker before 1_500ms settle window"
    );

    clock.advance_ms(500); // 1_500ms total quiet at idle prompt
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        status_of(&rt, &s1),
        Some(SessionStatus::Idle),
        "IdlePrompt must transition cleanly to Idle after 1_500ms settle window"
    );

    // Subsequent non-context output retains latest real ctx_pct (60%) without clobbering.
    peer_1.write_all(b"\x1b[2J\x1b[Hrunning build...\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(60));
    assert_eq!(status_of(&rt, &s1), Some(SessionStatus::Running));

    // 5. Render verification: bottom telemetry strip & System Monitor both show CTX 60%.
    let _ = rt.shell_mut().monitor_wire_mut().on_cmd_m(false);
    let (live_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        live_scene
            .texts
            .iter()
            .any(|t| t.id == "telemetry_label_ctx" && t.text == "CTX"),
        "bottom telemetry strip must render CTX label when live ctx_pct is observed"
    );
    assert!(
        live_scene
            .texts
            .iter()
            .any(|t| t.id == "telemetry_value_ctx" && t.text == "60%"),
        "bottom telemetry strip must render parsed CTX 60%"
    );
    assert!(
        live_scene
            .texts
            .iter()
            .any(|t| t.id == "monitor_pace_lbl_0" && t.text == "CTX"),
        "System Monitor must render CTX label when live ctx_pct is observed"
    );
    assert!(
        live_scene
            .texts
            .iter()
            .any(|t| t.id == "monitor_pace_pct_0" && t.text == "60%"),
        "System Monitor must render parsed CTX 60%"
    );
    rt.shell_mut().monitor_wire_mut().close();

    // 6. Switching to plain shell session s2 (no context telemetry) omits CTX cleanly (Pillar 6).
    peer_2.write_all(b"hello shell\r\n")?;
    let _ = rt.poll_active_terminal()?;
    let click_s2 = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("session_tile_{s2}")),
            meta: false,
        }],
        surface: Some("mux".into()),
        extra: Map::new(),
    };
    let _ = rt.inject(&click_s2)?;
    assert_eq!(rt.shell().telemetry().ctx_pct, None);
    let _ = rt.shell_mut().monitor_wire_mut().on_cmd_m(false);
    let (shell_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        !shell_scene
            .texts
            .iter()
            .any(|t| t.id == "telemetry_label_ctx"),
        "plain shell session without context telemetry must omit CTX from bottom strip"
    );
    assert!(
        !shell_scene.quads.iter().any(|q| q.id == "monitor_pace_sec")
            && !shell_scene
                .texts
                .iter()
                .any(|t| t.id.starts_with("monitor_pace")),
        "System Monitor must omit monitor_pace_sec completely on plain shell session"
    );
    rt.shell_mut().monitor_wire_mut().close();

    // Switching back to s1 restores its retained live ctx_pct (60%) cleanly.
    let click_s1 = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("session_tile_{s1}")),
            meta: false,
        }],
        surface: Some("mux".into()),
        extra: Map::new(),
    };
    let _ = rt.inject(&click_s1)?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(60));
    let _ = rt.inject(&click_s2)?;
    assert_eq!(rt.shell().telemetry().ctx_pct, None);

    // 7. Configurable timeout seam transitions neutral output cleanly at configured duration.
    rt.set_pty_idle_timeout_ms(2_500);
    rt.set_pty_prompt_settle_ms(400);
    assert_eq!(rt.pty_idle_timeout_ms(), 2_500);
    assert_eq!(rt.pty_prompt_settle_ms(), 400);
    peer_2.write_all(b"still compiling...\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &s2), Some(SessionStatus::Running));
    clock.advance_ms(2_499);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &s2), Some(SessionStatus::Running));
    clock.advance_ms(1);
    let _ = rt.poll_active_terminal()?;
    assert_eq!(status_of(&rt, &s2), Some(SessionStatus::Idle));

    Ok(())
}

#[test]
fn ticket_197_fun_startup_seeds_missing_display_config_and_broadcasts_changed() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use owo_ctl::{
        read_frame, ClientIdentity, ConfigSetEntry, CtlClient, Envelope, EventSubscribeParams,
        HelloParams, PeerAuthPolicy, PeerRole, UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
        MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    };
    use owo_mux::palette::DEFAULT_BIOME;
    use owo_mux::runtime_bridge::{run_owod_mux_loop, write_owod_global_config};
    use owo_mux::ChromeStyle;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    let tmp = make_temp_dir("owo-197-seed")?;
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;

    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let open_client =
        |instance: &str| -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
            let mut c = CtlClient::connect_with_policy(
                &sock_path,
                Duration::from_secs(3),
                &PeerAuthPolicy::default(),
            )?;
            let _ = c.handshake(&HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Client,
                client: ClientIdentity {
                    service_id: None,
                    version: "2.0.0".into(),
                    pid: std::process::id().max(1),
                    instance_id: instance.to_owned(),
                },
                capabilities: vec!["config.get".into(), "config.set".into(), "events".into()],
                features: vec![FEATURE_SCM_RIGHTS.into()],
                required_features: Vec::new(),
            })?;
            Ok(c)
        };

    // Companion subscriber (e.g. OwO Speak) listening for `config.changed` before mux boots.
    let mut companion = open_client("owo-speak-197-listener")?;
    let sub_params = EventSubscribeParams {
        topics: vec!["config.changed".to_owned()],
        hub_epoch: None,
        since_seq: None,
        extra: Map::new(),
    };
    let sub_map = match serde_json::to_value(&sub_params)? {
        Value::Object(m) => m,
        _ => return Err("serialize events.subscribe params failed".into()),
    };
    let _ = companion.call("events.subscribe", sub_map)?;
    let mut companion_stream = companion.into_inner();
    companion_stream.set_read_timeout(Some(Duration::from_millis(250)))?;

    let mut inspector = open_client("owo-197-inspector")?;
    let initial_cfg_res = inspector.call("config.get", Map::new())?;
    let initial_cfg = initial_cfg_res
        .get("config")
        .and_then(Value::as_object)
        .ok_or("missing config object")?;
    assert!(
        initial_cfg.is_empty(),
        "fresh owod config_kv must start empty"
    );

    // 1. Boot Mux #1 with `--biome ancient-temple` against an empty owod config_kv.
    common::stage_shipped_packs_in_owo_home(&tmp)?;
    let mut rt1_raw = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let mut pixel_cfg = Map::new();
    pixel_cfg.insert(
        "display.biome".into(),
        Value::String("ancient-temple".into()),
    );
    let _ = rt1_raw.apply_config_map(&pixel_cfg)?;
    assert_eq!(rt1_raw.chrome_style(), ChromeStyle::Pixel);

    let rt1 = Arc::new(Mutex::new(rt1_raw));
    let stop1 = Arc::new(AtomicBool::new(false));
    let loop1 = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&rt1);
        let stop = Arc::clone(&stop1);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    let seed_deadline = Instant::now() + Duration::from_secs(3);
    let mut seeded = false;
    while Instant::now() < seed_deadline {
        if let Ok(cfg_res) = inspector.call("config.get", Map::new()) {
            if let Some(cfg) = cfg_res.get("config").and_then(Value::as_object) {
                if cfg.get("display.biome").and_then(Value::as_str) == Some("ancient-temple") {
                    seeded = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        seeded,
        "owo-mux --biome ancient-temple startup against empty owod config_kv must seed display.biome"
    );

    // Companion app must receive `config.changed` broadcast immediately on startup.
    let mut saw_config_changed = false;
    let notify_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < notify_deadline {
        match read_frame(&mut companion_stream, MAX_FRAME_BYTES) {
            Ok(Envelope::Notify { method, params, .. })
                if matches!(method.as_str(), "event.emit" | "events.emit")
                    && params.get("topic").and_then(Value::as_str) == Some("config.changed") =>
            {
                saw_config_changed = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        saw_config_changed,
        "companion subscriber must receive config.changed after mux seeds display.biome"
    );

    stop1.store(true, Ordering::Release);
    let loop1_res = loop1.join().map_err(|_| "loop1 panicked")?;
    assert!(loop1_res.is_ok(), "Mux #1 loop failed: {loop1_res:?}");

    // 2. Explicit `--biome sakura-shrine` overrides stored `display.biome = "slate-dark"`.
    let persisted_biome = "sakura-shrine";
    let _ = write_owod_global_config(
        &sock_path,
        "owo-197-setup",
        vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!(DEFAULT_BIOME),
            extra: Map::new(),
        }],
    )?;

    let mut rt2_raw = MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?
    .with_owo_home(tmp.clone());
    let mut sakura_cfg = Map::new();
    sakura_cfg.insert(
        "display.biome".into(),
        Value::String(persisted_biome.into()),
    );
    let _ = rt2_raw.apply_config_map(&sakura_cfg)?;
    let rt2 = Arc::new(Mutex::new(rt2_raw));
    let stop2 = Arc::new(AtomicBool::new(false));
    let loop2 = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&rt2);
        let stop = Arc::clone(&stop2);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    let override_deadline = Instant::now() + Duration::from_secs(3);
    let mut override_persisted = false;
    while Instant::now() < override_deadline {
        if let Ok(cfg_res) = inspector.call("config.get", Map::new()) {
            if let Some(cfg) = cfg_res.get("config").and_then(Value::as_object) {
                if cfg.get("display.biome").and_then(Value::as_str) == Some(persisted_biome) {
                    override_persisted = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        override_persisted,
        "explicit --biome startup must override stored slate-dark display.biome"
    );
    {
        let guard = rt2.lock().map_err(|_| "rt2 poisoned")?;
        assert_eq!(guard.chrome_style(), ChromeStyle::Pixel);
        assert_eq!(guard.shell().active_biome_id(), persisted_biome);
    }

    stop2.store(true, Ordering::Release);
    let loop2_res = loop2.join().map_err(|_| "loop2 panicked")?;
    assert!(loop2_res.is_ok(), "Mux #2 loop failed: {loop2_res:?}");

    // 3. Normal restart without `--biome` restores persisted pixel biome with zero redundant writes (#118).
    let rev_before_restart = inspector
        .call("config.get", Map::new())?
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev")?;

    let rt3 = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop3 = Arc::new(AtomicBool::new(false));
    let loop3 = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&rt3);
        let stop = Arc::clone(&stop3);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    let restore_deadline = Instant::now() + Duration::from_secs(3);
    let mut restored = false;
    while Instant::now() < restore_deadline {
        if let Ok(guard) = rt3.lock() {
            if guard.chrome_style() == ChromeStyle::Pixel
                && guard.shell().active_biome_id() == persisted_biome
            {
                restored = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        restored,
        "normal restart without --biome must restore persisted pixel biome"
    );
    // Allow > CONFIG_WRITE_DEBOUNCE (120ms) to prove zero redundant config.set writes occur.
    thread::sleep(Duration::from_millis(200));
    let rev_after_restart = inspector
        .call("config.get", Map::new())?
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev after restart")?;
    assert_eq!(
        rev_before_restart, rev_after_restart,
        "normal restart with matching display.* config must not emit redundant config.set writes"
    );

    stop3.store(true, Ordering::Release);
    let loop3_res = loop3.join().map_err(|_| "loop3 panicked")?;
    assert!(loop3_res.is_ok(), "Mux #3 loop failed: {loop3_res:?}");

    drop(companion_stream);
    drop(inspector);
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn issue_150_ptyd_overview_delta_syncs_left_rail_and_terminal_link_state_without_optimistic_override(
) -> TestResult {
    // 1. map_ptyd_sessions preserves full SessionLinkState (connected/reconnecting/degraded/disconnected/offline/local).
    let list_json = json!({
        "sessions": [
            { "live": true, "link_state": "connected", "session": { "session_id": "s-conn", "title": "c", "host_id": "mini" } },
            { "live": true, "link_state": "reconnecting", "session": { "session_id": "s-reconn", "title": "r", "host_id": "mini" } },
            { "live": true, "link_state": "degraded", "session": { "session_id": "s-deg", "title": "g", "host_id": "mini" } },
            { "live": true, "link_state": "disconnected", "session": { "session_id": "s-disc", "title": "d", "host_id": "mini" } },
            { "live": true, "link_state": "offline", "session": { "session_id": "s-off", "title": "o", "host_id": "mini" } },
            { "live": true, "link_state": "local", "session": { "session_id": "s-loc", "title": "l", "host_id": "local" } }
        ]
    });
    let mapped = map_ptyd_sessions(list_json.as_object().ok_or("list obj")?, "mbp");
    assert_eq!(mapped.len(), 6);
    assert_eq!(mapped[0].link_state, SessionLinkState::Connected);
    assert_eq!(mapped[1].link_state, SessionLinkState::Reconnecting);
    assert_eq!(mapped[2].link_state, SessionLinkState::Reconnecting);
    assert_eq!(mapped[3].link_state, SessionLinkState::Disconnected);
    assert!(mapped[3].disconnected);
    assert_eq!(mapped[4].link_state, SessionLinkState::Disconnected);
    assert!(mapped[4].disconnected);
    assert_eq!(mapped[5].link_state, SessionLinkState::Connected);

    // 2. apply_state_delta(Some("ptyd"), "overview", false, ...) updates both left_rail and terminal across all link states.
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    let remote_sid = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "remote-shell",
        "mini",
        "api",
    );
    let _ = rt.shell_mut().inject_batch(
        &InjectBatchParams {
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{remote_sid}")),
                meta: false,
            }],
            surface: None,
            extra: Map::new(),
        },
        &clock,
    )?;

    let (client_stream, _peer_stream) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&remote_sid, remote_sid.clone(), client_stream)?;

    let link_of = |rt: &MuxRuntime<_, _, _>, id: &str| {
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.link_state)
    };

    for (wire_state, expected) in [
        ("reconnecting", SessionLinkState::Reconnecting),
        ("degraded", SessionLinkState::Reconnecting),
        ("disconnected", SessionLinkState::Disconnected),
        ("offline", SessionLinkState::Disconnected),
        ("connected", SessionLinkState::Connected),
    ] {
        let overview = json!({
            "service_id": "ptyd",
            "sessions": [{
                "id": remote_sid,
                "title": "remote-shell",
                "host_id": "mini",
                "live": true,
                "link_state": wire_state,
            }],
            "boxes": [{
                "host_id": "mini",
                "transport": "ssh",
                "link_state": wire_state,
                "in_wake_grace": false,
            }]
        });
        rt.apply_state_delta(Some("ptyd"), "overview", false, overview.as_object());
        // Building a scene runs sync_live_session_statuses — must NEVER clobber ptyd link_state.
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(
            link_of(&rt, &remote_sid),
            Some(expected),
            "left_rail link_state mismatch for wire state '{wire_state}'"
        );
        assert_eq!(
            rt.shell().terminal().link_state(),
            expected,
            "terminal link_state mismatch for wire state '{wire_state}'"
        );
    }

    // 3. Clicking `session_reconnect_<id>` and `terminal_reconnect` stays Reconnecting (no optimistic Connected).
    let disc_overview = json!({
        "service_id": "ptyd",
        "sessions": [{ "id": remote_sid, "host_id": "mini", "live": true, "link_state": "disconnected" }],
        "boxes": [{ "host_id": "mini", "transport": "ssh", "link_state": "disconnected", "in_wake_grace": false }]
    });
    rt.apply_state_delta(Some("ptyd"), "overview", false, disc_overview.as_object());
    assert_eq!(
        link_of(&rt, &remote_sid),
        Some(SessionLinkState::Disconnected)
    );
    let _ = rt.shell_mut().take_pty_actions();

    let click_reconn = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("session_reconnect_{remote_sid}")),
            meta: false,
        }],
        surface: None,
        extra: Map::new(),
    };
    let _ = rt.shell_mut().inject_batch(&click_reconn, &clock)?;
    assert_eq!(
        link_of(&rt, &remote_sid),
        Some(SessionLinkState::Reconnecting)
    );
    assert_eq!(
        rt.shell().terminal().link_state(),
        SessionLinkState::Reconnecting
    );
    let actions = rt.shell_mut().take_pty_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, PtyShellAction::ReconnectActive { session_id } if session_id == &remote_sid)),
        "session_reconnect click must queue PtyShellAction::ReconnectActive"
    );

    // 4. ptyd.link.changed / ptyd.session.changed events arm ptyd refresh.
    let empty_payload = Map::new();
    assert!(!rt.take_ptyd_refresh_requested());
    let _ = rt.apply_event("ptyd.link.changed", &empty_payload);
    assert!(rt.take_ptyd_refresh_requested());
    let _ = rt.apply_event("ptyd.session.changed", &empty_payload);
    assert!(rt.take_ptyd_refresh_requested());

    Ok(())
}

#[test]
fn issue_150_remote_file_drop_and_remote_artifact_pull_queue_ptyd_actions() -> TestResult {
    let clock = ManualClock::new(20_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;

    // Seed SSH box metadata so the shell recognizes `mini` as an SSH remote host.
    let boxes = json!({
        "boxes": [{
            "host_id": "mini",
            "transport": "ssh",
            "ssh_target": "dev@mini",
            "link_state": "connected"
        }]
    });
    let _ = rt.apply_ptyd_boxes(boxes.as_object().ok_or("boxes obj")?);

    let local_sid = rt.shell().left_rail().active_session_id().to_owned();
    let remote_sid = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "remote-ssh",
        "mini",
        "repo",
    );
    let _ = rt.shell_mut().inject_batch(
        &InjectBatchParams {
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{remote_sid}")),
                meta: false,
            }],
            surface: None,
            extra: Map::new(),
        },
        &clock,
    )?;
    let _ = rt.shell_mut().take_pty_actions();

    // Attach real UnixStream PTY to remote_sid so file_push routes directly into the attached PTY.
    let (remote_pty_client, mut remote_pty_peer) = UnixStream::pair()?;
    remote_pty_peer.set_nonblocking(true)?;
    rt.shell_mut().attach_active_pty_stream(remote_pty_client)?;

    // 1. Dropping local Finder files onto active remote SSH session queues FilePush (does not insert local path).
    let drop_res = rt.shell_mut().handle_dropped_files(
        &["/tmp/local diagram.png".into()],
        (720.0, 420.0),
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    );
    assert_eq!(drop_res, "drop_files:remote_push:1");
    let mut probe = [0u8; 64];
    assert!(matches!(
        remote_pty_peer.read(&mut probe),
        Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock
    ));
    let actions = rt.shell_mut().take_pty_actions();
    assert_eq!(
        actions,
        vec![PtyShellAction::FilePush {
            session_id: remote_sid.clone(),
            host_id: "mini".into(),
            ssh_target: Some("dev@mini".into()),
            local_path: "/tmp/local diagram.png".into(),
        }]
    );

    // Applying the completed file_push response writes the uploaded remote path directly to PTY.
    let push_reply = json!({
        "host_id": "mini",
        "local_path": "/tmp/local diagram.png",
        "remote_path": "/tmp/local_diagram.png",
        "byte_len": 42,
        "control_master_checked": true
    });
    assert!(
        rt.apply_ptyd_file_push_result(&remote_sid, push_reply.as_object().ok_or("push reply")?,)
    );
    let n = remote_pty_peer.read(&mut probe)?;
    assert_eq!(&probe[..n], b"/tmp/local_diagram.png");

    // Local session still falls back to #113 direct PTY path insertion.
    let _ = rt.shell_mut().inject_batch(
        &InjectBatchParams {
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{local_sid}")),
                meta: false,
            }],
            surface: None,
            extra: Map::new(),
        },
        &clock,
    )?;
    let _ = rt.shell_mut().take_pty_actions();
    let (local_pty_client, mut local_pty_peer) = UnixStream::pair()?;
    local_pty_peer.set_nonblocking(true)?;
    rt.shell_mut().attach_active_pty_stream(local_pty_client)?;
    let local_drop = rt.shell_mut().handle_dropped_files(
        &["/tmp/local_only.txt".into()],
        (720.0, 420.0),
        DEFAULT_CAPTURE_WIDTH,
        DEFAULT_CAPTURE_HEIGHT,
    );
    assert!(local_drop.starts_with("drop_files:pty:1"));
    let n_local = local_pty_peer.read(&mut probe)?;
    assert_eq!(&probe[..n_local], b"/tmp/local_only.txt");
    assert!(rt.shell_mut().take_pty_actions().is_empty());

    // 2. Clicking right_artifact_0 for a remote ArtifactRef queues ArtifactPull and loads cached preview on reply.
    let remote_art = ArtifactRef {
        artifact_id: "art-remote-150".into(),
        kind: Some(ArtifactKind::Blob),
        path: "/var/tmp/remote-plan.md".into(),
        mime_type: "text/markdown".into(),
        byte_len: 19,
        sha256: "a".repeat(64),
        host_id: Some("mini".into()),
        expires_at_unix_ms: None,
        extra: Map::new(),
    };
    let art_delta = json!({ "artifact": remote_art });
    rt.apply_state_delta(
        Some("ptyd"),
        "artifacts.remote",
        false,
        art_delta.as_object(),
    );
    rt.shell_mut().right_panel_mut().is_open = true;
    rt.shell_mut().right_panel_mut().active_tab = RightPanelTab::Files;
    let _ = rt.shell_mut().take_pty_actions();

    let click_art = InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("right_artifact_0".into()),
            meta: false,
        }],
        surface: None,
        extra: Map::new(),
    };
    let _ = rt.shell_mut().inject_batch(&click_art, &clock)?;
    let pull_actions = rt.shell_mut().take_pty_actions();
    assert_eq!(pull_actions.len(), 1);
    assert!(matches!(
        &pull_actions[0],
        PtyShellAction::ArtifactPull { artifact, ssh_target }
            if artifact.artifact_id == "art-remote-150"
                && artifact.host_id.as_deref() == Some("mini")
                && ssh_target.as_deref() == Some("dev@mini")
    ));
    assert!(
        rt.shell().right_panel().artifacts[0]
            .preview
            .contains("Pulling"),
        "remote artifact click must show pulling status until ptyd replies"
    );

    // Apply pulled local file response -> inline preview populates from cached local file.
    let cached_file = std::env::temp_dir().join(format!("omx-art150-{}.md", std::process::id()));
    fs::write(&cached_file, "# Remote Plan OK\n")?;
    let pull_reply = json!({
        "local_path": cached_file.to_string_lossy(),
        "cache_hit": false,
        "control_master_checked": true
    });
    assert!(rt.apply_ptyd_artifact_pull_result(
        "art-remote-150",
        pull_reply.as_object().ok_or("pull reply")?
    ));

    let path = rt
        .take_pending_artifact_open()
        .ok_or("missing owner preview request")?;
    let sid = rt.shell().left_rail().active_session_id().to_owned();
    rt.apply_artifact_preview(&sid, &path, read_file_preview(&path, 6144));
    assert!(rt.shell().right_panel().artifacts[0]
        .preview
        .contains("Remote Plan OK"));
    assert!(rt.shell().right_panel().artifacts[0].remote_ref.is_none());
    let _ = fs::remove_file(&cached_file);

    Ok(())
}

#[test]
fn issue_150_owod_mux_loop_dispatches_remote_reconnect_file_push_and_artifact_pull() -> TestResult {
    use owo_ctl::{
        read_frame, recv_stream_fd, wait_ready, write_frame, AbilityManifest, ClientIdentity,
        CommandSpec, CtlClient, Envelope, HelloParams, PeerRole, PollInterest, RegisterParams,
        Reversibility, RiskTier, StreamFdKind, UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
        PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let tmp = std::env::temp_dir().join(format!("omx-150-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700))?;
    let sock_path = tmp.join("owod.sock");

    let cached_art = tmp.join("pulled-remote.md");
    fs::write(&cached_art, "Pulled remote body via owod\n")?;

    let mut server = HubServer::bind(&sock_path, MicrokernelHub::open(HubConfig::in_dir(&tmp))?)?;

    // Register a mock `ptyd` service peer on `owod` that records `reconnect`, `file_push`, and `artifact_pull`.
    let recorded_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let reattached_pty_bytes: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let ptyd_stop = Arc::new(AtomicBool::new(false));
    let ptyd_ready = Arc::new(AtomicBool::new(false));
    let ptyd_handle = {
        let sock = sock_path.clone();
        let calls = Arc::clone(&recorded_calls);
        let pty_bytes_out = Arc::clone(&reattached_pty_bytes);
        let stop = Arc::clone(&ptyd_stop);
        let ready = Arc::clone(&ptyd_ready);
        let cached_art_str = cached_art.to_string_lossy().into_owned();
        thread::spawn(move || -> Result<(), String> {
            let mut client =
                CtlClient::connect(&sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let hello = HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: PROTOCOL_VERSION,
                spec_version: None,
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Product,
                client: ClientIdentity {
                    instance_id: "mock-ptyd-150".into(),
                    version: "2.0.0".into(),
                    pid: std::process::id(),
                    service_id: Some("ptyd".into()),
                },
                capabilities: vec!["state".into(), "streams".into()],
                features: vec![FEATURE_SCM_RIGHTS.into()],
                required_features: Vec::new(),
            };
            let _ = client.handshake(&hello).map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let mk_cmd = |name: &str| CommandSpec {
                name: format!("ptyd.{name}"),
                description: name.into(),
                input_schema: empty_obj.clone(),
                output_schema: empty_obj.clone(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            };
            let reg = RegisterParams {
                service_id: "ptyd".into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["state".into(), "streams".into()],
                abilities: AbilityManifest {
                    commands: vec![
                        mk_cmd("session_list"),
                        mk_cmd("box_status"),
                        mk_cmd("reconnect"),
                        mk_cmd("file_push"),
                        mk_cmd("artifact_pull"),
                        mk_cmd("artifact_open"),
                    ],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg) {
                Ok(Value::Object(m)) => m,
                _ => return Err("serialize reg failed".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;

            // Publish initial disconnected overview state for `mini`.
            let mut st_params = Map::new();
            st_params.insert("service_id".into(), Value::String("ptyd".into()));
            st_params.insert("key".into(), Value::String("overview".into()));
            st_params.insert("summary_state".into(), Value::String("alert".into()));
            st_params.insert(
                "payload".into(),
                json!({
                    "service_id": "ptyd",
                    "sessions": [{
                        "id": "rem-1",
                        "title": "mini-api",
                        "host_id": "mini",
                        "live": true,
                        "link_state": "disconnected"
                    }],
                    "boxes": [{
                        "host_id": "mini",
                        "transport": "ssh",
                        "ssh_target": "dev@mini",
                        "link_state": "disconnected",
                        "in_wake_grace": false
                    }]
                }),
            );
            let _ = client
                .call("state.publish", st_params)
                .map_err(|e| e.to_string())?;
            ready.store(true, Ordering::Release);

            let mut stream = client.into_inner();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let raw_fd = stream.as_raw_fd();
            let mut held_streams: Vec<UnixStream> = Vec::new();
            let mut pty_chunk = [0u8; 256];
            while !stop.load(Ordering::Acquire) {
                for peer in &mut held_streams {
                    if let Ok(n) = peer.read(&mut pty_chunk) {
                        if n > 0 {
                            if let Ok(mut buf) = pty_bytes_out.lock() {
                                buf.push_str(&String::from_utf8_lossy(&pty_chunk[..n]));
                            }
                        }
                    }
                }
                match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(25)) {
                    Ok(ready) if ready.readable || ready.hangup => {}
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let env = match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(f) => f,
                    Err(_) => break,
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        match recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Socket) {
                            Ok((_, fd)) => {
                                let peer = UnixStream::from(fd);
                                let _ = peer.set_nonblocking(true);
                                held_streams.push(peer);
                            }
                            Err(_) => break,
                        }
                    }
                    Envelope::Req { id, method, params } if method == "service.call" => {
                        let action = params
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let args = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or(Value::Object(Map::new()));
                        if let Ok(mut g) = calls.lock() {
                            g.push((action.clone(), args));
                        }
                        let reply_val = match action.as_str() {
                            "preset" => json!({ "presets": [] }),
                            "session_list" => json!({
                                "sessions": [{
                                    "live": true,
                                    "link_state": "disconnected",
                                    "session": {
                                        "session_id": "rem-1",
                                        "title": "mini-api",
                                        "host_id": "mini"
                                    }
                                }]
                            }),
                            "box_status" => json!({
                                "boxes": [{
                                    "host_id": "mini",
                                    "transport": "ssh",
                                    "ssh_target": "dev@mini",
                                    "link_state": "disconnected"
                                }]
                            }),
                            "reconnect" => json!({
                                "host_id": "mini",
                                "transport": "ssh",
                                "link_state": "connected",
                                "in_wake_grace": false,
                                "wake_grace_remaining_ms": 0,
                                "reconnect_attempts": 0
                            }),
                            "file_push" => json!({
                                "host_id": "mini",
                                "local_path": "/tmp/report.txt",
                                "remote_path": "/tmp/report.txt",
                                "byte_len": 12,
                                "control_master_checked": true
                            }),
                            "artifact_open" => {
                                json!({"opened":false,"preview":"Pulled remote body via owod"})
                            }
                            "artifact_pull" => json!({
                                "local_path": cached_art_str,
                                "cache_hit": false,
                                "control_master_checked": true
                            }),
                            _ => json!({}),
                        };
                        let result = reply_val.as_object().cloned().unwrap_or_default();
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ptyd_ready.load(Ordering::Acquire) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        ptyd_ready.load(Ordering::Acquire),
        "mock ptyd failed to start"
    );

    let rt = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_handle = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let stop_c = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, stop_c))
    };

    // Wait for Mux to hydrate `rem-1` in Disconnected state from mock ptyd.
    let hydrate_deadline = Instant::now() + Duration::from_secs(3);
    let mut hydrated = false;
    while Instant::now() < hydrate_deadline {
        if let Ok(guard) = rt.lock() {
            if let Some(s) = guard
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "rem-1")
            {
                if s.link_state == SessionLinkState::Disconnected {
                    hydrated = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    if !hydrated {
        let diag_sessions: Vec<(String, SessionLinkState)> = rt
            .lock()
            .map(|g| {
                g.shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .map(|s| (s.host.clone(), s.link_state))
                    .collect()
            })
            .unwrap_or_default();
        let diag_calls: Vec<String> = recorded_calls
            .lock()
            .map(|g| g.iter().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default();
        return Err(format!(
            "Mux did not hydrate rem-1 as Disconnected: hosts={diag_sessions:?}, calls={diag_calls:?}"
        )
        .into());
    }

    // Queue remote ReconnectActive, remote FilePush (via drop), and remote ArtifactPull (via right_artifact_0).
    let clock = ManualClock::new(30_000);
    let (rem_pty_client, mut rem_pty_peer) = UnixStream::pair()?;
    rem_pty_peer.set_nonblocking(true)?;
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        guard.shell_mut().attach_active_pty_stream(rem_pty_client)?;
        let remote_art = ArtifactRef {
            artifact_id: "art-e2e-150".into(),
            kind: Some(ArtifactKind::Blob),
            path: "/var/tmp/e2e.md".into(),
            mime_type: "text/markdown".into(),
            byte_len: 28,
            sha256: "b".repeat(64),
            host_id: Some("mini".into()),
            expires_at_unix_ms: None,
            extra: Map::new(),
        };
        let art_delta = json!({ "artifact": remote_art });
        guard.apply_state_delta(Some("ptyd"), "artifacts.e2e", false, art_delta.as_object());
        guard.shell_mut().right_panel_mut().is_open = true;
        guard.shell_mut().right_panel_mut().active_tab = RightPanelTab::Files;

        let _ = guard.shell_mut().inject_batch(
            &InjectBatchParams {
                events: vec![
                    InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("session_reconnect_rem-1".into()),
                        meta: false,
                    },
                    InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("right_artifact_0".into()),
                        meta: false,
                    },
                ],
                surface: None,
                extra: Map::new(),
            },
            &clock,
        )?;
        let _ = guard.shell_mut().handle_dropped_files(
            &["/tmp/report.txt".into()],
            (720.0, 420.0),
            DEFAULT_CAPTURE_WIDTH,
            DEFAULT_CAPTURE_HEIGHT,
        );
    }

    // Wait for all three round-trips (reconnect -> Connected, file_push -> PTY path, artifact_pull -> preview).
    let done_deadline = Instant::now() + Duration::from_secs(4);
    let mut all_done = false;
    let mut pty_received = String::new();
    let mut pty_buf = [0u8; 256];
    while Instant::now() < done_deadline {
        if let Ok(n) = rem_pty_peer.read(&mut pty_buf) {
            if n > 0 {
                pty_received.push_str(&String::from_utf8_lossy(&pty_buf[..n]));
            }
        }
        if let Ok(guard) = rt.lock() {
            let link_ok = guard
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "rem-1")
                .is_some_and(|s| s.link_state == SessionLinkState::Connected)
                && guard.shell().terminal().link_state() == SessionLinkState::Connected;
            let drop_ok = pty_received.contains("/tmp/report.txt")
                || reattached_pty_bytes
                    .lock()
                    .is_ok_and(|b| b.contains("/tmp/report.txt"));
            let art_ok = guard
                .shell()
                .right_panel()
                .artifacts
                .first()
                .is_some_and(|a| a.preview.contains("Pulled remote body via owod"));
            if link_ok && drop_ok && art_ok {
                all_done = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        all_done,
        "expected reconnect, file_push, and artifact_pull round-trips to complete"
    );

    let calls = recorded_calls.lock().map_err(|_| "calls lock")?.clone();
    assert!(
        calls
            .iter()
            .any(|(act, args)| act == "reconnect" && args.get("host_id") == Some(&json!("mini"))),
        "expected ptyd reconnect call with host_id=mini"
    );
    assert!(
        calls.iter().any(|(act, args)| {
            act == "file_push"
                && args.get("host_id") == Some(&json!("mini"))
                && args.get("local_path") == Some(&json!("/tmp/report.txt"))
        }),
        "expected ptyd file_push call"
    );
    assert!(
        calls.iter().any(|(act, args)| {
            act == "artifact_pull"
                && args.get("artifact").and_then(|a| a.get("artifact_id"))
                    == Some(&json!("art-e2e-150"))
        }),
        "expected ptyd artifact_pull call"
    );

    mux_stop.store(true, Ordering::Release);
    ptyd_stop.store(true, Ordering::Release);
    let _ = mux_handle.join();
    let _ = ptyd_handle.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_210_session_scoped_tickets_and_artifacts_switch_cleanly_without_cross_session_bleed(
) -> TestResult {
    use owo_mux::right_panel::{ArtifactEntry, TicketEntry};

    let tmp = make_temp_dir("owo-210-session-scope")?;
    let owo_home = tmp.join("owo-home");
    let ws_alpha = tmp.join("ws_alpha");
    let ws_alpha_sub = ws_alpha.join("crates").join("core");
    let ws_beta = tmp.join("ws_beta");
    let ws_beta_sub = ws_beta.join("src");
    let non_git = tmp.join("scratch-no-git");

    fs::create_dir_all(ws_alpha.join(".git"))?;
    fs::create_dir_all(&ws_alpha_sub)?;
    fs::create_dir_all(&ws_beta_sub)?;
    fs::write(ws_beta.join(".git"), "gitdir: /tmp/fake-worktree\n")?;
    fs::create_dir_all(&non_git)?;

    // 1. Git repo root resolution handles `.git` directory, `.git` worktree file, and non-git dirs.
    let alpha_root = resolve_git_repo_root(&ws_alpha_sub).ok_or("expected alpha git root")?;
    assert_eq!(alpha_root, fs::canonicalize(&ws_alpha)?);
    let beta_root = resolve_git_repo_root(&ws_beta_sub).ok_or("expected beta git root")?;
    assert_eq!(beta_root, fs::canonicalize(&ws_beta)?);
    assert!(
        resolve_git_repo_root(&non_git).is_none(),
        "non-git directory must not report a git root"
    );
    assert_eq!(
        resolve_workspace_root(&non_git),
        fs::canonicalize(&non_git)?
    );

    // 2. Per-session artifact scanning isolates sessions and excludes global unrelated files.
    let owo_artifacts = owo_home.join("artifacts");
    fs::create_dir_all(owo_artifacts.join("sess-alpha"))?;
    fs::create_dir_all(owo_artifacts.join("sess-beta"))?;
    fs::create_dir_all(owo_artifacts.join("sess-gamma"))?;
    fs::create_dir_all(ws_alpha.join(".owo").join("artifacts"))?;
    fs::create_dir_all(ws_beta.join(".owo").join("artifacts"))?;

    fs::write(
        owo_artifacts.join("unrelated-global.md"),
        "# Global unrelated\n",
    )?;
    fs::write(
        owo_artifacts.join("sess-alpha").join("alpha-only.html"),
        "<h1>Alpha</h1>",
    )?;
    fs::write(
        ws_alpha
            .join(".owo")
            .join("artifacts")
            .join("alpha-plan.md"),
        "# Alpha Plan\n",
    )?;
    fs::write(
        owo_artifacts.join("sess-beta").join("beta-only.json"),
        "{\"ws\":\"beta\"}\n",
    )?;
    fs::write(
        ws_beta.join(".owo").join("artifacts").join("beta-spec.md"),
        "# Beta Spec\n",
    )?;
    fs::write(
        owo_artifacts.join("sess-gamma").join("gamma-only.md"),
        "# Gamma\n",
    )?;

    let alpha_arts: Vec<String> =
        scan_session_artifacts("sess-alpha", &ws_alpha_sub, Some(&owo_home), 25)
            .into_iter()
            .map(|a| a.title)
            .collect();
    assert!(alpha_arts.iter().any(|t| t == "alpha-only.html"));
    assert!(alpha_arts.iter().any(|t| t == "alpha-plan.md"));
    assert!(alpha_arts.iter().any(|t| t == "unrelated-global.md"));
    assert!(
        !alpha_arts.iter().any(|t| matches!(
            t.as_str(),
            "beta-only.json" | "beta-spec.md" | "gamma-only.md"
        )),
        "alpha session must never include beta or gamma session artifacts"
    );

    let beta_arts: Vec<String> =
        scan_session_artifacts("sess-beta", &ws_beta_sub, Some(&owo_home), 25)
            .into_iter()
            .map(|a| a.title)
            .collect();
    assert!(beta_arts.iter().any(|t| t == "beta-only.json"));
    assert!(beta_arts.iter().any(|t| t == "beta-spec.md"));
    assert!(beta_arts.iter().any(|t| t == "unrelated-global.md"));
    assert!(
        !beta_arts.iter().any(|t| matches!(
            t.as_str(),
            "alpha-only.html" | "alpha-plan.md" | "gamma-only.md"
        )),
        "beta session must never include alpha or gamma session artifacts"
    );

    // Path traversal session identifier must fail closed and never escape into sess-alpha.
    let traversal_arts = scan_session_artifacts("../sess-alpha", &non_git, Some(&owo_home), 25);
    assert!(
        traversal_arts.is_empty(),
        "path traversal session identifier must fail closed"
    );

    // 3. Live MuxRuntime with two sessions in distinct workspaces switches Tickets & Artifacts cleanly.
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(10_000),
        target,
        MockAudioBackend::new(),
        Some(ws_alpha.clone()),
    )?
    .with_owo_home(owo_home.clone());

    let ptyd_payload = json!({
        "sessions": [
            { "session_id": "sess-alpha", "title": "alpha-repo", "cwd": ws_alpha.to_string_lossy(), "live": true },
            { "session_id": "sess-beta", "title": "beta-repo", "cwd": ws_beta.to_string_lossy(), "live": true }
        ]
    });
    assert!(rt.apply_live_ptyd_sessions(ptyd_payload.as_object().ok_or("ptyd obj")?));
    assert!(
        rt.shell().left_rail().active_session_id() == "sess-alpha",
        "expected alpha session to be active after ptyd hydration"
    );

    // Deliver initial sess-alpha owner updates directly into MuxRuntime.
    rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
        session_id: "sess-alpha".into(),
        cwd: ws_alpha.clone(),
        files: scan_session_artifacts("sess-alpha", &ws_alpha, Some(&owo_home), 25),
    });
    rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
        session_id: "sess-alpha".into(),
        cwd: ws_alpha.clone(),
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#101".into(),
                title: "Alpha issue".into(),
                status: "open".into(),
                repo: "OwO-Workshop/alpha-repo".into(),
                body: "Alpha ticket body".into(),
                labels: Vec::new(),
                url: None,
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 8_000_000,
    });
    assert_eq!(rt.shell().right_panel().tickets.len(), 1);
    assert_eq!(rt.shell().right_panel().tickets[0].id, "#101");
    assert!(rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "alpha-plan.md"));
    assert!(!rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "beta-spec.md"));

    // Verify Tickets footer renders both timestamp and active workspace scope label.
    rt.shell_mut().right_panel_mut().active_tab = RightPanelTab::Tickets;
    let (alpha_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        alpha_scene
            .texts
            .iter()
            .any(|t| t.id == "right_tickets_scope_txt" && t.text.contains("alpha-repo")),
        "Tickets footer must display active workspace/repo label"
    );

    // Emit an ArtifactRef event attributed explicitly to sess-alpha.
    let alpha_event_path = owo_artifacts.join("sess-alpha").join("alpha-event.pdf");
    let alpha_event = json!({
        "session_id": "sess-alpha",
        "result_ref": {
            "artifact_id": "art_alpha_ev",
            "path": alpha_event_path.to_string_lossy(),
            "mime_type": "application/pdf",
            "byte_len": 512,
            "sha256": "e".repeat(64)
        }
    });
    let _ = rt.apply_event("artifact.created", alpha_event.as_object().ok_or("ev")?);
    assert!(rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "alpha-event.pdf"));

    // Switch active session to sess-beta via Left Rail click: must IMMEDIATELY swap away alpha data.
    let click_beta = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("session_tile_sess-beta".into()),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_beta)?;
    assert!(
        rt.shell().left_rail().active_session_id() == "sess-beta",
        "expected beta session to be active after left-rail click"
    );
    assert!(
        rt.shell().right_panel().tickets.is_empty(),
        "switching to unpolled session must immediately clear previous session tickets"
    );
    assert!(
        rt.shell().right_panel().artifacts.is_empty(),
        "switching to unpolled session must immediately clear previous session artifacts"
    );

    // Deliver a stale update for sess-alpha while sess-beta is active:
    // must NOT overwrite sess-beta's Right Panel view, while updating sess-alpha's cache.
    rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
        session_id: "sess-alpha".into(),
        cwd: tmp.join("ws_alpha"),
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#102".into(),
                title: "Alpha refreshed in background".into(),
                status: "open".into(),
                repo: "OwO-Workshop/alpha-repo".into(),
                body: "Updated body".into(),
                labels: Vec::new(),
                url: None,
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 9_000_000,
    });
    rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
        session_id: "sess-alpha".into(),
        cwd: tmp.join("ws_alpha"),
        files: vec![ArtifactEntry {
            title: "alpha-late.md".into(),
            kind: "Markdown".into(),
            updated_label: "just now".into(),
            preview: String::new(),
            path: Some(
                tmp.join("ws_alpha")
                    .join(".owo")
                    .join("artifacts")
                    .join("alpha-late.md"),
            ),
            remote_ref: None,
        }],
    });
    assert!(
        !rt.shell()
            .right_panel()
            .tickets
            .iter()
            .any(|t| t.id == "#102"),
        "stale cross-session ticket update must not overwrite active session view"
    );
    assert!(
        !rt.shell()
            .right_panel()
            .artifacts
            .iter()
            .any(|a| a.title == "alpha-late.md"),
        "stale cross-session artifact update must not overwrite active session view"
    );

    // Deliver sess-beta owner updates and verify isolated Right Panel rendering.
    rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
        session_id: "sess-beta".into(),
        cwd: ws_beta.clone(),
        files: scan_session_artifacts("sess-beta", &ws_beta, Some(&owo_home), 25),
    });
    rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
        session_id: "sess-beta".into(),
        cwd: ws_beta.clone(),
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#201".into(),
                title: "Beta issue".into(),
                status: "in_progress".into(),
                repo: "OwO-Workshop/beta-repo".into(),
                body: "Beta ticket body".into(),
                labels: Vec::new(),
                url: None,
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 8_500_000,
    });
    assert_eq!(rt.shell().right_panel().tickets.len(), 1);
    assert_eq!(rt.shell().right_panel().tickets[0].id, "#201");
    assert!(rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "beta-spec.md"));
    assert!(!rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "alpha-plan.md" || a.title == "alpha-event.pdf"));

    let (beta_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        beta_scene
            .texts
            .iter()
            .any(|t| t.id == "right_tickets_scope_txt" && t.text.contains("beta-repo")),
        "Tickets footer must update workspace/repo label to beta-repo"
    );

    // Switch back to sess-alpha: must IMMEDIATELY render cached #102 & alpha-late.md + alpha-event.pdf!
    let click_alpha = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("session_tile_sess-alpha".into()),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_alpha)?;
    assert!(
        rt.shell().left_rail().active_session_id() == "sess-alpha",
        "expected alpha session to be active after switching back"
    );
    assert_eq!(rt.shell().right_panel().tickets.len(), 1);
    assert_eq!(rt.shell().right_panel().tickets[0].id, "#102");
    assert_eq!(
        rt.shell().right_panel().tickets_updated_unix_ms,
        Some(9_000_000)
    );
    assert!(rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "alpha-late.md"));
    assert!(rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "alpha-event.pdf"));
    assert!(!rt
        .shell()
        .right_panel()
        .artifacts
        .iter()
        .any(|a| a.title == "beta-spec.md"));

    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_212_buddy_ambient_projects_quips_ttl_markers_sleeping_stats_and_brain_readiness(
) -> TestResult {
    use owo_ctl::Clock;
    use owo_mux::atlas_cache::BuddyPose;
    use owo_mux::left_rail::AMBIENT_QUIP_TTL_MS;

    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        None,
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    let mut pixel_cfg = Map::new();
    pixel_cfg.insert(
        "display.biome".into(),
        Value::String("ancient-temple".into()),
    );
    let _ = rt.apply_config_map(&pixel_cfg)?;

    // 1. Full buddy.ambient delta with quip, marker, animation, stats, and Metal local_llm readiness.
    let ambient_metal = serde_json::json!({
        "pack_rev": 3,
        "display_biome": "ancient-temple",
        "buddy_enabled": true,
        "active_buddy_id": "cat",
        "pose": "excited",
        "animation": "celebrate",
        "marker": "sparkle",
        "quip": "metal llm online!",
        "brain": "local_llm",
        "stats": { "happiness": 92, "energy": 84, "focus_xp": 42 },
        "sleeping": false,
        "model_loaded": true,
        "inference_device": "metal",
        "fallback_reason": null
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_metal.as_object(),
    );

    assert_eq!(rt.shell().left_rail().habitat().helper_buddy_id(), "cat");
    assert_eq!(
        rt.shell().left_rail().habitat().bubble().text.as_deref(),
        Some("metal llm online!")
    );
    assert_eq!(rt.shell().helper_bubble_text(), "metal llm online!");
    let proj = rt.shell().left_rail().habitat().ambient();
    assert_eq!(proj.marker.as_deref(), Some("sparkle"));
    assert_eq!(proj.animation.as_deref(), Some("celebrate"));
    assert!(!proj.sleeping);
    assert_eq!(proj.model_loaded, Some(true));
    assert_eq!(proj.inference_device.as_deref(), Some("metal"));
    let stats = proj.stats.ok_or("missing projected ambient stats")?;
    assert_eq!(stats.happiness, 92);
    assert_eq!(stats.energy, 84);
    assert_eq!(stats.focus_xp, 42);

    // 2. Under #321 single bubble author, Mux never locally clobbers or expires buddyd's bubble.
    let _ = clock.advance(Duration::from_millis(AMBIENT_QUIP_TTL_MS / 2));
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_metal.as_object(),
    );
    let _ = clock.advance(Duration::from_millis(AMBIENT_QUIP_TTL_MS / 2 + 100));
    let _ = rt.shell_mut().tick_animations(clock.now_ms());
    assert_eq!(
        rt.shell().left_rail().habitat().bubble().text.as_deref(),
        Some("metal llm online!"),
        "Mux must retain buddyd's last published bubble without local synthesis"
    );
    assert_eq!(
        rt.shell().helper_bubble_text(),
        "metal llm online!",
        "helper hallway bubble reads from the same BuddyBubble store"
    );

    // 3. Sleeping + marker projects Snoozing pose and suppresses autonomous roaming.
    let ambient_sleep = serde_json::json!({
        "pack_rev": 3,
        "buddy_enabled": true,
        "active_buddy_id": "cat",
        "pose": "snoozing",
        "animation": "snoozing",
        "marker": "zzz",
        "quip": "zzz...",
        "brain": "local_llm",
        "stats": { "happiness": 94, "energy": 99, "focus_xp": 42 },
        "sleeping": true,
        "model_loaded": false,
        "inference_device": "cpu",
        "fallback_reason": "model_missing"
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_sleep.as_object(),
    );
    let (pose, _) = rt
        .shell()
        .left_rail()
        .habitat_buddy_pose_and_col(clock.now_ms(), 1, false);
    assert_eq!(pose, BuddyPose::Snoozing);
    assert_eq!(
        rt.shell().left_rail().habitat().bubble().text.as_deref(),
        Some("zzz...")
    );

    // Scene renders habitat bubble, sleeping/marker badge, and compact live stats readout.
    let (scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.id == "habitat_bubble_text" && t.text == "zzz..."),
        "habitat_bubble_text must display live buddy.ambient quip"
    );
    assert!(
        scene
            .texts
            .iter()
            .any(|t| t.id == "habitat_ambient_badge_txt" && t.text.contains("ZZZ")),
        "habitat must render live sleeping/marker badge"
    );
    assert!(
        !scene
            .texts
            .iter()
            .any(|t| t.id == "habitat_ambient_stats_txt" || t.text.contains("XP:")),
        "habitat must remove legacy H:/E:/XP: stats pill (#393)"
    );
    let habitat_hearts: Vec<_> = scene
        .sprites
        .iter()
        .filter(|s| s.id.starts_with("habitat_heart_"))
        .collect();
    assert_eq!(
        habitat_hearts.len(),
        3,
        "habitat must render 3 biome-styled Minecraft hearts"
    );
    assert_eq!(
        habitat_hearts
            .iter()
            .filter(|s| s.id.ends_with("_filled"))
            .count(),
        3,
        "happiness=94 should map cleanly to 3/3 filled hearts"
    );
    let stage_quad = scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_stage")
        .ok_or("missing habitat_stage quad")?;
    let inner_stage_x = stage_quad.x + 2.0;
    let inner_stage_right = stage_quad.x + stage_quad.width - 2.0;
    let heart_tray = scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_heart_tray")
        .ok_or("missing habitat_heart_tray quad")?;
    let ambient_badge = scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_ambient_badge")
        .ok_or("missing habitat_ambient_badge quad")?;
    assert!(
        (heart_tray.x - (inner_stage_x + 4.0).floor()).abs() <= 0.5,
        "habitat hearts tray must sit at bottom-left of inner_stage (got x={}, expected {})",
        heart_tray.x,
        (inner_stage_x + 4.0).floor()
    );
    assert!(
        ((ambient_badge.x + ambient_badge.width) - (inner_stage_right - 4.0)).abs() <= 1.0,
        "habitat_ambient_badge must sit at bottom-right of inner_stage (got right={}, expected {})",
        ambient_badge.x + ambient_badge.width,
        inner_stage_right - 4.0
    );
    assert!(
        heart_tray.x + heart_tray.width < ambient_badge.x,
        "bottom-left hearts tray ({}..{}) must not overlap bottom-right badge ({}..{})",
        heart_tray.x,
        heart_tray.x + heart_tray.width,
        ambient_badge.x,
        ambient_badge.x + ambient_badge.width
    );

    // Narrow viewport collision guard: hearts tray and ambient badge must never overlap.
    let (narrow_scene, _) = rt.build_scene(360, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let narrow_tray = narrow_scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_heart_tray")
        .ok_or("missing narrow habitat_heart_tray")?;
    if let Some(narrow_badge) = narrow_scene
        .quads
        .iter()
        .find(|q| q.id == "habitat_ambient_badge")
    {
        assert!(
            narrow_tray.x + narrow_tray.width <= narrow_badge.x,
            "narrow viewport hearts tray ({}..{}) must not overlap ambient badge ({}..{})",
            narrow_tray.x,
            narrow_tray.x + narrow_tray.width,
            narrow_badge.x,
            narrow_badge.x + narrow_badge.width
        );
    }

    // 4. Buddy Picker & Settings render live brain readiness: LOCAL_LLM · FALLBACK, LOCAL_LLM · METAL, CODE · 0 MB, OFF.
    let open_picker = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("habitat_buddy".into()),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&open_picker)?;
    assert!(rt.shell().buddy_picker_open());

    let (picker_fallback, _) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        picker_fallback
            .texts
            .iter()
            .any(|t| t.id == "buddy_brain_val" && t.text == "LOCAL_LLM · FALLBACK"),
        "Buddy Picker must show LOCAL_LLM · FALLBACK when fallback_reason/model_loaded=false"
    );
    assert!(
        !picker_fallback
            .texts
            .iter()
            .any(|t| t.id == "buddy_stats_txt" || t.text.contains("XP:")),
        "Buddy Picker must remove legacy H:/E:/XP: stats pill (#393)"
    );
    let picker_hearts: Vec<_> = picker_fallback
        .sprites
        .iter()
        .filter(|s| s.id.starts_with("buddy_picker_heart_"))
        .collect();
    assert_eq!(
        picker_hearts.len(),
        3,
        "Buddy Picker must render 3 biome-styled Minecraft hearts"
    );
    assert!(
        picker_hearts
            .iter()
            .all(|s| s.z_layer == owo_mux::render_target::Z_MODAL + 1),
        "Buddy Picker hearts must render at Z_MODAL + 1"
    );

    // Switch back to Metal-loaded local_llm -> LOCAL_LLM · METAL.
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_metal.as_object(),
    );
    let (picker_metal, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        picker_metal
            .texts
            .iter()
            .any(|t| t.id == "buddy_brain_val" && t.text == "LOCAL_LLM · METAL"),
        "Buddy Picker must show LOCAL_LLM · METAL when model_loaded=true on metal"
    );

    // Switch to code -> CODE · 0 MB, and off -> OFF (never falsely claiming EXITED).
    let ambient_code = serde_json::json!({
        "pack_rev": 3,
        "buddy_enabled": true,
        "active_buddy_id": "cat",
        "brain": "code",
        "model_loaded": false
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_code.as_object(),
    );
    let (picker_code, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        picker_code
            .texts
            .iter()
            .any(|t| t.id == "buddy_brain_val" && t.text == "CODE · 0 MB"),
        "Buddy Picker must show CODE · 0 MB"
    );

    let ambient_off = serde_json::json!({
        "pack_rev": 3,
        "buddy_enabled": true,
        "active_buddy_id": "cat",
        "brain": "off"
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_off.as_object(),
    );
    let (picker_off, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        picker_off
            .texts
            .iter()
            .any(|t| t.id == "buddy_brain_val" && t.text == "OFF"),
        "Buddy Picker must show OFF (not OFF · EXITED)"
    );

    // Settings renders live brain readiness badge and description must NOT falsely claim `off` exits `owo-buddyd`.
    let brain_entry = rt
        .shell()
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "buddy.brain")
        .ok_or("missing buddy.brain setting")?;
    assert!(
        !brain_entry
            .description
            .to_ascii_lowercase()
            .contains("exits owo-buddyd"),
        "buddy.brain description must not falsely claim off exits owo-buddyd"
    );
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_metal.as_object(),
    );
    rt.shell_mut().settings_mut().is_open = true;
    rt.shell_mut()
        .settings_mut()
        .set_search_query("buddy.brain");
    let (settings_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        settings_scene
            .texts
            .iter()
            .any(|t| t.id == "settings_buddy_brain_status_txt" && t.text == "LOCAL_LLM · METAL"),
        "Settings buddy.brain card must render live LOCAL_LLM · METAL badge"
    );
    Ok(())
}

#[test]
fn ticket_212_buddy_brain_syncs_via_config_set_and_restores_on_startup() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use owo_ctl::{
        ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, UptimeClock,
        FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
        PROTOCOL_VERSION_STR,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    let tmp = make_temp_dir("owo-212-brain")?;
    common::stage_shipped_packs_in_owo_home(&tmp)?;
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let mut inspector = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )?;
    let _ = inspector.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            instance_id: "owo-212-inspector".into(),
        },
        capabilities: vec!["config.get".into(), "config.set".into()],
        features: vec![FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;

    let rt1 = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    {
        let mut guard = rt1.lock().map_err(|_| "rt1 lock")?;
        let mut pixel_cfg = Map::new();
        pixel_cfg.insert(
            "display.biome".into(),
            Value::String("ancient-temple".into()),
        );
        let _ = guard.apply_config_map(&pixel_cfg)?;
        assert_eq!(guard.persisted_display_state().buddy_brain, "code");
    }

    let stop1 = Arc::new(AtomicBool::new(false));
    let loop1 = {
        let rt_ref = Arc::clone(&rt1);
        let stop_ref = Arc::clone(&stop1);
        let sock = sock_path.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, rt_ref, stop_ref))
    };

    // Wait briefly for initial config baseline arming, then cycle brain from Buddy Picker.
    thread::sleep(Duration::from_millis(120));
    {
        let mut guard = rt1.lock().map_err(|_| "rt1 lock")?;
        let open_and_cycle = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("habitat_buddy".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_brain_val_pill".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        };
        let _ = guard.inject(&open_and_cycle)?;
        assert_eq!(
            guard.persisted_display_state().buddy_brain,
            "local_llm",
            "clicking buddy_brain_val_pill in Buddy Picker must cycle code -> local_llm"
        );
    }

    // Poll owod config.get until buddy.brain == "local_llm" is persisted.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut persisted_brain = None;
    while Instant::now() < deadline {
        let res = inspector.call("config.get", Map::new())?;
        persisted_brain = res
            .get("config")
            .and_then(Value::as_object)
            .and_then(|c| c.get("buddy.brain"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if persisted_brain.as_deref() == Some("local_llm") {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        persisted_brain.as_deref(),
        Some("local_llm"),
        "buddy.brain change must be persisted to owod via config.set"
    );

    stop1.store(true, Ordering::SeqCst);
    let _ = loop1.join();

    // Restart a fresh MuxRuntime and prove it restores buddy.brain == "local_llm" on startup.
    let rt2 = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop2 = Arc::new(AtomicBool::new(false));
    let loop2 = {
        let rt_ref = Arc::clone(&rt2);
        let stop_ref = Arc::clone(&stop2);
        let sock = sock_path.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, rt_ref, stop_ref))
    };

    let restore_deadline = Instant::now() + Duration::from_secs(3);
    let mut restored = String::new();
    while Instant::now() < restore_deadline {
        if let Ok(guard) = rt2.lock() {
            restored = guard.persisted_display_state().buddy_brain;
            if restored == "local_llm" {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        restored, "local_llm",
        "restarted owo-mux must restore persisted buddy.brain from owod on startup"
    );

    stop2.store(true, Ordering::SeqCst);
    let _ = loop2.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_212_real_buddy_rpcs_select_equip_care_animate_dispatch_over_owod() -> TestResult {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use owo_ctl::{
        read_frame, recv_stream_fd, wait_ready, write_frame, AbilityManifest, ClientIdentity,
        CommandSpec, CtlClient, Envelope, HelloParams, PeerRole, PollInterest, RegisterParams,
        Reversibility, RiskTier, StreamFdKind, UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
        PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::runtime_bridge::{encode_buddy_shell_action, run_owod_mux_loop};
    use owo_mux::shell::BuddyShellAction;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    // 1. Unit-verify exact RPC encodings matching crates/owo-buddyd/src/service.rs.
    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Select {
        buddy_id: "crab".into(),
    });
    assert_eq!(act, "select");
    assert_eq!(args.get("buddy_id").and_then(Value::as_str), Some("crab"));

    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Equip {
        buddy_id: "crab".into(),
        slot: "hat".into(),
        gear_id: Some("crown".into()),
    });
    assert_eq!(act, "equip");
    assert_eq!(args.get("buddy_id").and_then(Value::as_str), Some("crab"));
    assert_eq!(args.get("slot").and_then(Value::as_str), Some("hat"));
    assert_eq!(args.get("gear_id").and_then(Value::as_str), Some("crown"));

    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Equip {
        buddy_id: "crab".into(),
        slot: "hat".into(),
        gear_id: None,
    });
    assert_eq!(act, "equip");
    assert_eq!(args.get("gear_id"), Some(&Value::Null));

    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Care {
        action: "pet".into(),
    });
    assert_eq!(act, "care");
    assert_eq!(args.get("action").and_then(Value::as_str), Some("pet"));

    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Animate {
        animation: "celebrate".into(),
    });
    assert_eq!(act, "animate");
    assert_eq!(
        args.get("animation").and_then(Value::as_str),
        Some("celebrate")
    );

    // 2. End-to-end dispatch over real owod HubServer to a mock `buddy` service peer.
    let tmp = make_temp_dir("owo-212-rpcs")?;
    common::stage_shipped_packs_in_owo_home(&tmp)?;
    // Base builds have no embedded buddies. Install the picker target in this test's home.
    let neko = tmp.join("buddy/global/buddies/neko");
    fs::create_dir_all(&neko)?;
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/buddies/neko");
    for file in ["buddy.json", "sheet.png"] {
        fs::copy(source.join(file), neko.join(file))?;
    }
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let recorded_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let buddy_stop = Arc::new(AtomicBool::new(false));
    let buddy_ready = Arc::new(AtomicBool::new(false));
    let buddy_handle = {
        let sock = sock_path.clone();
        let calls = Arc::clone(&recorded_calls);
        let stop = Arc::clone(&buddy_stop);
        let ready = Arc::clone(&buddy_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client =
                CtlClient::connect(&sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let hello = HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: PROTOCOL_VERSION,
                spec_version: None,
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Product,
                client: ClientIdentity {
                    instance_id: "mock-buddyd-212".into(),
                    version: "2.0.0".into(),
                    pid: std::process::id(),
                    service_id: Some("buddy".into()),
                },
                capabilities: vec!["state".into()],
                features: vec![FEATURE_SCM_RIGHTS.into()],
                required_features: Vec::new(),
            };
            let _ = client.handshake(&hello).map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let mk_cmd = |name: &str| CommandSpec {
                name: format!("buddy.{name}"),
                description: name.into(),
                input_schema: empty_obj.clone(),
                output_schema: empty_obj.clone(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            };
            let reg = RegisterParams {
                service_id: "buddy".into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["commands".into(), "state".into(), "events".into()],
                abilities: AbilityManifest {
                    commands: vec![
                        mk_cmd("select"),
                        mk_cmd("equip"),
                        mk_cmd("care"),
                        mk_cmd("animate"),
                        mk_cmd("prop_event"),
                    ],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("serialize register failed".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;
            ready.store(true, Ordering::SeqCst);

            let mut stream = client.into_inner();
            let raw_fd = stream.as_raw_fd();
            while !stop.load(Ordering::Relaxed) {
                match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(25)) {
                    Ok(r) if r.readable || r.hangup => {}
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let env = match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(e) => e,
                    Err(_) => break,
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        let _ = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Shm);
                    }
                    Envelope::Req { id, method, params } => {
                        let action = if method == "service.call" {
                            params
                                .get("action")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned()
                        } else {
                            method.clone()
                        };
                        let args_val = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| Value::Object(params.clone()));
                        if let Ok(mut g) = calls.lock() {
                            g.push((action, args_val));
                        }
                        let mut result = Map::new();
                        result.insert("ok".into(), Value::Bool(true));
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !buddy_ready.load(Ordering::SeqCst) && Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        buddy_ready.load(Ordering::SeqCst),
        "mock buddy peer must register"
    );

    let rt = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        let mut pixel_cfg = Map::new();
        pixel_cfg.insert(
            "display.biome".into(),
            Value::String("ancient-temple".into()),
        );
        let _ = guard.apply_config_map(&pixel_cfg)?;
    }

    let stop_mux = Arc::new(AtomicBool::new(false));
    let mux_handle = {
        let rt_ref = Arc::clone(&rt);
        let stop_ref = Arc::clone(&stop_mux);
        let sock = sock_path.clone();
        thread::spawn(move || run_owod_mux_loop(&sock, rt_ref, stop_ref))
    };

    thread::sleep(Duration::from_millis(100));

    // Trigger real UI actions: Buddy Picker select + equip hat + care feed + celebrate anim,
    // plus habitat_bubble pet trigger.
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        let mut amb = Map::new();
        amb.insert("quip".into(), json!("ready to pet!"));
        guard.shell_mut().apply_buddy_ambient(&amb, 1_000);
        let interactions = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("habitat_bubble".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("habitat_buddy".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_opt_neko".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_tab_hat".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_hat_crown".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_picker_hearts".into()),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("buddy_anim_celebrate".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        };
        let _ = guard.inject(&interactions)?;
    }

    let rpc_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < rpc_deadline {
        let count = recorded_calls.lock().map_err(|_| "calls lock")?.len();
        if count >= 5 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    let calls = recorded_calls.lock().map_err(|_| "calls lock")?.clone();
    assert!(
        calls
            .iter()
            .any(|(a, args)| a == "care"
                && args.get("action").and_then(Value::as_str) == Some("pet")),
        "clicking non-alert habitat_bubble must dispatch buddy.care pet"
    );
    assert!(
        calls.iter().any(|(a, args)| a == "select"
            && args.get("buddy_id").and_then(Value::as_str) == Some("neko")),
        "selecting buddy in Buddy Picker must dispatch buddy.select"
    );
    assert!(
        calls.iter().any(|(a, args)| a == "equip"
            && args.get("slot").and_then(Value::as_str) == Some("hat")
            && args.get("gear_id").and_then(Value::as_str) == Some("crown")),
        "equipping hat in Buddy Picker must dispatch buddy.equip"
    );
    let pet_calls = calls
        .iter()
        .filter(|(a, args)| {
            a == "care" && args.get("action").and_then(Value::as_str) == Some("pet")
        })
        .count();
    assert!(
        pet_calls >= 2,
        "clicking habitat_bubble and buddy_picker_hearts must both dispatch buddy.care pet (got {pet_calls})"
    );
    assert!(
        calls.iter().any(|(a, args)| a == "animate"
            && args.get("animation").and_then(Value::as_str) == Some("celebrate")),
        "clicking buddy_anim_celebrate must dispatch buddy.animate"
    );

    stop_mux.store(true, Ordering::SeqCst);
    buddy_stop.store(true, Ordering::SeqCst);
    let _ = mux_handle.join();
    let _ = buddy_handle.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_213_helper_brain_buddy_ask_over_owod_and_executes_workspace_actions() -> TestResult {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use owo_ctl::{
        read_frame, recv_stream_fd, wait_ready, write_frame, AbilityManifest, ClientIdentity,
        CommandSpec, CtlClient, Envelope, HelloParams, PeerRole, PollInterest, RegisterParams,
        Reversibility, RiskTier, StreamFdKind, UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
        PROTOCOL_NAME, PROTOCOL_VERSION,
    };
    use owo_mux::palette::PaletteDescriptor;
    use owo_mux::runtime_bridge::{encode_buddy_shell_action, run_owod_mux_loop};
    use owo_mux::shell::{
        BuddyAskPayload, BuddyShellAction, HelperBrainSelection, HelperWorkspaceAction,
    };
    use owo_mux::ChromeStyle;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    // 1. Verify exact buddy.ask RPC encoding matches owo-buddyd/src/service.rs.
    let (act, args) = encode_buddy_shell_action(&BuddyShellAction::Ask {
        request_id: 7,
        prompt: "make it cozy".into(),
        workspace_context: json!({
            "biome": "space",
            "mode": "fun",
            "active_buddy": "owo_bot",
            "sessions": ["main"]
        }),
    });
    assert_eq!(act, "ask");
    assert_eq!(
        args.get("prompt").and_then(Value::as_str),
        Some("make it cozy")
    );
    assert_eq!(
        args.get("workspace_context")
            .and_then(|v| v.get("biome"))
            .and_then(Value::as_str),
        Some("space")
    );

    // 2. End-to-end dispatch over real owod HubServer to mock `buddy` service handling `buddy.ask`.
    let tmp = make_temp_dir("owo-213-buddy-ask")?;
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let recorded_asks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let buddy_stop = Arc::new(AtomicBool::new(false));
    let buddy_ready = Arc::new(AtomicBool::new(false));
    let buddy_handle = {
        let sock = sock_path.clone();
        let asks = Arc::clone(&recorded_asks);
        let stop = Arc::clone(&buddy_stop);
        let ready = Arc::clone(&buddy_ready);
        thread::spawn(move || -> Result<(), String> {
            let mut client =
                CtlClient::connect(&sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
            let hello = HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: PROTOCOL_VERSION,
                spec_version: None,
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Product,
                client: ClientIdentity {
                    instance_id: "mock-buddyd-213".into(),
                    version: "2.0.0".into(),
                    pid: std::process::id(),
                    service_id: Some("buddy".into()),
                },
                capabilities: vec!["state".into()],
                features: vec![FEATURE_SCM_RIGHTS.into()],
                required_features: Vec::new(),
            };
            let _ = client.handshake(&hello).map_err(|e| e.to_string())?;
            let mut empty_obj = Map::new();
            empty_obj.insert("type".into(), Value::String("object".into()));
            let mk_cmd = |name: &str| CommandSpec {
                name: format!("buddy.{name}"),
                description: name.into(),
                input_schema: empty_obj.clone(),
                output_schema: empty_obj.clone(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            };
            let reg = RegisterParams {
                service_id: "buddy".into(),
                version: "2.0.0".into(),
                pid: std::process::id(),
                host_id: None,
                capabilities: vec!["commands".into(), "state".into(), "events".into()],
                abilities: AbilityManifest {
                    commands: vec![mk_cmd("ask"), mk_cmd("select"), mk_cmd("care")],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let reg_map = match serde_json::to_value(&reg).map_err(|e| e.to_string())? {
                Value::Object(m) => m,
                _ => return Err("serialize register failed".into()),
            };
            let _ = client
                .call("service.register", reg_map)
                .map_err(|e| e.to_string())?;
            ready.store(true, Ordering::SeqCst);

            let mut stream = client.into_inner();
            let raw_fd = stream.as_raw_fd();
            while !stop.load(Ordering::Relaxed) {
                match wait_ready(raw_fd, PollInterest::Readable, Duration::from_millis(25)) {
                    Ok(r) if r.readable || r.hangup => {}
                    Ok(_) => continue,
                    Err(_) => break,
                }
                let env = match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(e) => e,
                    Err(_) => break,
                };
                match env {
                    Envelope::Ping { ts_ms } => {
                        let _ =
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Envelope::Notify { method, .. } if method == "stream.open" => {
                        let mut tag = [0u8; 4];
                        let _ = recv_stream_fd(raw_fd, &mut tag, StreamFdKind::Shm);
                    }
                    Envelope::Req { id, method, params } => {
                        let res = if method == "service.call" {
                            let action = params
                                .get("action")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                            if action == "ask" {
                                if let Ok(mut guard) = asks.lock() {
                                    guard.push(arguments);
                                }
                                let mut out = Map::new();
                                out.insert(
                                    "reply".into(),
                                    Value::String(
                                        "OwO Bot: Summoning spooky Halloween pumpkins for you!"
                                            .into(),
                                    ),
                                );
                                out.insert("pose".into(), Value::String("excited".into()));
                                out.insert("quip".into(), Value::String("spooky vibes!".into()));
                                out.insert(
                                    "action".into(),
                                    json!({ "type": "set_biome", "biome": "halloween" }),
                                );
                                out.insert("brain_used".into(), Value::String("local_llm".into()));
                                out.insert("latency_ms".into(), json!(42));
                                out
                            } else {
                                let mut out = Map::new();
                                out.insert("ok".into(), Value::Bool(true));
                                out
                            }
                        } else {
                            Map::new()
                        };
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result: res },
                            MAX_FRAME_BYTES,
                        );
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while !buddy_ready.load(Ordering::SeqCst) && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        buddy_ready.load(Ordering::SeqCst),
        "mock buddy peer must register"
    );

    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        target,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?;
    let base_tokens = rt.shell().resolved_theme().tokens;
    for (id, short_label, label) in [
        ("halloween", "Halloween", "Halloween"),
        ("space", "Space", "Space"),
    ] {
        rt.shell_mut()
            .palette_registry_mut()
            .register_descriptor(PaletteDescriptor {
                id: id.into(),
                short_label: short_label.into(),
                label: label.into(),
                tag: "TEST PACK".into(),
                chrome_style: ChromeStyle::Pixel,
                slot_mode: owo_packs::SlotMode::Habitat,
                show_habitat: true,
                tokens: base_tokens,
                biome_art: None,
            });
    }
    let _ = rt.shell_mut().select_biome("space");

    // Simulate buddy.ambient announcing local_llm loaded -> Auto mode auto-selects BRAIN: BUDDY!
    let ambient_obj = json!({
        "brain": "local_llm",
        "model_loaded": true,
        "inference_device": "metal",
        "pose": "cozy"
    })
    .as_object()
    .cloned()
    .ok_or("ambient obj")?;
    rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, Some(&ambient_obj));
    assert_eq!(
        rt.shell().helper_brain_selection(),
        HelperBrainSelection::Auto
    );
    assert!(rt.shell().is_helper_brain_buddy_active());

    let shared_rt = Arc::new(Mutex::new(rt));
    let stop_mux = Arc::new(AtomicBool::new(false));
    let mux_handle = {
        let sock = sock_path.clone();
        let rt_ref = Arc::clone(&shared_rt);
        let stop = Arc::clone(&stop_mux);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_ref, stop))
    };

    thread::sleep(Duration::from_millis(150));

    // Open Helper, verify auto-selected BRAIN: BUDDY, submit unknown NL prompt.
    {
        let mut guard = shared_rt.lock().map_err(|_| "rt lock")?;
        let open_res = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Map::new(),
        })?;
        assert!(open_res.helper_modal_open);
        let (sc, _) = guard.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(
            sc.texts
                .iter()
                .find(|t| t.id == "helper_brain_txt")
                .map(|t| t.text.as_str()),
            Some("BRAIN: BUDDY")
        );

        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::Text {
                    text: "give me haunted pumpkin vibes".into(),
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        })?;
        assert!(guard.shell().is_helper_thinking());
    }

    // Wait for non-blocking buddy.ask RPC to complete and execute set_biome -> halloween.
    let done_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < done_deadline {
        let done = shared_rt.lock().ok().is_some_and(|g| {
            !g.shell().is_helper_thinking() && g.shell().active_biome_id() == "halloween"
        });
        if done {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    {
        let guard = shared_rt.lock().map_err(|_| "rt lock")?;
        assert!(
            !guard.shell().is_helper_thinking(),
            "buddy.ask response must clear thinking state"
        );
        assert_eq!(
            guard.shell().active_biome_id(),
            "halloween",
            "buddy.ask WorkspaceAction::SetBiome must switch biome to halloween"
        );
        assert_eq!(guard.shell().helper_bubble_text(), "spooky vibes!");
        assert_eq!(
            guard
                .shell()
                .left_rail()
                .habitat()
                .ambient()
                .pose
                .as_deref(),
            Some("excited")
        );
        assert!(
            guard
                .shell()
                .helper_lines()
                .iter()
                .any(|l| l.text.contains("Summoning spooky Halloween pumpkins")),
            "buddy.ask reply must appear in Helper log"
        );
    }

    let seen_asks = recorded_asks.lock().map_err(|_| "asks lock")?.clone();
    assert_eq!(seen_asks.len(), 1);
    assert_eq!(
        seen_asks[0].get("prompt").and_then(Value::as_str),
        Some("give me haunted pumpkin vibes")
    );
    assert_eq!(
        seen_asks[0]
            .get("workspace_context")
            .and_then(|v| v.get("biome"))
            .and_then(Value::as_str),
        Some("space")
    );

    // 3. Verify all remaining HelperWorkspaceAction variants execute directly in BoringShell.
    {
        let mut guard = shared_rt.lock().map_err(|_| "rt lock")?;
        let shell = guard.shell_mut();

        // select_buddy
        assert!(shell.apply_buddy_ask_response(
            900,
            Ok(BuddyAskPayload {
                reply: "Calling in neko!".into(),
                pose: "reacting".into(),
                quip: "hi neko!".into(),
                action: Some(HelperWorkspaceAction::SelectBuddy {
                    buddy_id: "neko".into(),
                }),
                brain_used: "local_llm".into(),
                latency_ms: 15,
            }),
            50_000,
        ));
        assert_eq!(shell.left_rail().habitat().helper_buddy_id(), "neko");
        assert_eq!(shell.helper_bubble_text(), "hi neko!");

        // show_tickets
        shell.right_panel_mut().is_open = false;
        assert!(shell.apply_buddy_ask_response(
            901,
            Ok(BuddyAskPayload {
                reply: "Tickets ready!".into(),
                pose: "reacting".into(),
                quip: "tickets open!".into(),
                action: Some(HelperWorkspaceAction::ShowTickets),
                brain_used: "code".into(),
                latency_ms: 2,
            }),
            50_100,
        ));
        assert!(shell.right_panel().is_open);
        assert_eq!(
            shell.right_panel().active_tab,
            owo_mux::right_panel::RightPanelTab::Tickets
        );

        // show_artifacts
        assert!(shell.apply_buddy_ask_response(
            902,
            Ok(BuddyAskPayload {
                reply: "Artifacts ready!".into(),
                pose: "reacting".into(),
                quip: "artifacts open!".into(),
                action: Some(HelperWorkspaceAction::ShowArtifacts),
                brain_used: "code".into(),
                latency_ms: 2,
            }),
            50_200,
        ));
        assert_eq!(
            shell.right_panel().active_tab,
            owo_mux::right_panel::RightPanelTab::Files
        );

        // care
        let _ = shell.take_buddy_actions();
        assert!(shell.apply_buddy_ask_response(
            903,
            Ok(BuddyAskPayload {
                reply: "Thanks for the snack!".into(),
                pose: "happy".into(),
                quip: "yum!".into(),
                action: Some(HelperWorkspaceAction::Care {
                    action: "feed".into(),
                }),
                brain_used: "local_llm".into(),
                latency_ms: 11,
            }),
            50_300,
        ));
        assert!(shell
            .take_buddy_actions()
            .iter()
            .any(|a| matches!(a, BuddyShellAction::Care { action } if action == "feed")));
        assert_eq!(shell.helper_bubble_text(), "yum!");

        // new_session
        let sess_before = shell.left_rail().sessions().len();
        assert!(shell.apply_buddy_ask_response(
            904,
            Ok(BuddyAskPayload {
                reply: "Opening a new shell!".into(),
                pose: "excited".into(),
                quip: "fresh tab!".into(),
                action: Some(HelperWorkspaceAction::NewSession),
                brain_used: "local_llm".into(),
                latency_ms: 9,
            }),
            50_400,
        ));
        assert_eq!(shell.left_rail().sessions().len(), sess_before + 1);

        // set_biome -> slate-dark (minimal chrome)
        assert!(shell.apply_buddy_ask_response(
            905,
            Ok(BuddyAskPayload {
                reply: "Focus mode armed.".into(),
                pose: "cozy".into(),
                quip: "minimal biome!".into(),
                action: Some(HelperWorkspaceAction::SetBiome {
                    biome: "slate-dark".into(),
                }),
                brain_used: "local_llm".into(),
                latency_ms: 8,
            }),
            50_500,
        ));
        assert_eq!(shell.chrome_style(), ChromeStyle::Minimal);
        assert_eq!(shell.active_biome_id(), "minimal");
        assert_eq!(shell.active_color_scheme(), "slate-dark");

        // open_settings
        assert!(shell.apply_buddy_ask_response(
            906,
            Ok(BuddyAskPayload {
                reply: "Opening Settings.".into(),
                pose: "reacting".into(),
                quip: "settings!".into(),
                action: Some(HelperWorkspaceAction::OpenSettings),
                brain_used: "local_llm".into(),
                latency_ms: 5,
            }),
            50_600,
        ));
        assert!(shell.settings().is_open);

        // launch_component (installed -> LaunchPlugin; uninstalled -> fail-closed error)
        shell.set_live_plugin_slots(vec![owo_mux::shell::LivePluginSlot {
            service_id: "speak".into(),
            display_name: "OwO Speak".into(),
            description: "Dictation".into(),
            launch_action: None,
            running: false,
            icon_key: None,
            surface_kind: None,
            start_without_launch_action: false,
        }]);
        let _ = shell.take_pty_actions();
        assert!(shell.apply_buddy_ask_response(
            907,
            Ok(BuddyAskPayload {
                reply: "Launching OwO Speak!".into(),
                pose: "excited".into(),
                quip: "speak up!".into(),
                action: Some(HelperWorkspaceAction::LaunchComponent {
                    service_id: "speak".into(),
                }),
                brain_used: "code".into(),
                latency_ms: 3,
            }),
            50_700,
        ));
        let launch_actions = shell.take_pty_actions();
        assert!(
            launch_actions.iter().any(|a| matches!(
                a,
                owo_mux::shell::PtyShellAction::LaunchPlugin { service_id, action: None }
                    if service_id == "speak"
            )),
            "expected LaunchPlugin(speak), got {launch_actions:?}"
        );

        // upsert_tile (create with script + icon + default, then partial edit preserving command)
        assert!(shell.apply_buddy_ask_response(
            908,
            Ok(BuddyAskPayload {
                reply: "Saving tile Deploy.".into(),
                pose: "excited".into(),
                quip: "tile saved!".into(),
                action: Some(HelperWorkspaceAction::UpsertTile {
                    id: None,
                    name: "Deploy".into(),
                    command: Some("./deploy.sh --env staging".into()),
                    args: Vec::new(),
                    setup_commands: vec!["export ENV=staging".into()],
                    icon: Some("gear".into()),
                    set_as_default: true,
                }),
                brain_used: "code".into(),
                latency_ms: 4,
            }),
            50_800,
        ));
        assert_eq!(shell.custom_session_presets().len(), 1);
        assert_eq!(shell.custom_session_presets()[0].id, "deploy");
        assert_eq!(shell.custom_session_presets()[0].command, "./deploy.sh");
        assert_eq!(
            shell.custom_session_presets()[0].args,
            vec!["--env", "staging"]
        );
        assert_eq!(
            shell.custom_session_presets()[0].icon.as_deref(),
            Some("gear")
        );
        assert_eq!(shell.default_session_preset(), Some("deploy"));

        // set_default_tile -> shell
        assert!(shell.apply_buddy_ask_response(
            909,
            Ok(BuddyAskPayload {
                reply: "Default set to shell.".into(),
                pose: "reacting".into(),
                quip: "default shell!".into(),
                action: Some(HelperWorkspaceAction::SetDefaultTile {
                    tile_id: "shell".into(),
                }),
                brain_used: "code".into(),
                latency_ms: 2,
            }),
            50_900,
        ));
        assert_eq!(shell.effective_default_session_preset(), "shell");
    }

    stop_mux.store(true, Ordering::SeqCst);
    buddy_stop.store(true, Ordering::SeqCst);
    let _ = mux_handle.join();
    let _ = buddy_handle.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_224_mux_buddy_reactions_prompt_output_actions_right_panel_and_owod_loop() -> TestResult {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use owo_buddyd::{
        run_owod_service_loop, BrainKind, BuddyService, BuddyServiceConfig, DiscoveredModel,
        InferenceDevice, LlmBackend,
    };
    use owo_ctl::{Clock, ConfigSetEntry, UptimeClock};
    use owo_mux::atlas_cache::BuddyPose;
    use owo_mux::live_data::{IssuesRefresh, LiveDataUpdate};
    use owo_mux::palette::PaletteDescriptor;
    use owo_mux::right_panel::TicketEntry;
    use owo_mux::runtime_bridge::{
        classify_pty_output_reaction, run_owod_mux_loop, write_owod_global_config,
    };
    use owo_mux::shell::{
        sanitize_mux_event_summary, MAX_MUX_PROMPT_SUMMARY_CHARS, MUX_OUTPUT_REACTION_COOLDOWN_MS,
    };
    use owo_mux::ChromeStyle;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    struct StaticAmbientBackend {
        loaded: bool,
        reply: String,
    }

    impl LlmBackend for StaticAmbientBackend {
        fn load(&mut self, _model: &DiscoveredModel) -> Result<InferenceDevice, String> {
            self.loaded = true;
            Ok(InferenceDevice::Metal)
        }
        fn unload(&mut self) {
            self.loaded = false;
        }
        fn is_loaded(&self) -> bool {
            self.loaded
        }
        fn device(&self) -> InferenceDevice {
            if self.loaded {
                InferenceDevice::Metal
            } else {
                InferenceDevice::None
            }
        }
        fn generate(
            &mut self,
            _prompt: &str,
            _max_tokens: usize,
            _deadline: std::time::Instant,
            _stop_on_json_close: bool,
        ) -> Result<String, String> {
            Ok(self.reply.clone())
        }
    }

    // 1. Secret redaction & <= 80 char cap on prompt summary.
    let redacted = sanitize_mux_event_summary(
        "cargo test OPENAI_API_KEY=sk-secret9876543210 ghp_abcdefghijklmnopqrstuvwxyz123456 extra words for length cap check",
        MAX_MUX_PROMPT_SUMMARY_CHARS,
    );
    assert!(!redacted.contains("sk-secret9876543210"));
    assert!(!redacted.contains("ghp_abcdefghijklmnopqrstuvwxyz123456"));
    assert!(redacted.chars().count() <= MAX_MUX_PROMPT_SUMMARY_CHARS);

    // 2. PTY output classifier (pass/error signals + error precedence).
    assert_eq!(
        classify_pty_output_reaction(&["test result: ok. 19 passed; 0 failed"]).map(|(t, _)| t),
        Some("mux.output_ok")
    );
    assert_eq!(
        classify_pty_output_reaction(&["Finished `dev` profile in 0.8s"]).map(|(t, _)| t),
        Some("mux.output_ok")
    );
    assert_eq!(
        classify_pty_output_reaction(&["test result: ok", "error[E0308]: mismatched types"])
            .map(|(t, _)| t),
        Some("mux.output_error")
    );

    // 3. Composer submit, live PTY output reactions (with 4s cooldown), workspace actions,
    //    ambient bubble protection on same-biome sync, and Right Panel live buddy pose/quip!
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new_live(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(PathBuf::from(".")),
    )?;
    let base_tokens = rt.shell().resolved_theme().tokens;
    rt.shell_mut()
        .palette_registry_mut()
        .register_descriptor(PaletteDescriptor {
            id: "halloween".into(),
            short_label: "Halloween".into(),
            label: "Halloween".into(),
            tag: "TEST PACK".into(),
            chrome_style: ChromeStyle::Pixel,
            slot_mode: owo_packs::SlotMode::Habitat,
            show_habitat: true,
            tokens: base_tokens,
            biome_art: None,
        });
    let _ = rt.shell_mut().take_mux_buddy_events();

    // 3a. Attach real UnixStream PTY pair and verify green pass -> 4s cooldown -> error output.
    // Under #321, Mux ONLY enqueues buddy events (never synthesizes local pose/bubble).
    let (mut pty_writer, pty_reader) = UnixStream::pair()?;
    let active_sid = rt.shell().left_rail().active_session_id().to_owned();
    rt.attach_live_pty_for_session(&active_sid, active_sid.clone(), pty_reader)?;

    pty_writer.write_all(b"running 4 tests\r\ntest result: ok. 4 passed; 0 failed\r\n")?;
    pty_writer.flush()?;
    thread::sleep(Duration::from_millis(15));
    let _ = rt.poll_active_terminal()?;
    let ok_events = rt.shell_mut().take_mux_buddy_events();
    assert!(
        ok_events.iter().any(|e| e.topic == "mux.output_ok"),
        "green PTY output must emit mux.output_ok"
    );
    assert!(
        rt.shell().left_rail().habitat().bubble().text.is_none(),
        "Mux must not synthesize local bubble on mux.output_ok"
    );

    // Within 4s cooldown, rapid error line is rate-limited.
    clock.advance(Duration::from_millis(1_000));
    pty_writer.write_all(b"error[E0425]: cannot find value\r\n")?;
    pty_writer.flush()?;
    thread::sleep(Duration::from_millis(15));
    let _ = rt.poll_active_terminal()?;
    assert!(
        rt.shell_mut().take_mux_buddy_events().is_empty(),
        "output reactions must respect 4s per-session rate limit"
    );

    // Advance >= 4s -> error line emits mux.output_error without synthesizing local bubble.
    clock.advance(Duration::from_millis(MUX_OUTPUT_REACTION_COOLDOWN_MS));
    pty_writer.write_all(b"error[E0308]: mismatched types\r\n")?;
    pty_writer.flush()?;
    thread::sleep(Duration::from_millis(15));
    let _ = rt.poll_active_terminal()?;
    let err_events = rt.shell_mut().take_mux_buddy_events();
    assert!(
        err_events.iter().any(|e| e.topic == "mux.output_error"),
        "error PTY output after cooldown must emit mux.output_error"
    );
    assert!(
        rt.shell().left_rail().habitat().bubble().text.is_none(),
        "Mux must not synthesize local bubble on mux.output_error"
    );

    // 3b. Right Panel mirrors buddyd's published pose and quip once buddy.ambient arrives.
    let mut err_amb = Map::new();
    err_amb.insert("pose".into(), json!("alarmed"));
    err_amb.insert("animation".into(), json!("alarmed"));
    err_amb.insert("quip".into(), json!("uh oh — check that error!"));
    rt.shell_mut().apply_buddy_ambient(&err_amb, clock.now_ms());
    rt.shell_mut().right_panel_mut().is_open = true;
    let _ = rt
        .shell_mut()
        .build_scene(1_440, 900, 1.0, clock.now_ms())?;
    assert_eq!(rt.shell().right_panel().buddy_pose, BuddyPose::Alarmed);
    assert_eq!(
        rt.shell().right_panel().buddy_quip.as_deref(),
        Some("uh oh — check that error!")
    );

    // 3d. Biome switch emits mux.biome_changed; same-biome sync preserves fresh buddy.ambient quip!
    assert!(rt.shell_mut().select_biome("halloween"));
    assert!(rt
        .shell_mut()
        .take_mux_buddy_events()
        .iter()
        .any(|e| e.topic == "mux.biome_changed" && e.biome.as_deref() == Some("halloween")));
    let mut amb_obj = Map::new();
    amb_obj.insert("pose".into(), json!("happy"));
    amb_obj.insert("animation".into(), json!("celebrate"));
    amb_obj.insert("quip".into(), json!("spooky green build!"));
    rt.shell_mut().apply_buddy_ambient(&amb_obj, clock.now_ms());
    // Re-selecting same biome (e.g. config sync) must NOT overwrite live ambient quip!
    assert!(rt.shell_mut().select_biome("halloween"));
    assert_eq!(
        rt.shell().left_rail().habitat().bubble().text.as_deref(),
        Some("spooky green build!")
    );

    // 3e. Ticket done transition queues mux.ticket_done and pulses happy/Waving.
    let cwd = PathBuf::from(".");
    rt.apply_live_data_update(LiveDataUpdate::GithubIssues {
        cwd: cwd.clone(),
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#224".into(),
                title: "Buddy reacts live".into(),
                status: "in_progress".into(),
                repo: "OwO-Workshop/owo-core-v2".into(),
                body: String::new(),
                labels: Vec::new(),
                url: None,
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 100,
    });
    let _ = rt.shell_mut().take_mux_buddy_events();
    rt.apply_live_data_update(LiveDataUpdate::GithubIssues {
        cwd,
        refresh: IssuesRefresh {
            tickets: vec![TicketEntry {
                id: "#224".into(),
                title: "Buddy reacts live".into(),
                status: "done".into(),
                repo: "OwO-Workshop/owo-core-v2".into(),
                body: String::new(),
                labels: Vec::new(),
                url: None,
            }],
            empty_message: String::new(),
        },
        updated_unix_ms: 200,
    });
    assert!(
        rt.shell_mut()
            .take_mux_buddy_events()
            .iter()
            .any(|e| e.topic == "mux.ticket_done"),
        "ticket transitioning to done must queue mux.ticket_done"
    );

    // 4. Full 3-way end-to-end loop: owo-mux <-> owod HubServer <-> owo-buddyd (with LocalLlm worker).
    let tmp = make_temp_dir("owo-224-e2e-loop")?;
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;
    let _ = write_owod_global_config(
        &sock_path,
        "owo-224-seed",
        vec![
            ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("ancient-temple"),
                extra: Map::new(),
            },
            ConfigSetEntry {
                key: "buddy.brain".into(),
                value: json!("local_llm"),
                extra: Map::new(),
            },
        ],
    )?;

    let buddy_root = tmp.join("buddy");
    let models_dir = buddy_root.join("models");
    fs::create_dir_all(&models_dir)?;
    fs::write(models_dir.join("qwen2.5-1.5b.gguf"), b"GGUFtestweights")?;
    fs::write(models_dir.join("tokenizer.json"), b"{}")?;

    let buddy_clock = Arc::new(UptimeClock::new());
    let mut bcfg = BuddyServiceConfig::new(buddy_root);
    bcfg.display_biome = "ancient-temple".to_owned();
    bcfg.buddy_enabled = true;
    bcfg.initial_brain = BrainKind::LocalLlm;
    let (mut bsvc, _) = BuddyService::new_manual(bcfg, buddy_clock)?;
    bsvc.set_llm_backend(Box::new(StaticAmbientBackend {
        loaded: false,
        reply: "live metal reaction!".to_owned(),
    }));
    for _ in 0..40 {
        if bsvc.status().model_loaded {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(bsvc.status().model_loaded);

    let shared_buddy = Arc::new(Mutex::new(bsvc));
    let stop_buddy = Arc::new(AtomicBool::new(false));
    let buddy_handle = {
        let sock = sock_path.clone();
        let svc = Arc::clone(&shared_buddy);
        let stop = Arc::clone(&stop_buddy);
        thread::spawn(move || run_owod_service_loop(&sock, svc, stop))
    };

    let mut mux_rt = MuxRuntime::new_live(
        ManualClock::new(20_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?;
    common::load_shipped_packs_into_shell(mux_rt.shell_mut());
    mux_rt.shell_mut().apply_biome_from_config("ancient-temple");
    mux_rt.shell_mut().right_panel_mut().is_open = true;
    let shared_mux = Arc::new(Mutex::new(mux_rt));
    let stop_mux = Arc::new(AtomicBool::new(false));
    let mux_handle = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&shared_mux);
        let stop = Arc::clone(&stop_mux);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, stop))
    };

    // Wait briefly for both daemons to register and exchange initial state.
    thread::sleep(Duration::from_millis(180));

    // Queue a prompt submission inside owo-mux -> flows over owod.sock -> owo-buddyd ->
    // LlmWorker -> state.publish("buddy.ambient") -> state.delta back to owo-mux!
    {
        let mut guard = shared_mux.lock().map_err(|_| "mux lock")?;
        guard.shell_mut().queue_mux_buddy_event(
            "mux.prompt_submitted",
            "cargo test --workspace",
            None,
            None,
            20_500,
        );
    }

    let mut got_live_llm_quip = false;
    for _ in 0..80 {
        {
            let mut guard = shared_mux.lock().map_err(|_| "mux lock")?;
            let (scene, _) = guard.shell_mut().build_scene(1_440, 900, 1.0, 21_000)?;
            let bubble_ok = scene
                .texts
                .iter()
                .any(|t| t.id == "habitat_bubble_text" && t.text == "live metal reaction!");
            let right_ok = guard
                .shell()
                .right_panel()
                .buddy_quip
                .as_deref()
                .is_some_and(|q| q.contains("live metal reaction!"));
            if bubble_ok && right_ok {
                got_live_llm_quip = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        got_live_llm_quip,
        "end-to-end mux -> owod -> buddyd (LlmWorker) -> buddy.ambient -> mux bubble & right panel loop must succeed"
    );

    stop_mux.store(true, Ordering::SeqCst);
    stop_buddy.store(true, Ordering::SeqCst);
    let _ = mux_handle.join();
    let _ = buddy_handle.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_230_mux_session_next_and_prev_rpc_over_hub_server(
) -> Result<(), Box<dyn std::error::Error>> {
    use owo_ctl::{
        ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, FEATURE_SCM_RIGHTS,
        MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
        PROTOCOL_VERSION_STR,
    };
    use owo_mux::clock::UptimeClock;
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let tmp = make_temp_dir("owo-230-mux-rpc")?;
    let sock_path = tmp.join("owod.sock");
    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;

    let mut server = HubServer::bind(
        &sock_path,
        MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?,
    )?;

    let mux_rt = MuxRuntime::new(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(tmp.clone());

    let session_ids: Vec<String> = mux_rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .map(|s| s.id.clone())
        .collect();
    assert!(session_ids.len() >= 3);
    let initial_id = mux_rt.shell().left_rail().active_session_id().to_owned();
    let initial_idx = session_ids
        .iter()
        .position(|id| id == &initial_id)
        .ok_or("initial session missing")?;
    let expected_next = session_ids[(initial_idx + 1) % session_ids.len()].clone();
    let expected_after_two = session_ids[(initial_idx + 2) % session_ids.len()].clone();

    // Ensure session_next/session_prev work cleanly over HubServer regardless of focus.
    let shared_mux = Arc::new(Mutex::new(mux_rt));
    let stop_mux = Arc::new(AtomicBool::new(false));
    let mux_handle = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&shared_mux);
        let stop = Arc::clone(&stop_mux);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, stop))
    };

    let mut macros_client = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )?;
    let _ = macros_client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            instance_id: "owo-macros-230".into(),
        },
        capabilities: vec!["service.discover".into(), "service.call".into()],
        features: vec![FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;

    // Wait until `mux` is registered in `owod` and advertises `mux.session_next` & `mux.session_prev`.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut advertised = false;
    while Instant::now() < deadline {
        if let Ok(disc) = macros_client.call("service.discover", Map::new()) {
            let has_both = disc
                .get("products")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|s| s.get("service_id").and_then(Value::as_str) == Some("mux"))
                .any(|s| {
                    let cmds = s
                        .get("abilities")
                        .and_then(|a| a.get("commands"))
                        .and_then(Value::as_array);
                    cmds.is_some_and(|list| {
                        let has_next = list.iter().any(|c| {
                            c.get("name").and_then(Value::as_str) == Some("mux.session_next")
                        });
                        let has_prev = list.iter().any(|c| {
                            c.get("name").and_then(Value::as_str) == Some("mux.session_prev")
                        });
                        has_next && has_prev
                    })
                });
            if has_both {
                advertised = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        advertised,
        "owod service.discover must advertise mux.session_next and mux.session_prev"
    );

    let call_mux = |client: &mut CtlClient<UnixStream>, action: &str| {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String("mux".into()));
        params.insert("action".into(), Value::String(action.into()));
        params.insert("arguments".into(), Value::Object(Map::new()));
        client.call("service.call", params)
    };

    let res1 = call_mux(&mut macros_client, "session_next")?;
    assert_eq!(res1.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        res1.get("active_session_id").and_then(Value::as_str),
        Some(expected_next.as_str())
    );

    let res2 = call_mux(&mut macros_client, "session_next")?;
    assert_eq!(res2.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        res2.get("active_session_id").and_then(Value::as_str),
        Some(expected_after_two.as_str())
    );

    let res3 = call_mux(&mut macros_client, "session_prev")?;
    assert_eq!(res3.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        res3.get("active_session_id").and_then(Value::as_str),
        Some(expected_next.as_str())
    );

    {
        let guard = shared_mux.lock().map_err(|_| "mux lock")?;
        assert_eq!(guard.shell().left_rail().active_session_id(), expected_next);
        assert_eq!(guard.shell().terminal().session_id(), expected_next);
    }

    stop_mux.store(true, Ordering::SeqCst);
    let _ = mux_handle.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn issue_231_live_agy_session_ctx_5h_7d_pace_monitor_and_shell_isolation() -> TestResult {
    use owo_ctl::agent_profile::{
        parse_agy_usage_json, parse_rfc3339_unix_ms, ProviderQuotaReading,
    };
    use owo_mux::live_data::{
        map_ptyd_sessions, parse_ps_table, probe_sessions_agent_telemetry_with_ps,
        SessionPollTarget,
    };

    let tmp = make_temp_dir("issue-231-live-agy")?;
    let conv_id = "conv-live-agy-231";
    let agy_log = tmp
        .join(".gemini/antigravity-cli/brain")
        .join(conv_id)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(agy_log.parent().ok_or("agy log parent")?)?;
    // 104,858 / 524,288 (`gemini-4-neon-high`) = 20% CTX.
    fs::write(
        &agy_log,
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":60000,\"cache_read_tokens\":44858}\n",
    )?;

    let mut runtime = MuxRuntime::new_live(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?;

    // 1. Hydrate two live `owo-ptyd` sessions (older `owo-ptyd` simulating PID 17595 running
    //    `agy` inside `/bin/zsh`, plus a plain `/bin/zsh` shell session on PID 17600).
    let ptyd_list = json!({
        "sessions": [
            {
                "live": true,
                "child_pid": 17595,
                "link_state": "connected",
                "agent_profile": "generic_shell",
                "session": {
                    "session_id": "pty-agy-1",
                    "title": "agy-work",
                    "host_id": "local",
                    "command": "/bin/zsh",
                    "cwd": tmp.to_string_lossy()
                }
            },
            {
                "live": true,
                "child_pid": 17600,
                "link_state": "connected",
                "agent_profile": "generic_shell",
                "session": {
                    "session_id": "pty-shell-2",
                    "title": "plain-shell",
                    "host_id": "local",
                    "command": "/bin/zsh",
                    "cwd": tmp.to_string_lossy()
                }
            }
        ]
    });
    let ptyd_map = ptyd_list.as_object().ok_or("ptyd object")?;
    let parsed_metas = map_ptyd_sessions(ptyd_map, "macbook");
    assert_eq!(parsed_metas.len(), 2);
    assert_eq!(parsed_metas[0].child_pid, Some(17595));
    assert_eq!(parsed_metas[0].command.as_deref(), Some("/bin/zsh"));
    assert!(runtime.apply_live_ptyd_sessions(ptyd_map));

    // 2. Descendant `ps` unwrap detects `agy --resume conv-live-agy-231` under PID 17595 and
    //    reads Layer B bounded transcript CTX (20%), while PID 17600 stays `generic_shell`.
    let ps_stdout = format!(
        "17595 1 /bin/zsh\n17596 17595 /usr/local/bin/agy --resume {conv_id}\n17600 1 /bin/zsh\n"
    );
    let procs = parse_ps_table(&ps_stdout);
    let targets: Vec<SessionPollTarget> = parsed_metas
        .iter()
        .map(|m| SessionPollTarget {
            session_id: m.session_id.clone(),
            child_pid: m.child_pid,
            cwd: m.cwd.clone(),
            command: m.command.clone(),
            agent_profile: m.agent_profile.clone(),
            explicit_telemetry_active: false,
        })
        .collect();
    let now_ms = parse_rfc3339_unix_ms("2026-12-16T16:12:42Z").ok_or("timestamp")?;
    for upd in
        probe_sessions_agent_telemetry_with_ps(&targets, &procs, Some(&tmp), None, None, now_ms)
    {
        runtime.apply_live_data_update(upd);
    }

    // 3. Apply read-only `agy usage --json` quota reading (5H=12%, 7D=29%, PACE=+21%).
    let agy_usage = r#"{
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.71,"reset_time":"2026-12-20T04:12:42Z"},
                            {"id":"gemini-5h","window":"5h","remaining_fraction":0.88,"reset_time":"2026-12-16T19:12:42Z"}
                        ]
                    }
                ]
            }
        }
    }"#;
    let quota = parse_agy_usage_json(agy_usage, now_ms).ok_or("agy quota")?;
    runtime.apply_live_data_update(LiveDataUpdate::ProviderQuota(quota));

    // 4. Open `⌘M` System Monitor on active `agy` session and verify both bottom bar AND Monitor!
    runtime.shell_mut().monitor_wire_mut().on_cmd_m(false);
    let (scene_agy, _) = runtime.build_scene(1_440, 900, 1.0)?;
    let bar_labels: Vec<&str> = scene_agy
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        bar_labels,
        vec!["CTX", "5H", "7D", "PACE", "CPU", "RAM", "SSD"]
    );
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_ctx" && t.text == "20%"));
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_5h" && t.text == "12%"));
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_7d" && t.text == "29%"));
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_pace" && t.text == "+21%"));

    let mon_labels: Vec<&str> = scene_agy
        .texts
        .iter()
        .filter(|t| t.id.starts_with("monitor_pace_lbl_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(mon_labels, vec!["CTX", "5H PACE", "7D PACE", "PACE"]);
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "monitor_pace_pct_0" && t.text == "20%"));
    assert!(scene_agy
        .texts
        .iter()
        .any(|t| t.id == "monitor_pace_pct_3" && t.text == "+21%"));

    // 5. Authoritative `auth:quota` StateTable overrides CLI fallback cleanly.
    let auth_quota_payload = json!({
        "providers": {
            "agy": ProviderQuotaReading {
                provider: "agy".into(),
                five_h_pct: Some(15),
                seven_d_pct: Some(33),
                pace_delta_pct: Some(17),
                five_h_resets_at_unix_ms: None,
                seven_d_resets_at_unix_ms: None,
                five_h_reset_label: Some("reset 2h 0m".into()),
                seven_d_reset_label: Some("reset 3d 12h".into()),
                updated_unix_ms: now_ms,
            }
        }
    });
    runtime.apply_state_delta(Some("auth"), "quota", false, auth_quota_payload.as_object());
    let (scene_auth_override, _) = runtime.build_scene(1_440, 900, 1.0)?;
    assert!(scene_auth_override
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_5h" && t.text == "15%"));
    assert!(scene_auth_override
        .texts
        .iter()
        .any(|t| t.id == "telemetry_value_pace" && t.text == "+17%"));

    // 6. Switching to the plain shell session strictly omits CTX/5H/7D/PACE on BOTH bottom bar
    //    and `⌘M` System Monitor (zero cross-provider or shell leakage!).
    let _ = runtime.shell_mut().cycle_session(1);
    let (scene_shell, _) = runtime.build_scene(1_440, 900, 1.0)?;
    let shell_bar_labels: Vec<&str> = scene_shell
        .texts
        .iter()
        .filter(|t| t.id.starts_with("telemetry_label_"))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(shell_bar_labels, vec!["CPU", "RAM", "SSD"]);
    assert!(!scene_shell.quads.iter().any(|q| q.id == "monitor_pace_sec"));
    assert!(
        !runtime
            .shell()
            .monitor_wire()
            .snapshot()
            .has_agent_telemetry
    );

    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_243_helper_agent_prompt_lists_real_owo_ptyd_commands() {
    let req = HelperAgentRequest {
        request_id: 243,
        prompt: "rename all my sessions and summarize them".to_owned(),
        cwd: PathBuf::from("workspace/demo"),
        workspace_summary: "mode=fun biome=ancient-temple sessions=2".to_owned(),
    };
    let formatted = format_helper_agent_prompt(&req);
    assert!(
        !formatted.contains("owo pty list"),
        "helper prompt must not reference invalid 'owo pty list'"
    );
    for cmd in [
        "owo ptyd session_list",
        "owo ptyd session_rename",
        "owo ptyd session_close",
        "owo ptyd session_scrollback --strip-ansi true",
        "owo ptyd session_create",
        "owo ptyd session_move",
        "owo ptyd folder_create",
        "owo ptyd folder_rename",
        "owo ptyd folder_delete",
        "owo ptyd folder_list",
    ] {
        assert!(
            formatted.contains(cmd),
            "helper prompt missing real command: {cmd}"
        );
    }
}

#[test]
fn ticket_243_ui_session_and_folder_crud_emits_exact_ptyd_actions() -> TestResult {
    use owo_ctl::Clock;

    let clock = ManualClock::new(20_000);
    let mut shell = BoringShell::with_v16_live_workspace(None, Some("my-mac".into()));
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.take_pty_actions();

    let s1 = shell.left_rail().active_session_id().to_owned();

    // 1. Inline session rename commit -> PtyShellAction::RenameSession.
    assert!(shell.left_rail_mut().start_rename_session(&s1));
    shell.left_rail_mut().set_inline_rename_draft("butt 1");
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let rename_actions = shell.take_pty_actions();
    assert!(
        rename_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::RenameSession { session_id: sid, title }
                if sid == &s1 && title == "butt 1"
        )),
        "inline session rename must emit PtyShellAction::RenameSession"
    );

    // 2. Cmd+Shift+N -> PtyShellAction::CreateFolder, then Enter inline rename -> RenameFolder.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let create_folder_actions = shell.take_pty_actions();
    let created_folder_id = create_folder_actions
        .iter()
        .find_map(|a| match a {
            PtyShellAction::CreateFolder { folder_id, .. } => Some(folder_id.clone()),
            _ => None,
        })
        .ok_or("Cmd+Shift+N must emit PtyShellAction::CreateFolder")?;

    shell.left_rail_mut().set_inline_rename_draft("Backend");
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let rename_folder_actions = shell.take_pty_actions();
    assert!(
        rename_folder_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::RenameFolder { folder_id, name }
                if folder_id == &created_folder_id && name == "Backend"
        )),
        "inline folder rename must emit PtyShellAction::RenameFolder with stable folder_id"
    );

    // 3. Context menu NewSessionInFolder -> CreateSession with folder_id: Some(created_folder_id).
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("right".into()),
                    count: 1,
                    target_id: Some(format!("folder_hdr_{created_folder_id}")),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("ctx_menu_folder_new_session".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let new_in_folder_actions = shell.take_pty_actions();
    let s2 = new_in_folder_actions
        .iter()
        .find_map(|a| match a {
            PtyShellAction::CreateSession {
                session_id: sid,
                folder_id: Some(fid),
                ..
            } if fid == &created_folder_id => Some(sid.clone()),
            _ => None,
        })
        .ok_or("NewSessionInFolder must emit CreateSession with folder_id")?;

    // 4. Context menu UngroupSession on sole session in folder -> MoveSession(None) + DeleteFolder (auto-dissolve!).
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("right".into()),
                    count: 1,
                    target_id: Some(format!("session_tile_{s2}")),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("ctx_menu_ungroup_session".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let ungroup_actions = shell.take_pty_actions();
    assert!(
        ungroup_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::MoveSession {
                session_id: sid,
                folder_id: None
            } if sid == &s2
        )),
        "UngroupSession must emit MoveSession(None)"
    );
    assert!(
        ungroup_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::DeleteFolder { folder_id } if folder_id == &created_folder_id
        )),
        "auto-dissolving an emptied folder must emit DeleteFolder"
    );

    // 5. Drag-drop stack one ungrouped tile onto another -> CreateFolder + 2x MoveSession!
    let (_scene, rects) = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let r1 = rects
        .iter()
        .find(|r| r.id == format!("session_tile_{s1}"))
        .ok_or("missing s1 tile rect")?;
    let r2 = rects
        .iter()
        .find(|r| r.id == format!("session_tile_{s2}"))
        .ok_or("missing s2 tile rect")?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerDown {
                    x: r2.x + r2.width * 0.5,
                    y: r2.y + r2.height * 0.5,
                    button: Some("left".into()),
                    target_id: None,
                },
                InjectEvent::PointerMove {
                    x: r1.x + r1.width * 0.5,
                    y: r1.y + r1.height * 0.5,
                },
                InjectEvent::PointerUp {
                    x: r1.x + r1.width * 0.5,
                    y: r1.y + r1.height * 0.5,
                    button: Some("left".into()),
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let drop_actions = shell.take_pty_actions();
    let stacked_fid = drop_actions
        .iter()
        .find_map(|a| match a {
            PtyShellAction::CreateFolder { folder_id, .. } => Some(folder_id.clone()),
            _ => None,
        })
        .ok_or("stacking two tiles must emit CreateFolder")?;
    assert!(
        drop_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::MoveSession {
                session_id: sid,
                folder_id: Some(fid)
            } if sid == &s1 && fid == &stacked_fid
        )),
        "stacking tiles must emit MoveSession for target tile"
    );
    assert!(
        drop_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::MoveSession {
                session_id: sid,
                folder_id: Some(fid)
            } if sid == &s2 && fid == &stacked_fid
        )),
        "stacking tiles must emit MoveSession for dragged tile"
    );
    // Cancel inline rename of newly stacked folder, then delete folder via context menu -> DeleteFolder.
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "escape".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: Map::new(),
        },
        &clock,
    )?;
    let _ = shell.build_scene(1_440, 900, 1.0, clock.now_ms())?;
    let _ = shell.inject_batch(
        &InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("right".into()),
                    count: 1,
                    target_id: Some(format!("folder_hdr_{stacked_fid}")),
                    meta: false,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("ctx_menu_folder_delete".into()),
                    meta: false,
                },
            ],
            extra: Map::new(),
        },
        &clock,
    )?;
    let del_actions = shell.take_pty_actions();
    assert!(
        del_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::DeleteFolder { folder_id } if folder_id == &stacked_fid
        )),
        "DeleteFolder context action must emit PtyShellAction::DeleteFolder"
    );
    Ok(())
}

#[test]
fn ticket_243_ptyd_authoritative_sync_beats_persisted_workspace_and_prev_names() -> TestResult {
    use owo_mux::px_icon::{BuddyAccessory, BuddyHat};

    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(30_000),
        target,
        MockAudioBackend::new(),
        None,
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());

    // Seed stale PersistedMuxWorkspace with conflicting names/folders plus UI presentation metadata.
    let _ = rt.apply_config_map(
        json!({
            "mux.workspace": {
                "version": 1,
                "active_session_id": "s-1",
                "folders": [
                    { "id": "f-ops", "name": "Stale Ops Name", "collapsed": true },
                    { "id": "f-gone", "name": "Deleted Folder", "collapsed": false }
                ],
                "sessions": [
                    {
                        "session_id": "s-1",
                        "name": "stale-local-title",
                        "folder": "f-gone",
                        "buddy_id": "pincer",
                        "hat": "crown",
                        "accessory": "scarf"
                    },
                    {
                        "session_id": "s-2",
                        "name": "also-stale",
                        "folder": "f-ops",
                        "buddy_id": "neko"
                    }
                ]
            }
        })
        .as_object()
        .ok_or("cfg obj")?,
    )?;

    // Apply authoritative ptyd.folder_list and ptyd.session_list.
    rt.apply_live_ptyd_folders(
        json!({
            "folders": [
                { "folder_id": "f-ops", "name": "Ops Live", "sort_order": 0 }
            ]
        })
        .as_object()
        .ok_or("folders obj")?,
    );
    assert!(rt.apply_live_ptyd_sessions(
        json!({
            "sessions": [
                {
                    "live": true,
                    "link_state": "connected",
                    "session": {
                        "session_id": "s-1",
                        "title": "butt 1",
                        "folder_id": "f-ops",
                        "host_id": "local",
                        "cwd": "/tmp"
                    }
                },
                {
                    "live": true,
                    "link_state": "connected",
                    "session": {
                        "session_id": "s-2",
                        "title": "butt 2",
                        "folder_id": null,
                        "host_id": "local",
                        "cwd": "/tmp"
                    }
                }
            ]
        })
        .as_object()
        .ok_or("sessions obj")?,
    ));

    // ptyd titles & folder assignments win authoritatively; UI presentation (collapsed, buddy) preserved!
    assert_eq!(rt.shell().left_rail().folders().len(), 1);
    let f = &rt.shell().left_rail().folders()[0];
    assert_eq!(f.id, "f-ops");
    assert_eq!(f.name, "Ops Live");
    assert!(
        f.collapsed,
        "collapsed UI state must be preserved by folder_id"
    );

    let s1 = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-1")
        .ok_or("missing s-1")?;
    assert_eq!(s1.name, "butt 1");
    assert_eq!(s1.folder_id(), Some("f-ops"));
    assert_eq!(s1.buddy_id, "pincer");
    assert_eq!(s1.hat, BuddyHat::Crown);
    assert_eq!(s1.accessory, BuddyAccessory::Scarf);

    let s2 = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-2")
        .ok_or("missing s-2")?;
    assert_eq!(s2.name, "butt 2");
    assert_eq!(
        s2.folder_id(),
        None,
        "folder_id=null must ungroup session and never resurrect stale local folder"
    );

    // Subsequent external ptyd rename + ungroup + folder_delete must NOT be clobbered by prev.name/folder.
    rt.apply_live_ptyd_folders(
        json!({ "folders": [] })
            .as_object()
            .ok_or("empty folders")?,
    );
    assert!(rt.apply_live_ptyd_sessions(
        json!({
            "sessions": [
                {
                    "live": true,
                    "link_state": "connected",
                    "session": {
                        "session_id": "s-1",
                        "title": "butt 99",
                        "folder_id": null,
                        "host_id": "local",
                        "cwd": "/tmp"
                    }
                }
            ]
        })
        .as_object()
        .ok_or("updated sessions")?,
    ));
    assert!(rt.shell().left_rail().folders().is_empty());
    assert_eq!(rt.shell().left_rail().sessions().len(), 1);
    assert_eq!(rt.shell().left_rail().sessions()[0].name, "butt 99");
    assert_eq!(rt.shell().left_rail().sessions()[0].folder_id(), None);

    // External close of ALL sessions empties left_rail and detaches terminal.
    assert!(!rt.apply_live_ptyd_sessions(
        json!({ "sessions": [] })
            .as_object()
            .ok_or("zero sessions")?,
    ));
    assert!(rt.shell().left_rail().sessions().is_empty());
    assert!(rt.shell().left_rail().active_session_id().is_empty());
    assert!(!rt.shell().terminal().is_attached());
    assert!(rt.live_pty_session_id().is_none());
    Ok(())
}

#[test]
fn ticket_243_e2e_external_rename_folder_sync_and_close_all_never_respawns_zsh() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    use owo_ctl::{
        ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, UptimeClock,
        FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
        PROTOCOL_VERSION_STR,
    };
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};

    let tmp = make_temp_dir("owo-243-e2e")?;
    let sock_path = tmp.join("owod.sock");

    let hub_dir = tmp.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let hub = MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let ptyd_service = PtydService::open(PtydConfig::in_dir(&tmp.join("ptyd")))?;
    let mut ptyd_daemon = PtydDaemon::start(sock_path.clone(), ptyd_service)?;
    let ptyd_deadline = Instant::now() + Duration::from_secs(5);
    while !ptyd_daemon.is_connected() && Instant::now() < ptyd_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(ptyd_daemon.is_connected(), "ptyd must connect to hub");

    let target = MetalOffscreenTarget::new()?;
    let rt = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            target,
            MockAudioBackend::new(),
            Some(tmp.clone()),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let mux_loop = {
        let sock = sock_path.clone();
        let rt_c = Arc::clone(&rt);
        let stop_c = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt_c, stop_c))
    };

    // 1. Wait for cold-boot initial PTY session to attach once.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut initial_sid = String::new();
    while Instant::now() < deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().terminal().is_attached() && guard.live_pty_session_id().is_some() {
                initial_sid = guard.shell().left_rail().active_session_id().to_owned();
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !initial_sid.is_empty(),
        "initial live PTY must attach on cold boot"
    );

    // 2. Connect an external agent client and mutate sessions/folders via `ptyd.*`.
    let mut agent = CtlClient::connect_with_policy(
        &sock_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )?;
    let _ = agent.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            instance_id: "owo-243-agent".into(),
        },
        capabilities: Vec::new(),
        features: vec![FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;

    let call_ptyd = |client: &mut CtlClient<UnixStream>,
                     action: &str,
                     args: Value|
     -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
        let mut p = Map::new();
        p.insert("service_id".into(), json!("ptyd"));
        p.insert("action".into(), json!(action));
        p.insert("arguments".into(), args);
        Ok(client.call("service.call", p)?)
    };

    let _ = call_ptyd(
        &mut agent,
        "session_rename",
        json!({ "session_id": initial_sid, "title": "butt 1" }),
    )?;
    let created_f = call_ptyd(&mut agent, "folder_create", json!({ "name": "Ops" }))?;
    let fid = created_f
        .get("folder_id")
        .and_then(Value::as_str)
        .ok_or("missing created folder_id")?
        .to_owned();
    let _ = call_ptyd(
        &mut agent,
        "session_move",
        json!({ "session_id": initial_sid, "folder_id": fid }),
    )?;
    let _ = call_ptyd(
        &mut agent,
        "folder_rename",
        json!({ "folder_id": fid, "name": "Ops Prime" }),
    )?;

    // Wait for Mux to live-sync both session rename and folder rename via ptyd.*.changed events!
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    let mut synced_rename = false;
    while Instant::now() < sync_deadline {
        if let Ok(guard) = rt.lock() {
            let has_sess = guard.shell().left_rail().sessions().iter().any(|s| {
                s.id == initial_sid && s.name == "butt 1" && s.folder_id() == Some(fid.as_str())
            });
            let has_folder = guard
                .shell()
                .left_rail()
                .folders()
                .iter()
                .any(|f| f.id == fid && f.name == "Ops Prime");
            if has_sess && has_folder {
                synced_rename = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        synced_rename,
        "Mux must live-sync external session_rename, session_move, and folder_rename"
    );

    // 3. External agent closes ALL sessions ("close all my sessions").
    let _ = call_ptyd(
        &mut agent,
        "session_close",
        json!({ "session_id": initial_sid }),
    )?;
    let empty_deadline = Instant::now() + Duration::from_secs(5);
    let mut emptied = false;
    while Instant::now() < empty_deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().left_rail().sessions().is_empty()
                && guard.shell().left_rail().active_session_id().is_empty()
                && !guard.shell().terminal().is_attached()
                && guard.live_pty_session_id().is_none()
            {
                emptied = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        emptied,
        "external close of all sessions must empty left_rail and detach terminal (state: {:?})",
        rt.lock().ok().map(|g| (
            g.shell().left_rail().sessions().len(),
            g.shell().left_rail().active_session_id().to_owned(),
            g.shell().terminal().is_attached(),
            g.live_pty_session_id().is_some(),
        ))
    );

    // 4. Wait past several loop ticks and prove Mux NEVER auto-respawns a new zsh session!
    thread::sleep(Duration::from_millis(400));
    let live_after = call_ptyd(&mut agent, "session_list", json!({}))?;
    assert!(
        map_ptyd_sessions(&live_after, "mac").is_empty(),
        "Mux must never auto-respawn zsh after external close-all"
    );
    if let Ok(guard) = rt.lock() {
        assert!(guard.shell().left_rail().sessions().is_empty());
        assert!(!guard.shell().terminal().is_attached());
    }

    stop.store(true, Ordering::Release);
    let _ = mux_loop.join();
    ptyd_daemon.stop();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn issue_391_session_switch_clears_ctx_blocks_unscoped_stats_and_ptyd_downgrade() -> TestResult {
    let clock = ManualClock::new(10_000);
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(clock.clone(), target, MockAudioBackend::new(), None)?;

    let s_claude = rt.shell().left_rail().active_session_id().to_owned();
    let s_codex = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "codex-session",
        "mbp",
        "ws-b",
    );
    let s_shell = rt.shell_mut().left_rail_mut().create_live_shell_session(
        None,
        "plain-shell",
        "mbp",
        "ws-c",
    );
    let _ = rt
        .shell_mut()
        .set_session_agent_profile(&s_claude, "claude");
    let _ = rt.shell_mut().set_session_agent_profile(&s_codex, "codex");
    let _ = rt
        .shell_mut()
        .set_session_agent_profile(&s_shell, "generic_shell");
    assert!(rt.shell_mut().left_rail_mut().select_session(&s_claude));

    let (c1, mut p1) = UnixStream::pair()?;
    let (c2, _p2) = UnixStream::pair()?;
    let (c3, mut p3) = UnixStream::pair()?;
    rt.attach_live_pty_for_session(&s_claude, "pty-claude".into(), c1)?;
    rt.attach_live_pty_for_session(&s_codex, "pty-codex".into(), c2)?;
    rt.attach_live_pty_for_session(&s_shell, "pty-shell".into(), c3)?;

    // 1. Set ctx_pct on s_claude = 48% and verify switching to s_codex (ctx_pct == None)
    //    immediately clears bottom-bar ctx_pct even if terminal had a stale reading.
    assert!(rt.shell_mut().set_session_ctx_pct(&s_claude, 48));
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(48));

    // Simulate stale terminal telemetry before sync on s_codex.
    let click = |id: &str| InjectBatchParams {
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(format!("session_tile_{id}")),
            meta: false,
        }],
        surface: Some("mux".into()),
        extra: Map::new(),
    };
    let _ = rt.inject(&click(&s_codex))?;
    assert_eq!(rt.shell().telemetry().ctx_pct, None);
    let mut stale_tele = *rt.shell().telemetry();
    stale_tele.ctx_pct = Some(48);
    rt.shell_mut().set_telemetry(stale_tele);
    rt.shell_mut().sync_active_agent_telemetry();
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "sync_active_agent_telemetry must never retain stale tele.ctx_pct when active.ctx_pct is None"
    );

    // 2. Unscoped global stats.card MUST NOT stamp ctx_pct onto the active terminal.
    let unscoped_stats = json!({ "cpu_pct": 14, "ram_pct": 33, "ctx_pct": 88 });
    rt.apply_state_delta(
        Some("stats"),
        "stats.card",
        false,
        unscoped_stats.as_object(),
    );
    assert_eq!(rt.shell().telemetry().cpu_pct, 14);
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "unscoped stats.card ctx_pct must be ignored"
    );

    // Scoped stats.card with matching session_id updates ONLY that session.
    let scoped_stats = json!({ "session_id": s_claude, "ctx_pct": 63 });
    rt.apply_state_delta(Some("stats"), "stats.card", false, scoped_stats.as_object());
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "s_codex must stay None"
    );
    let _ = rt.inject(&click(&s_claude))?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(63));

    // 3. ptyd:overview reporting `generic_shell` MUST NOT downgrade Mux-detected `claude` or wipe ctx_pct.
    let ptyd_downgrade = json!({
        "sessions": [
            { "id": s_claude, "agent_profile": "generic_shell" }
        ]
    });
    rt.apply_state_delta(Some("ptyd"), "overview", false, ptyd_downgrade.as_object());
    assert_eq!(
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == s_claude)
            .map(|s| s.agent_type.as_str()),
        Some("claude")
    );
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(63));

    // 4. Local `ptyd:overview` cannot stamp unguarded `ctx_pct` onto a local session whose Mux
    //    Layer B refused, and remote `ptyd:overview` must not clobber fresh Layer A `ctx_pct`.
    p1.write_all(b"\x1b[2J\x1b[Hline1\r\nline2\r\nctx: 72%\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(72));
    let ptyd_stale_remote = json!({
        "sessions": [
            { "id": s_claude, "host_id": "box-remote", "agent_profile": "claude", "ctx_pct": 15 }
        ]
    });
    rt.apply_state_delta(
        Some("ptyd"),
        "overview",
        false,
        ptyd_stale_remote.as_object(),
    );
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        Some(72),
        "ptyd:overview must not clobber fresh Layer A ctx_pct"
    );
    // Local session with `ctx_pct == None` (e.g. refused by Mux Layer B): local `ptyd:overview`
    // must NOT re-inject an unguarded `ctx_pct`.
    let ptyd_local_bleed = json!({
        "sessions": [
            { "id": s_codex, "host_id": "local", "agent_profile": "codex", "ctx_pct": 91 }
        ]
    });
    rt.apply_state_delta(
        Some("ptyd"),
        "overview",
        false,
        ptyd_local_bleed.as_object(),
    );
    assert_eq!(
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == s_codex)
            .and_then(|s| s.ctx_pct),
        None,
        "local ptyd:overview must not bypass Mux Layer A/B guards"
    );

    // 5. Agent -> agent profile switch on the same session clears ctx_pct immediately.
    let _ = rt.shell_mut().set_session_agent_profile(&s_claude, "codex");
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "agent-to-agent profile change must clear previous agent ctx_pct"
    );

    // 6. Plain shell ignores Layer A ctx text and always renders ctx_pct == None.
    let _ = rt.inject(&click(&s_shell))?;
    p3.write_all(b"\x1b[2J\x1b[Hctx: 95%\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, None);

    // 7. Layer A footer-only gating: `"ctx: 91%"` scrolled above the bottom 6 footer lines
    //    (or pushed into scrollback) MUST NOT overwrite or invent ctx_pct!
    let _ = rt.inject(&click(&s_claude))?;
    p1.write_all(
        b"\x1b[2J\x1b[Hctx: 91%\r\nbody-1\r\nbody-2\r\nbody-3\r\nbody-4\r\nbody-5\r\nbody-6\r\nbody-7\r\n",
    )?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "Layer A must ignore ctx text above the bottom footer lines"
    );

    // 8a. Idle session whose bottom footer STILL visibly shows `ctx: 54%` retains `Some(54)`
    //     past `LAYER_A_CTX_FRESH_MS` (20s) even when Layer B returns `None` (e.g. OpenCode/Aider
    //     or shared-CWD refusal). Advance past the 250ms per-session telemetry scan throttle (#399).
    clock.advance_ms(300);
    p1.write_all(b"\x1b[2J\x1b[Hctx: 54%\r\n")?;
    let _ = rt.poll_active_terminal()?;
    assert_eq!(rt.shell().telemetry().ctx_pct, Some(54));
    clock.advance_ms(20_000);
    rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
        session_id: s_claude.clone(),
        agent_profile: "codex".into(),
        ctx_pct: None,
        model: None,
        quota: None,
        live_cwd: None,
    });
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        Some(54),
        "idle session with visible footer ctx must not blank out after LAYER_A_CTX_FRESH_MS"
    );

    // 8b. Once the footer no longer contains a ctx reading and LAYER_A_CTX_FRESH_MS elapses,
    //     Layer B returning `None` clears stale `ctx_pct` cleanly to `None`.
    p1.write_all(b"\x1b[2J\x1b[Hdone.\r\n")?;
    let _ = rt.poll_active_terminal()?;
    clock.advance_ms(20_000);
    rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
        session_id: s_claude.clone(),
        agent_profile: "codex".into(),
        ctx_pct: None,
        model: None,
        quota: None,
        live_cwd: None,
    });
    assert_eq!(
        rt.shell().telemetry().ctx_pct,
        None,
        "Layer B None after LAYER_A_CTX_FRESH_MS must clear stale ctx_pct once footer is gone"
    );

    Ok(())
}

#[test]
fn ticket_393_biome_minecraft_hearts_all_10_biomes_click_fill_and_boring_isolation() -> TestResult {
    let clock = ManualClock::new(10_000);
    let mut rt = MuxRuntime::new(
        clock.clone(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    assert!(rt.shell_mut().select_biome("ancient-temple"));
    rt.shell_mut().set_buddy_enabled(true);

    // 1. All 10 shipped Fun biomes load bespoke 9x8 heart assets and render 3 distinct biome hearts.
    let mut distinct_filled_pixels = std::collections::BTreeSet::new();
    for biome_id in common::SHIPPED_BIOME_IDS {
        assert!(
            owo_mux::biome_art::biome_has_custom_hearts(rt.shell().biome_art(biome_id)),
            "shipped biome '{biome_id}' must load custom heart_filled.png & heart_empty.png"
        );
        assert!(
            rt.shell_mut().select_biome(biome_id),
            "should select fun biome '{biome_id}'"
        );
        let ambient = json!({
            "active_buddy_id": "pincer",
            "hearts": 2,
            "stats": { "happiness": 80, "energy": 80, "focus_xp": 0, "hearts": 2 },
            "sleeping": false
        });
        rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, ambient.as_object());
        let (scene, hit_rects) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let hearts: Vec<_> = scene
            .sprites
            .iter()
            .filter(|s| s.id.starts_with("habitat_heart_"))
            .collect();
        assert_eq!(hearts.len(), 3, "biome '{biome_id}' must render 3 hearts");
        assert_eq!(
            hearts.iter().filter(|s| s.id.ends_with("_filled")).count(),
            2
        );
        assert_eq!(
            hearts.iter().filter(|s| s.id.ends_with("_empty")).count(),
            1
        );
        assert!(
            hearts.iter().all(|s| s.tex_w == 9 && s.tex_h == 8),
            "biome '{biome_id}' hearts must use crisp 9x8 RGBA assets"
        );
        assert!(
            !hit_rects.iter().any(|r| r.id == "habitat_hearts"),
            "biome '{biome_id}' must filter Fun-only habitat_hearts out of canonical_rects"
        );
        assert!(
            !scene
                .texts
                .iter()
                .any(|t| t.id == "habitat_ambient_stats_txt" || t.text.contains("XP:")),
            "biome '{biome_id}' must not render legacy H:/E:/XP: stats text"
        );
        distinct_filled_pixels.insert(hearts[0].rgba_pixels.as_ref().clone());
    }
    assert_eq!(
        distinct_filled_pixels.len(),
        common::SHIPPED_BIOME_IDS.len(),
        "each of the 10 Fun biomes must have its own distinct heart pixel art"
    );

    // 2. Fallback procedural PixelCanvas heart works when a custom biome omits `hearts`,
    //    and reduce_motion suppresses filled heart glows.
    assert!(rt.shell_mut().select_biome("ancient-temple"));
    let mut fallback_scene = owo_mux::render_target::RenderScene::new(
        268,
        92,
        1.0,
        owo_mux::render_target::ColorRgba::rgb(0x14, 0x10, 0x0d),
        "custom-test",
        owo_mux::ChromeStyle::Pixel,
    );
    let fallback_rect = owo_mux::biome_art::append_habitat_hearts(
        &mut fallback_scene,
        None,
        "fallback_heart",
        owo_mux::render_target::Rect::new(0.0, 0.0, 268.0, 92.0),
        2,
        owo_mux::render_target::ColorRgba::rgb(0xff, 0x9f, 0x1c),
        owo_mux::render_target::ColorRgba::rgb(0x63, 0x4d, 0x39),
        true,
        owo_mux::render_target::Z_PANEL,
    );
    assert!(
        (fallback_rect.x - 4.0).abs() <= 0.5,
        "append_habitat_hearts must anchor at bottom-left (x = stage.x + 4.0, got {})",
        fallback_rect.x
    );
    assert_eq!(
        fallback_scene
            .sprites
            .iter()
            .filter(|s| s.id.starts_with("fallback_heart_"))
            .count(),
        3
    );
    assert!(
        fallback_scene.glows.is_empty(),
        "reduce_motion must suppress heart glows"
    );

    // 3. Clicking habitat_hearts fills hearts (1 -> 2 -> 3) and triggers sparkle at 3 while
    //    queueing BuddyShellAction::Care { action: "pet" }.
    // Out-of-range JSON hearts (e.g. 256) must saturate to 3 rather than wrapping mod 256 to 0.
    let ambient_overflow = json!({
        "active_buddy_id": "pincer",
        "hearts": 256,
        "stats": { "happiness": 80, "energy": 80, "focus_xp": 0, "hearts": 256 },
        "sleeping": false
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_overflow.as_object(),
    );
    assert_eq!(
        rt.shell().left_rail().habitat().hearts(),
        3,
        "JSON hearts=256 must clamp to 3 without u8 wraparound"
    );

    let ambient_one = json!({
        "active_buddy_id": "pincer",
        "hearts": 1,
        "stats": { "happiness": 60, "energy": 80, "focus_xp": 0, "hearts": 1 },
        "sleeping": false
    });
    rt.apply_state_delta(
        Some("buddy"),
        "buddy.ambient",
        false,
        ambient_one.as_object(),
    );
    assert_eq!(rt.shell().left_rail().habitat().hearts(), 1);

    let click_hearts = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some("habitat_hearts".into()),
            meta: false,
        }],
        extra: Map::new(),
    };
    let _ = rt.inject(&click_hearts)?;
    assert_eq!(rt.shell().left_rail().habitat().hearts(), 2);
    let _ = rt.inject(&click_hearts)?;
    assert_eq!(rt.shell().left_rail().habitat().hearts(), 3);
    let _ = rt.inject(&click_hearts)?;
    assert_eq!(rt.shell().left_rail().habitat().hearts(), 3);
    assert_eq!(
        rt.shell().left_rail().habitat().ambient().marker.as_deref(),
        Some("sparkle")
    );
    let queued = rt.shell_mut().take_buddy_actions();
    assert_eq!(queued.len(), 3);
    assert!(queued.iter().all(|a| matches!(
        a,
        owo_mux::shell::BuddyShellAction::Care { action } if action == "pet"
    )));

    // 4. Boring mode renders zero hearts and produces bit-for-bit identical canonical_rects.
    let cap_tmp = make_temp_dir("ticket-393-hearts-cap")?;
    rt = rt.with_owo_home(cap_tmp.clone());
    let fun_png = cap_tmp.join("fun.png");
    let boring_png = cap_tmp.join("boring.png");
    let fun_capture = rt.capture(&owo_ctl::CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(fun_png.to_string_lossy().into_owned()),
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    assert!(rt.shell_mut().select_biome("slate-dark"));
    let (boring_scene, boring_hits) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(
        !boring_scene
            .sprites
            .iter()
            .any(|s| s.id.starts_with("habitat_heart_")),
        "Minimal biome must render zero hearts"
    );
    assert!(
        !boring_hits.iter().any(|r| r.id == "habitat_hearts"),
        "Minimal biome must emit zero habitat_hearts hit rects"
    );
    let boring_capture = rt.capture(&owo_ctl::CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(boring_png.to_string_lossy().into_owned()),
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let _ = fs::remove_dir_all(&cap_tmp);
    let fun_rects = fun_capture
        .layout_rects
        .as_deref()
        .ok_or("fun layout_rects")?;
    let boring_rects = boring_capture
        .layout_rects
        .as_deref()
        .ok_or("boring layout_rects")?;
    for id in [
        "top_bar",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let min_r = boring_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing minimal rect")?;
        let pix_r = fun_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing pixel rect")?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
            "Pixel and Minimal layout rects must stay identical for {id}"
        );
    }
    Ok(())
}

#[test]
fn ticket_479_live_mux_runtime_syncs_pi_from_owo_home_preserves_legacy_workspace_and_capture_invariance(
) -> TestResult {
    use owo_mux::left_rail::SessionKind;
    use owo_mux::shell::PersistedMuxWorkspace;

    // 1. Legacy `mux.workspace` v1 JSON with `"open_code"` and unknown future slug deserializes cleanly.
    let legacy_json = json!({
        "version": 1,
        "active_session_id": "s-pi",
        "right_panel_open": true,
        "right_panel_tab": "tickets",
        "folders": [],
        "sessions": [
            {
                "session_id": "s-opc",
                "name": "opencode-sess",
                "agent_type": "open_code",
                "kind": "open_code"
            },
            {
                "session_id": "s-future",
                "name": "future-sess",
                "agent_type": "future_coder",
                "kind": "future_coder"
            }
        ]
    });
    let parsed_ws: PersistedMuxWorkspace = serde_json::from_value(legacy_json)?;
    assert_eq!(
        parsed_ws.sessions[0].kind,
        Some(SessionKind::agent("opencode"))
    );
    assert_eq!(
        parsed_ws.sessions[1].kind,
        Some(SessionKind::agent("future_coder"))
    );
    let roundtrip = serde_json::to_value(&parsed_ws)?;
    assert_eq!(roundtrip["sessions"][0]["kind"], json!("opencode"));
    assert_eq!(roundtrip["sessions"][1]["kind"], json!("future_coder"));

    // 2. Dropping `$OWO_HOME/agents/pi.json` loads immediately on `MuxRuntime::with_owo_home`,
    //    and headless `mux.capture` preserves 26px Top-Bar pills + Boring/Fun layout invariance.
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let tmp = TempDirGuard(make_temp_dir("ticket-479-owo-home-capture")?);
    let agents_dir = tmp.0.join("agents");
    fs::create_dir_all(&agents_dir)?;
    fs::write(
        agents_dir.join("pi.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "pi",
            "process_aliases": ["pi"],
            "icon": "helper",
            "show_in_picker": true
        }))?,
    )?;

    let mut rt = MuxRuntime::new_live(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.0.clone()),
    )?
    .with_owo_home(tmp.0.clone());

    assert!(rt.shell().agent_registry().get("pi").is_some());
    assert!(rt.shell_mut().set_default_session_preset(Some("pi"), 1_010));
    assert_eq!(rt.shell().effective_default_session_preset(), "pi");

    rt.shell_mut().apply_persisted_workspace(parsed_ws);
    rt.apply_live_ptyd_sessions(
        json!({
            "sessions": [
                {
                    "live": true,
                    "agent_profile": "pi",
                    "session": {
                        "session_id": "s-pi",
                        "title": "Pi Live",
                        "cwd": tmp.0.to_string_lossy(),
                        "host_id": "local"
                    }
                },
                {
                    "live": true,
                    "agent_profile": "opencode",
                    "session": {
                        "session_id": "s-opc",
                        "title": "OpenCode Live",
                        "cwd": tmp.0.to_string_lossy(),
                        "host_id": "local"
                    }
                },
                {
                    "live": true,
                    "session": {
                        "session_id": "s-future",
                        "title": "Future Live",
                        "cwd": tmp.0.to_string_lossy(),
                        "host_id": "local"
                    }
                }
            ]
        })
        .as_object()
        .ok_or("sessions obj")?,
    );
    let pi_row = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-pi")
        .ok_or("missing s-pi")?;
    assert_eq!(pi_row.kind, SessionKind::agent("pi"));
    assert_eq!(
        pi_row.monogram_with_registry(rt.shell().agent_registry()),
        "PI"
    );
    let future_row = rt
        .shell()
        .left_rail()
        .sessions()
        .iter()
        .find(|s| s.id == "s-future")
        .ok_or("missing s-future")?;
    assert_eq!(future_row.kind, SessionKind::agent("future_coder"));

    // Layer B poller emitting `"generic_shell"` must NOT downgrade custom registered agent `pi`.
    rt.apply_live_data_update(owo_mux::live_data::LiveDataUpdate::SessionAgentTelemetry {
        session_id: "s-pi".to_owned(),
        agent_profile: "generic_shell".to_owned(),
        ctx_pct: None,
        model: None,
        quota: None,
        live_cwd: None,
    });
    assert_eq!(
        rt.shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-pi")
            .map(|s| &s.kind),
        Some(&SessionKind::agent("pi")),
        "Layer B poller must never downgrade open custom agent pi back to Shell"
    );
    common::load_shipped_packs_into_shell(rt.shell_mut());
    assert!(rt.shell_mut().select_biome("ancient-temple"));
    let fun_cap = rt.capture(&owo_ctl::CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(tmp.0.join("fun-479.png").to_string_lossy().into_owned()),
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    assert!(rt.shell_mut().select_biome("slate-dark"));
    let boring_cap = rt.capture(&owo_ctl::CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some(tmp.0.join("boring-479.png").to_string_lossy().into_owned()),
        width: Some(DEFAULT_CAPTURE_WIDTH),
        height: Some(DEFAULT_CAPTURE_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let fun_rects = fun_cap.layout_rects.as_deref().ok_or("fun rects")?;
    let boring_rects = boring_cap.layout_rects.as_deref().ok_or("boring rects")?;
    for id in [
        "top_bar",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let min_r = boring_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing minimal rect")?;
        let pix_r = fun_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing pixel rect")?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
            "Pixel and Minimal layout rects must stay identical for {id} with Pi session"
        );
    }
    let (boring_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.id == "session_mono_s-pi" && t.text == "PI"));
    assert!(boring_scene
        .texts
        .iter()
        .any(|t| t.id == "session_mono_s-opc" && t.text == "OPC"));
    let top_bar_pills: Vec<_> = boring_scene
        .quads
        .iter()
        .filter(|q| q.kind == "top_bar_item" && q.y < 44.0)
        .collect();
    assert!(
        !top_bar_pills.is_empty(),
        "expected >= 1 top_bar_item pill in Top Bar"
    );
    for pill in top_bar_pills {
        assert!(
            (pill.height - 26.0).abs() <= 0.5,
            "Top-Bar pill violated 26px height invariant: {}",
            pill.height
        );
    }

    Ok(())
}

#[test]
fn ticket_482_helper_brain_pi_persists_via_config_set_and_restores_on_restart() -> TestResult {
    use owo_ctl::{
        CaptureRequest, ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole,
        UptimeClock, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
        PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    };
    use owo_mux::runtime_bridge::{
        detect_helper_agent_in_path, run_owod_mux_loop, HelperAgentPreference,
    };
    use owo_mux::shell::HelperBrainSelection;
    use owod::hub::{HubConfig, HubServer, MicrokernelHub};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let tmp = make_temp_dir("owo-482-pi")?;

    // 1. detect_helper_agent_in_path delegates to HelperAgentKind::CLI_AUTO_ORDER (includes `pi`).
    let pi_dir = tmp.join("pi-only");
    fs::create_dir_all(&pi_dir)?;
    let fake_pi = pi_dir.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755))?;
    let detected =
        detect_helper_agent_in_path(HelperAgentPreference::Auto, Some(pi_dir.as_os_str()));
    assert_eq!(detected.map(|(k, _)| k), Some(HelperAgentKind::Pi));
    assert_eq!(
        HelperAgentPreference::parse("pi"),
        HelperAgentPreference::Force(HelperAgentKind::Pi)
    );
    assert_eq!(
        HelperAgentPreference::Force(HelperAgentKind::Pi).to_brain_selection(),
        HelperBrainSelection::Pi
    );

    // 2. Live isolated HubServer: selecting `/brain pi` persists `helper.agent = "pi"` via config.set.
    let sock = tmp.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(&tmp))?;
    let mut server = HubServer::bind(&sock, hub)?;

    let rt = Arc::new(Mutex::new(
        MuxRuntime::new(
            UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
        )?
        .with_owo_home(tmp.clone()),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let rt_worker = Arc::clone(&rt);
    let stop_worker = Arc::clone(&stop);
    let sock_worker = sock.clone();
    let handle = thread::spawn(move || run_owod_mux_loop(&sock_worker, rt_worker, stop_worker));

    let mut ctl =
        CtlClient::connect_with_policy(&sock, Duration::from_secs(3), &PeerAuthPolicy::default())?;
    let _ = ctl.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            instance_id: "helper-pi-observer".into(),
        },
        capabilities: vec!["config.get".into(), "config.set".into()],
        features: vec![FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    // Wait until initial startup baseline is armed and seeded into owod config_kv.
    let baseline_deadline = Instant::now() + Duration::from_secs(4);
    let mut baseline_armed = false;
    while Instant::now() < baseline_deadline {
        if let Ok(res) = ctl.call("config.get", Map::new()) {
            if res
                .get("config")
                .and_then(Value::as_object)
                .is_some_and(|c| c.contains_key("display.biome"))
            {
                baseline_armed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(baseline_armed, "startup config baseline was never seeded");
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        let open = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Map::new(),
        })?;
        assert!(open.helper_modal_open);
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::Text {
                    text: "/brain pi".into(),
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        })?;
        assert_eq!(
            guard.shell().helper_brain_selection(),
            HelperBrainSelection::Pi
        );
        assert_eq!(guard.persisted_display_state().helper_agent, "pi");
        let cap_png = tmp.join("helper-pi.png");
        let cap = guard.capture(&CaptureRequest {
            surface: Some("mux".into()),
            out_path: Some(cap_png.to_string_lossy().into_owned()),
            width: Some(1_280),
            height: Some(800),
            scale: Some(1.0),
            include_layout_rects: true,
            host_id: None,
            extra: Map::new(),
        })?;
        assert!(cap_png.exists() && cap.width == 1_280);
        let (scene, _) = guard.shell_mut().build_scene(1_280, 800, 1.0, 1_000)?;
        assert!(
            scene
                .texts
                .iter()
                .any(|t| t.id == "helper_brain_txt" && t.text == "BRAIN: PI"),
            "capture scene must render BRAIN: PI"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut persisted = None;
    while Instant::now() < deadline {
        if let Ok(res) = ctl.call("config.get", Map::new()) {
            persisted = res
                .get("config")
                .and_then(Value::as_object)
                .and_then(|c| c.get("helper.agent"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if persisted.as_deref() == Some("pi") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        persisted.as_deref(),
        Some("pi"),
        "UI `/brain pi` must persist helper.agent = \"pi\" via config.set"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = handle.join();

    // 3. Restart a fresh MuxRuntime and prove it restores HelperBrainSelection::Pi (`BRAIN: PI`).
    let rt2 = Arc::new(Mutex::new(MuxRuntime::new(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?));
    let stop2 = Arc::new(AtomicBool::new(false));
    let rt2_worker = Arc::clone(&rt2);
    let stop2_worker = Arc::clone(&stop2);
    let sock2 = sock.clone();
    let handle2 = thread::spawn(move || run_owod_mux_loop(&sock2, rt2_worker, stop2_worker));

    let restore_deadline = Instant::now() + Duration::from_secs(4);
    let mut restored = HelperBrainSelection::Auto;
    while Instant::now() < restore_deadline {
        if let Ok(guard) = rt2.lock() {
            restored = guard.shell().helper_brain_selection();
            if restored == HelperBrainSelection::Pi {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        restored,
        HelperBrainSelection::Pi,
        "restarted owo-mux must restore persisted helper.agent = \"pi\""
    );
    stop2.store(true, Ordering::SeqCst);
    let _ = handle2.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn ticket_539_unified_biome_picker_helper_cold_start_in_minimal_and_audio_disposal() -> TestResult {
    use owo_ctl::{AudioCmd, UptimeClock};
    use owo_mux::headless::{LEFT_RAIL_WIDTH, SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT};
    use owo_mux::runtime_bridge::run_owod_mux_loop;
    use owo_mux::ChromeStyle;
    use owod::hub::{
        ComponentLauncher, HubConfig, HubServer, LaunchFailure, LaunchOutcome, MicrokernelHub,
    };
    use owod::registry::ComponentLaunchSpec;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    struct RecordingLauncher {
        started: Arc<Mutex<Vec<String>>>,
    }
    impl ComponentLauncher for RecordingLauncher {
        fn start_component(
            &self,
            service_id: &str,
            _spec: &ComponentLaunchSpec,
            _socket_path: Option<&std::path::Path>,
        ) -> Result<LaunchOutcome, LaunchFailure> {
            if let Ok(mut g) = self.started.lock() {
                g.push(service_id.to_owned());
            }
            Ok(LaunchOutcome {
                method: "test_recorder".to_owned(),
                pid: Some(std::process::id()),
                detail: Some("recorded".to_owned()),
            })
        }

        fn stop_component(
            &self,
            _service_id: &str,
            _spec: Option<&ComponentLaunchSpec>,
            _pid: Option<i32>,
        ) -> Result<String, LaunchFailure> {
            Ok("stopped".to_owned())
        }
    }

    let tmp = make_temp_dir("o539")?;
    let hub_root = tmp.join("hub");
    let comp_dir = hub_root.join("global").join("components");
    fs::create_dir_all(&comp_dir)?;
    let buddy_manifest = json!({
        "schema_version": 2,
        "service_id": "buddy",
        "name": "OwO Buddy",
        "version": "2.0.0",
        "description": "Optional companion daemon",
        "launch": { "kind": "binary", "bin_rel": "bin/owo-buddyd", "args": [] },
        "storage": { "sqlite_dbs": [] },
        "doctor": { "checks": [] }
    });
    fs::write(
        comp_dir.join("owo-buddy.owo-component.json"),
        serde_json::to_vec_pretty(&buddy_manifest)?,
    )?;

    // 1. Unified Biome picker lists Biome #1 (Minimal + 5 color schemes) + 10 pixel biomes & preserves strict geometry.
    let mut rt = MuxRuntime::new_demo(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
    )?;
    common::load_shipped_packs_into_shell(rt.shell_mut());
    assert_eq!(rt.shell().active_biome_id(), "minimal");
    assert_eq!(rt.shell().active_color_scheme(), "slate-dark");
    assert_eq!(rt.chrome_style(), ChromeStyle::Minimal);
    assert!(!rt.habitat_active());

    rt.shell_mut().top_bar_mut().toggle_palette_popover();
    let (min_scene, min_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let biome_cards: Vec<&str> = min_rects
        .iter()
        .filter_map(|r| r.id.strip_prefix("palette_opt_"))
        .collect();
    assert_eq!(
        biome_cards.len(),
        11,
        "unified picker must list Biome #1 (minimal) + 10 pixel biomes"
    );
    for required in ["minimal", "ancient-temple", "space"] {
        assert!(
            biome_cards.contains(&required),
            "unified biome picker missing '{required}'"
        );
    }
    for scheme_id in [
        "slate-dark",
        "graphite",
        "paper-light",
        "nord-clean",
        "high-contrast",
    ] {
        assert!(
            min_rects
                .iter()
                .any(|r| r.id == format!("palette_scheme_{scheme_id}")),
            "unified biome picker missing Biome #1 color scheme swatch '{scheme_id}'"
        );
    }
    // Settings view `display.biome` must expose the exact same 11 unified biomes & cycle cleanly,
    // while ignoring retired legacy keys (`display.mode`, `display.palette`, `display.theme`).
    let settings_biome_opts = rt
        .shell()
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "display.biome")
        .ok_or("missing display.biome settings entry")?
        .options
        .clone();
    assert_eq!(
        settings_biome_opts.len(),
        11,
        "Settings display.biome must list Biome #1 minimal + 10 pixel biomes"
    );
    assert!(settings_biome_opts.iter().any(|s| s == "minimal"));
    assert!(settings_biome_opts.iter().any(|s| s == "ancient-temple"));
    let bad_cfg = rt.apply_config_map(
        json!({
            "display.mode": "fun",
            "display.palette": "graphite",
            "display.theme": "legacy",
            "display.biome": "../evil-traversal",
            "display.audio": true
        })
        .as_object()
        .ok_or("obj")?,
    );
    assert!(
        bad_cfg.is_err(),
        "hostile display.biome must return Err fail-closed"
    );
    assert_eq!(
        rt.shell().active_biome_id(),
        "minimal",
        "invalid display.biome must preserve LKG biome"
    );
    assert!(
        !rt.shell().settings().entries().iter().any(|e| matches!(
            e.key.as_str(),
            "display.mode" | "display.palette" | "display.theme"
        )),
        "retired legacy keys must not synthesize ghost Settings cards"
    );
    assert!(
        !rt.is_audio_disposed(),
        "subsequent valid keys (display.audio) must still apply after ignored invalid display.biome"
    );
    assert!(rt
        .shell_mut()
        .settings_mut()
        .apply_click("settings_val_display.biome_cycle", 10_005));
    rt.shell_mut().sync_shell_from_settings();
    assert_eq!(rt.shell().active_biome_id(), "ancient-temple");
    assert!(rt.shell_mut().select_biome_recorded("minimal", 10_006));

    // Helper `/buddy picker` in minimal `slate-dark` must NOT open an invisible BuddyPicker modal,
    // and `/biome ancient-temple` must record exactly ONE Settings revision so single-step Undo reverts cleanly.
    let rev_before_biome = rt.shell().settings().config_rev();
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            },
            InjectEvent::Text {
                text: "/buddy picker".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    assert!(
        !rt.shell().buddy_picker_open(),
        "/buddy picker must not open an invisible overlay in minimal slate-dark"
    );
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text {
                text: "/biome ancient-temple".into(),
            },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    })?;
    assert_eq!(rt.shell().active_biome_id(), "ancient-temple");
    assert_eq!(
        rt.shell().settings().config_rev(),
        rev_before_biome + 1,
        "/biome must record exactly one config_rev increment"
    );
    assert!(rt.shell_mut().settings_mut().undo_last().is_some());
    rt.shell_mut().sync_shell_from_settings();
    assert_eq!(
        rt.shell().active_biome_id(),
        "minimal",
        "single-step Settings Undo after /biome must restore minimal"
    );
    assert!(
        min_scene
            .quads
            .iter()
            .any(|q| q.id == "habitat_stage" && q.kind == "status_strip"),
        "show_habitat = false must render workspace status strip"
    );
    assert!(
        !min_scene
            .quads
            .iter()
            .any(|q| q.kind == "shm_quad" || q.kind == "habitat_ambient"),
        "show_habitat = false must emit zero SHM habitat frames"
    );
    rt.shell_mut().top_bar_mut().close_popovers();

    let (min_closed_scene, min_closed_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    let _ = min_closed_scene;
    assert!(rt.shell_mut().select_biome("ancient-temple"));
    assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
    let (_, pix_closed_rects) =
        rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    for (id, exp_w, exp_h) in [
        ("left_rail", Some(LEFT_RAIL_WIDTH), None),
        ("habitat_stage", None, Some(STATUS_STRIP_HEIGHT)),
    ] {
        let min_r = min_closed_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing minimal rect")?;
        let pix_r = pix_closed_rects
            .iter()
            .find(|r| r.id == id)
            .ok_or("missing pixel rect")?;
        assert_eq!(
            (min_r.x, min_r.y, min_r.width, min_r.height),
            (pix_r.x, pix_r.y, pix_r.width, pix_r.height)
        );
        if let Some(w) = exp_w {
            assert!((min_r.width - w).abs() < f64::EPSILON);
        }
        if let Some(h) = exp_h {
            assert!((min_r.height - h).abs() < f64::EPSILON);
        }
    }
    for tile in min_closed_rects
        .iter()
        .filter(|r| r.kind.as_deref() == Some("session_tile"))
    {
        assert!((tile.height - SESSION_TILE_HEIGHT).abs() < f64::EPSILON);
    }

    // 2. display.audio = false disposes CoreAudio immediately in BOTH minimal and pixel biomes.
    let _ = rt.apply_config_map(
        json!({ "display.biome": "ancient-temple", "display.audio": true })
            .as_object()
            .ok_or("obj")?,
    )?;
    let played = rt.audio_engine_mut().apply_cmd(&AudioCmd::PlayTone {
        freq_hz: 440,
        duration_ms: 20,
        gain: Some(0.5),
    })?;
    assert!(played);
    assert!(!rt.is_audio_disposed());
    let _ = rt.apply_config_map(json!({ "display.audio": false }).as_object().ok_or("obj")?)?;
    assert!(
        rt.is_audio_disposed(),
        "display.audio = false must dispose CoreAudio immediately even in ancient-temple"
    );

    // 3. buddy.enabled = false in pixel biome renders workspace status strip with zero SHM quads/roaming.
    let _ = rt.apply_config_map(json!({ "buddy.enabled": false }).as_object().ok_or("obj")?)?;
    assert!(!rt.habitat_active());
    let (paused_scene, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
    assert!(paused_scene
        .quads
        .iter()
        .any(|q| q.id == "habitat_stage" && q.kind == "status_strip"));
    assert!(!paused_scene
        .sprites
        .iter()
        .any(|s| s.id == "habitat_buddy_sprite" || s.id.starts_with("screensaver_buddy")));

    // 4. helper.agent = "buddy" in default minimal `slate-dark` cold-starts `owo-buddyd` cleanly!
    let sock = tmp.join("owod.sock");
    let started = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut cfg = HubConfig::in_dir(&hub_root);
    cfg.boot_reconcile_window_ms = 0;
    cfg.component_dirs.push(comp_dir);
    let mut hub = MicrokernelHub::open(cfg)?;
    hub.set_launcher(Arc::new(RecordingLauncher {
        started: Arc::clone(&started),
    }));
    let mut server = HubServer::bind(&sock, hub)?;

    let live_rt = Arc::new(Mutex::new(MuxRuntime::new_live(
        UptimeClock::new(),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(tmp.clone()),
    )?));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let s = sock.clone();
        let r = Arc::clone(&live_rt);
        let st = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&s, r, st))
    };

    let conn_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < conn_deadline {
        if live_rt
            .lock()
            .is_ok_and(|g| g.is_session_control_connected())
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Without touching display.biome (remains default `slate-dark`, show_habitat = false),
    // submitting a Helper prompt with `helper.agent = "buddy"` triggers `service.start("buddy")`!
    {
        let mut guard = live_rt.lock().map_err(|_| "live_rt lock")?;
        assert_eq!(guard.shell().active_biome_id(), "minimal");
        assert_eq!(guard.chrome_style(), ChromeStyle::Minimal);
        let _ = guard.apply_config_map(
            json!({ "helper.agent": "buddy" })
                .as_object()
                .ok_or("obj")?,
        )?;
        let open = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            extra: Map::new(),
        })?;
        assert!(open.helper_modal_open);
        let _ = guard.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::Text {
                    text: "say hello from minimal biome".into(),
                },
                InjectEvent::KeyTap {
                    key: "Enter".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            extra: Map::new(),
        })?;
    }

    let start_deadline = Instant::now() + Duration::from_secs(4);
    let mut buddy_started = false;
    while Instant::now() < start_deadline {
        if started
            .lock()
            .is_ok_and(|v| v.iter().any(|svc| svc == "buddy"))
        {
            buddy_started = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        buddy_started,
        "helper.agent = \"buddy\" in minimal slate-dark must cold-start owo-buddyd via service.start(\"buddy\")"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
    server.stop();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}
