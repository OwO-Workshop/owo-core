//! Unit and integration tests verifying 100% real dogfooding workspace readiness
//! (`OwO-Workshop/owo-core-v2#95`, Pillar 6 Truthful Omission) while preserving
//! `with_v16_demo_workspace()` visual regression parity.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::live_data::{
    compute_cpu_sample, format_relative_age, format_ttl_remaining, local_hostname,
    map_auth_list_to_providers, map_ptyd_sessions, map_service_health_to_daemons,
    map_speak_dictations, merge_auth_providers, parse_agy_auth_status, parse_gh_auth_status,
    parse_gh_issues_json, parse_git_status_short, parse_tailscale_auth_status, read_file_preview,
    sample_cpu_cores, sample_memory, sample_volumes, scan_workspace_files, workspace_name_from_cwd,
};
use owo_mux::render_target::{
    MetalOffscreenTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::right_panel::{RightPanelTab, SpeakStatus};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{BoringShell, PtyShellAction};
use owo_mux::top_bar::{AuthProviderStatus, AuthProviderSummary};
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
    assert!(shell.terminal().screen().scrollback().is_empty());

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
    assert!(speak_text.contains("SPEAK OFFLINE"));
    assert!(speak_text.contains("No dictations yet"));

    shell.right_panel_mut().set_tab(RightPanelTab::Files);
    let (files_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_200)?;
    let files_text = all_scene_text(&files_scene);
    assert_no_placeholders("live files tab", &files_text);
    assert!(files_text.contains("No workspace files"));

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
    assert!(mon_text.contains("No active agent telemetry"));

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
    assert!(picker_text.contains("Workspace Shell"));
    assert!(picker_text.contains("Home Shell (~)"));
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
fn workspace_files_git_status_and_bounded_preview_handle_text_binary_and_missing() -> TestResult {
    let parsed = parse_git_status_short(
        " M src/main.rs\n?? notes.md\nA  staged.toml\nR  old.rs -> new.rs\n",
    );
    assert_eq!(
        parsed,
        vec![
            ("src/main.rs".to_owned(), "Modified"),
            ("notes.md".to_owned(), "Untracked"),
            ("staged.toml".to_owned(), "Staged"),
            ("new.rs".to_owned(), "Staged"),
        ]
    );

    assert_eq!(format_relative_age(12), "just now");
    assert_eq!(format_relative_age(125), "2m");
    assert_eq!(format_relative_age(3_700), "1h");
    assert_eq!(format_relative_age(260_000), "3d");

    let dir = make_temp_dir("owo-files-test")?;
    let txt_path = dir.join("hello.rs");
    fs::write(&txt_path, "fn main() {\n    println!(\"hello\");\n}\n")?;
    let bin_path = dir.join("blob.bin");
    fs::write(&bin_path, [0x89u8, b'P', b'N', b'G', 0x00, 0x01, 0x02])?;
    let big_path = dir.join("big.txt");
    fs::write(&big_path, "a".repeat(8_000))?;

    let scanned = scan_workspace_files(&dir, 10);
    assert!(scanned
        .iter()
        .any(|f| f.title == "hello.rs" && f.kind == "Rust"));
    assert!(scanned.iter().any(|f| f.title == "blob.bin"));

    let txt_prev = read_file_preview(&txt_path, 4096);
    assert!(txt_prev.contains("fn main()"));
    let bin_prev = read_file_preview(&bin_path, 4096);
    assert!(bin_prev.contains("[Binary file"));
    let big_prev = read_file_preview(&big_path, 512);
    assert!(big_prev.contains("[truncated]"));
    let missing_prev = read_file_preview(&dir.join("does-not-exist.rs"), 512);
    assert_eq!(missing_prev, "[File unavailable]");

    let _ = fs::remove_dir_all(&dir);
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
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(100),
        target,
        MockAudioBackend::new(),
        false,
        None,
    )?;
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

fn assert_auth_summary_omits_markers(summary: &AuthProviderSummary, forbidden_markers: &[&str]) {
    let joined = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        summary.id,
        summary.label,
        summary.description,
        summary.profile,
        summary.profiles.join(","),
        summary.ttl_label
    );
    for (idx, forbidden_marker) in forbidden_markers.iter().enumerate() {
        assert!(
            !joined.contains(forbidden_marker),
            "AuthProviderSummary leaked forbidden fixture #{idx}"
        );
    }
}

