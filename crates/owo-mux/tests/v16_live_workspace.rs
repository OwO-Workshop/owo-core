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
    map_speak_dictations, parse_gh_issues_json, parse_git_status_short, read_file_preview,
    sample_cpu_cores, sample_memory, sample_volumes, scan_workspace_files, workspace_name_from_cwd,
};
use owo_mux::render_target::{
    MetalOffscreenTarget, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use owo_mux::right_panel::{RightPanelTab, SpeakStatus};
use owo_mux::runtime_bridge::MuxRuntime;
use owo_mux::shell::{BoringShell, PtyShellAction};
use owo_mux::top_bar::AuthProviderStatus;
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

    // 1. Left rail: single LOCAL folder with 1 real shell session named after cwd + real host.
    assert!(shell.is_live_workspace());
    assert_eq!(shell.left_rail().folders().len(), 1);
    assert_eq!(shell.left_rail().folders()[0].name, "LOCAL");
    assert_eq!(shell.left_rail().sessions().len(), 1);
    let sess = &shell.left_rail().sessions()[0];
    assert_eq!(sess.name, workspace_name_from_cwd(&dir));
    assert_eq!(sess.host, "macbook");
    assert!(!shell.left_rail().habitat().is_alert);
    assert!(shell.terminal().screen().scrollback().is_empty());

    // 2. Telemetry strip omits CTX / 5H / 7D when no real agent telemetry exists.
    let (base_scene, _) =
        shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0, 1_000)?;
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