#[test]
fn cli_auth_parsers_handle_signed_in_logged_out_missing_malformed_and_zero_token_leakage() {
    // 1. Gemini (agy)
    let agy_ok = parse_agy_auth_status(true, "Signed in as dev@example.com (Google OAuth).\n");
    assert_eq!(agy_ok.id, "gemini");
    assert_eq!(agy_ok.label, "Gemini (agy)");
    assert_eq!(agy_ok.status, AuthProviderStatus::Fresh);
    assert_eq!(agy_ok.profile, "dev@example.com");
    assert_eq!(agy_ok.profiles, vec!["dev@example.com"]);
    assert!(agy_ok.enabled);

    let agy_fallback = parse_agy_auth_status(true, "Authenticated successfully\n");
    assert_eq!(agy_fallback.status, AuthProviderStatus::Fresh);
    assert_eq!(agy_fallback.profile, "signed in");

    let agy_redacted = parse_agy_auth_status(
        true,
        "Signed in as dev@example.com (Google OAuth).\nToken: ya29.placeholder_oauth_fixture\n",
    );
    assert_eq!(agy_redacted.profile, "dev@example.com");
    assert_auth_summary_omits_markers(
        &agy_redacted,
        &["ya29.", "placeholder_oauth_fixture", "Token:"],
    );

    let agy_out = parse_agy_auth_status(false, "Not signed in.\n");
    assert_eq!(agy_out.status, AuthProviderStatus::NeedsLogin);
    assert_eq!(agy_out.profile, "not signed in");

    let agy_missing = parse_agy_auth_status(false, "not installed");
    assert_eq!(agy_missing.status, AuthProviderStatus::NeedsLogin);
    assert_eq!(agy_missing.profile, "not installed");

    // 2. GitHub (gh) — including explicit token-stripping verification
    let gh_sample = "\
github.com
  ✓ Logged in to github.com account octocat (keyring)
  - Active account: true
  - Git operations protocol: https
  - Token: gho_SUPERSECRETTOKEN999999999999
  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'
";
    let gh_ok = parse_gh_auth_status(true, gh_sample);
    assert_eq!(gh_ok.id, "github");
    assert_eq!(gh_ok.label, "GitHub (gh)");
    assert_eq!(gh_ok.status, AuthProviderStatus::Fresh);
    assert_eq!(gh_ok.profile, "octocat");
    assert_eq!(gh_ok.profiles, vec!["octocat"]);
    assert_auth_summary_omits_markers(&gh_ok, &["gho_", "SUPERSECRETTOKEN", "Token:"]);

    let gh_multi = "\
github.com
  ✓ Logged in to github.com account work-bot (keyring)
  - Active account: false
  - Token: ghp_LEAKED_WORK_TOKEN
  ✓ Logged in to github.com account personal-dev (keyring)
  - Active account: true
  - Token: gho_LEAKED_PERSONAL_TOKEN
";
    let gh_multi_ok = parse_gh_auth_status(true, gh_multi);
    assert_eq!(gh_multi_ok.status, AuthProviderStatus::Fresh);
    assert_eq!(gh_multi_ok.profile, "personal-dev");
    assert_eq!(gh_multi_ok.profiles, vec!["work-bot", "personal-dev"]);
    assert_auth_summary_omits_markers(
        &gh_multi_ok,
        &["ghp_", "gho_", "LEAKED_WORK", "LEAKED_PERSONAL"],
    );

    let gh_legacy = parse_gh_auth_status(true, "  ✓ Logged in to github.com as legacy-user\n");
    assert_eq!(gh_legacy.status, AuthProviderStatus::Fresh);
    assert_eq!(gh_legacy.profile, "legacy-user");

    let gh_out = parse_gh_auth_status(false, "You are not logged into any GitHub hosts.\n");
    assert_eq!(gh_out.status, AuthProviderStatus::NeedsLogin);
    assert_eq!(gh_out.profile, "not signed in");

    let gh_missing = parse_gh_auth_status(false, "not installed");
    assert_eq!(gh_missing.status, AuthProviderStatus::NeedsLogin);
    assert_eq!(gh_missing.profile, "not installed");

    // 3. Tailscale — Running, Starting, NeedsLogin, Stopped, malformed, missing, zero key leakage
    let ts_running = json!({
        "BackendState": "Running",
        "AuthURL": "https://login.tailscale.com/a/secret-auth-url",
        "Self": {
            "HostName": "mbp",
            "PublicKey": "nodekey:deadbeef1234567890",
            "NodeKey": "nodekey:cafebabe99999999"
        },
        "CurrentTailnet": {
            "Name": "dev.ts.net"
        }
    })
    .to_string();
    let ts_ok = parse_tailscale_auth_status(true, &ts_running);
    assert_eq!(ts_ok.id, "tailscale");
    assert_eq!(ts_ok.label, "Tailscale");
    assert_eq!(ts_ok.status, AuthProviderStatus::Fresh);
    assert_eq!(ts_ok.profile, "mbp · dev.ts.net");
    assert_eq!(ts_ok.profiles, vec!["mbp · dev.ts.net"]);
    assert_auth_summary_omits_markers(
        &ts_ok,
        &[
            "nodekey:",
            "deadbeef",
            "cafebabe",
            "secret-auth-url",
            "AuthURL",
        ],
    );

    let ts_host_only = json!({
        "BackendState": "Running",
        "Self": { "HostName": "studio" }
    })
    .to_string();
    let ts_host = parse_tailscale_auth_status(true, &ts_host_only);
    assert_eq!(ts_host.status, AuthProviderStatus::Fresh);
    assert_eq!(ts_host.profile, "studio");

    let ts_starting = json!({
        "BackendState": "Starting",
        "Self": { "HostName": "mbp" }
    })
    .to_string();
    let ts_exp = parse_tailscale_auth_status(true, &ts_starting);
    assert_eq!(ts_exp.status, AuthProviderStatus::Expiring);
    assert_eq!(ts_exp.profile, "mbp");

    let ts_needs_login = json!({ "BackendState": "NeedsLogin" }).to_string();
    assert_eq!(
        parse_tailscale_auth_status(true, &ts_needs_login).status,
        AuthProviderStatus::NeedsLogin
    );

    let ts_stopped = json!({ "BackendState": "Stopped" }).to_string();
    assert_eq!(
        parse_tailscale_auth_status(true, &ts_stopped).status,
        AuthProviderStatus::NeedsLogin
    );

    assert_eq!(
        parse_tailscale_auth_status(true, "{not valid json").status,
        AuthProviderStatus::NeedsLogin
    );
    assert_eq!(
        parse_tailscale_auth_status(false, "").status,
        AuthProviderStatus::NeedsLogin
    );
    let ts_missing = parse_tailscale_auth_status(false, "not installed");
    assert_eq!(ts_missing.status, AuthProviderStatus::NeedsLogin);
    assert_eq!(ts_missing.profile, "not installed");
}

#[test]
fn merge_auth_providers_dedups_aliases_and_lets_authd_override() -> TestResult {
    let cli = vec![
        parse_agy_auth_status(true, "Signed in as dev@example.com (Google OAuth)."),
        parse_gh_auth_status(true, "Logged in to github.com account octocat (keyring)"),
        parse_tailscale_auth_status(
            true,
            r#"{"BackendState":"Running","Self":{"HostName":"mbp"}}"#,
        ),
    ];

    // Empty authd preserves all 3 CLI providers cleanly.
    let cli_only = merge_auth_providers(&cli, &[]);
    assert_eq!(cli_only.len(), 3);
    assert_eq!(cli_only[0].id, "gemini");
    assert_eq!(cli_only[1].id, "github");
    assert_eq!(cli_only[2].id, "tailscale");

    // authd with alias IDs ("gh", "agy") + extra provider ("claude") overrides without duplicates.
    let now_ms = 1_700_000_000_000u64;
    let authd_json = json!({
        "enabled_providers": ["gh", "agy", "claude"],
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
                "profile": "team-gemini",
                "status": "expiring",
                "tier": "tier2_resume",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 600_000
            },
            {
                "provider": "claude",
                "profile": "personal",
                "status": "fresh",
                "tier": "tier2_resume",
                "is_active": true,
                "expires_at_unix_ms": now_ms + 7_200_000
            }
        ]
    });
    let authd = map_auth_list_to_providers(authd_json.as_object().ok_or("obj")?, now_ms);
    let merged = merge_auth_providers(&cli, &authd);
    assert_eq!(merged.len(), 4);
    assert_eq!(merged[0].id, "agy");
    assert_eq!(merged[0].profile, "team-gemini");
    assert_eq!(merged[0].status, AuthProviderStatus::Expiring);
    assert_eq!(merged[1].id, "gh");
    assert_eq!(merged[1].profile, "work-org");
    assert_eq!(merged[2].id, "tailscale");
    assert_eq!(merged[2].profile, "mbp");
    assert_eq!(merged[3].id, "claude");
    Ok(())
}

#[test]
fn runtime_merges_cli_and_authd_providers_and_renders_topbar_and_popover() -> TestResult {
    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new_live(
        ManualClock::new(100),
        target,
        MockAudioBackend::new(),
        false,
        None,
    )?;

    // Initial live state has zero fake providers.
    assert!(rt.shell().top_bar().auth_providers.is_empty());

    // Probed CLI auth providers populate Top Bar (3/3) and Cmd+U Fleet Auth popover.
    let cli_all_fresh = vec![
        parse_agy_auth_status(true, "Signed in as dev@example.com (Google OAuth)."),
        parse_gh_auth_status(true, "Logged in to github.com account octocat (keyring)"),
        parse_tailscale_auth_status(
            true,
            r#"{"BackendState":"Running","Self":{"HostName":"mbp"},"CurrentTailnet":{"Name":"dev.ts.net"}}"#,
        ),
    ];
    rt.apply_cli_auth_providers(cli_all_fresh);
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
    let cli_degraded = vec![
        parse_agy_auth_status(true, "Signed in as dev@example.com (Google OAuth)."),
        parse_gh_auth_status(false, "not logged in"),
        parse_tailscale_auth_status(
            true,
            r#"{"BackendState":"Running","Self":{"HostName":"mbp"}}"#,
        ),
    ];
    rt.apply_cli_auth_providers(cli_degraded);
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
