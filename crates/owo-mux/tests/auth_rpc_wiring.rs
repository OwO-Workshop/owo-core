//! Integration tests verifying Mux Auth popover buttons enqueue real `auth.*` RPCs
//! (`auth.switch`, `auth.switch_confirm`, `auth.login`, `auth.logout`, `auth.probe`)
//! and that `MuxRuntime` / `run_owod_mux_loop` update `TopBarState` from live `owo-authd` state.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    read_frame, write_frame, ClientIdentity, CtlClient, Envelope, HelloParams, InjectBatchParams,
    InjectEvent, PeerRole, MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::render_target::MetalOffscreenTarget;
use owo_mux::runtime_bridge::{encode_auth_shell_action, run_owod_mux_loop, MuxRuntime};
use owo_mux::shell::AuthShellAction;
use owo_mux::top_bar::AuthProviderStatus;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let dir = std::env::temp_dir().join(format!("omx-auth-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self(dir))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn click_target(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        target_id: Some(id.to_owned()),
        x: 0.0,
        y: 0.0,
        button: Some("left".to_owned()),
        count: 1,
        meta: false,
    }
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        events,
        surface: None,
        extra: Map::new(),
    }
}

#[test]
fn mux_auth_popover_clicks_enqueue_real_auth_rpcs_and_apply_authd_responses(
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = ManualClock::new(1_000);
    let mut rt = MuxRuntime::new(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
    )?;

    // Seed live `auth.list` response from `owo-authd`.
    let initial_list = json!({
        "host_id": "local",
        "enabled_providers": ["claude", "gh"],
        "switch_confirm": true,
        "profiles": [
            {
                "host_id": "local",
                "provider": "claude",
                "tier": "tier2_resume",
                "profile": "personal",
                "account_label": "claude-personal",
                "status": "fresh",
                "has_credential": true,
                "is_active": true,
                "updated_at_unix_ms": 1
            },
            {
                "host_id": "local",
                "provider": "claude",
                "tier": "tier2_resume",
                "profile": "team-pro",
                "account_label": "claude-team",
                "status": "fresh",
                "has_credential": true,
                "is_active": false,
                "updated_at_unix_ms": 1
            }
        ],
        "tunnels": [],
        "pending_handoffs": []
    });
    rt.apply_auth_list(initial_list.as_object().ok_or("initial_list")?);
    assert!(rt.shell().top_bar().auth_online);

    // 1. Open Auth popover -> enqueues live `auth.probe`.
    let _ = rt
        .shell_mut()
        .inject_batch(&batch(vec![click_target("top_bar_auth")]), &clock)?;
    assert_eq!(
        rt.shell_mut().take_auth_actions(),
        vec![AuthShellAction::Probe {
            provider: None,
            profile: None,
        }]
    );

    // 2. Clicking `auth_profile_claude_team-pro` enqueues `auth.switch` (`require_immediate: false`)
    // without fabricating a local `PendingHandoff`.
    let _ = rt.shell_mut().inject_batch(
        &batch(vec![
            click_target("auth_tab_claude"),
            click_target("auth_profile_claude_team-pro"),
        ]),
        &clock,
    )?;
    assert!(
        rt.shell().top_bar().pending_handoff.is_none(),
        "live mode must wait for owo-authd auth.switch response instead of fabricating handoff"
    );
    let switch_actions = rt.shell_mut().take_auth_actions();
    assert_eq!(switch_actions.len(), 1);
    let (action_name, args) = encode_auth_shell_action(&switch_actions[0]);
    assert_eq!(action_name, "switch");
    assert_eq!(args.get("provider").and_then(Value::as_str), Some("claude"));
    assert_eq!(
        args.get("profile").and_then(Value::as_str),
        Some("team-pro")
    );
    assert_eq!(
        args.get("require_immediate").and_then(Value::as_bool),
        Some(false)
    );

    // 3. Applying `owo-authd` `awaiting_confirmation` response renders the server `handoff_id` & markdown.
    let switch_reply = json!({
        "host_id": "local",
        "provider": "claude",
        "tier": "tier2_resume",
        "target_profile": "team-pro",
        "previous_profile": "personal",
        "applied": false,
        "status": "awaiting_confirmation",
        "requires_confirm": true,
        "handoff": {
            "handoff_id": "hnd_42_1",
            "host_id": "local",
            "provider": "claude",
            "from_profile": "personal",
            "to_profile": "team-pro",
            "tier": "tier2_resume",
            "status": "pending_confirm",
            "handoff_markdown": "# Live Auth Handoff\nSwitching claude -> team-pro",
            "created_at_unix_ms": 10
        }
    });
    rt.apply_auth_switch_result(switch_reply.as_object().ok_or("switch_reply")?);
    let pending = rt
        .shell()
        .top_bar()
        .pending_handoff
        .as_ref()
        .ok_or("expected server pending handoff")?;
    assert_eq!(pending.handoff_id.as_deref(), Some("hnd_42_1"));

    // 4. Clicking `auth_handoff_confirm` enqueues `auth.switch_confirm` with exact `handoff_id` + `approve: true`.
    let _ = rt
        .shell_mut()
        .inject_batch(&batch(vec![click_target("auth_handoff_confirm")]), &clock)?;
    let confirm_actions = rt.shell_mut().take_auth_actions();
    assert_eq!(
        confirm_actions,
        vec![AuthShellAction::SwitchConfirm {
            handoff_id: "hnd_42_1".into(),
            approve: true,
        }]
    );
    let (confirm_name, confirm_args) = encode_auth_shell_action(&confirm_actions[0]);
    assert_eq!(confirm_name, "switch_confirm");
    assert_eq!(
        confirm_args.get("handoff_id").and_then(Value::as_str),
        Some("hnd_42_1")
    );
    assert_eq!(
        confirm_args.get("approve").and_then(Value::as_bool),
        Some(true)
    );

    // 5. Clicking `auth_handoff_cancel` enqueues `auth.switch_confirm` with `approve: false`.
    rt.apply_auth_switch_result(switch_reply.as_object().ok_or("switch_reply")?);
    let _ = rt
        .shell_mut()
        .inject_batch(&batch(vec![click_target("auth_handoff_cancel")]), &clock)?;
    assert_eq!(
        rt.shell_mut().take_auth_actions(),
        vec![AuthShellAction::SwitchConfirm {
            handoff_id: "hnd_42_1".into(),
            approve: false,
        }]
    );

    // 6. Clicking `auth_action_relogin` enqueues `auth.login` + `auth.probe`, and `auth_action_expire` enqueues `auth.logout`.
    let _ = rt
        .shell_mut()
        .inject_batch(&batch(vec![click_target("auth_action_relogin")]), &clock)?;
    assert_eq!(
        rt.shell_mut().take_auth_actions(),
        vec![
            AuthShellAction::Login {
                provider: "claude".into(),
                profile: "personal".into(),
            },
            AuthShellAction::Probe {
                provider: Some("claude".into()),
                profile: None,
            },
        ]
    );
    let _ = rt
        .shell_mut()
        .inject_batch(&batch(vec![click_target("auth_action_expire")]), &clock)?;
    assert_eq!(
        rt.shell_mut().take_auth_actions(),
        vec![AuthShellAction::Logout {
            provider: "claude".into(),
            profile: Some("personal".into()),
        }]
    );

    Ok(())
}

#[test]
fn live_owod_mux_loop_dispatches_auth_switch_and_confirm_and_hydrates_topbar(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = ScratchDir::new("live-loop")?;
    let sock_path = dir.0.join("owod.sock");

    let hub = MicrokernelHub::open(HubConfig::in_dir(&dir.0))?;
    let mut server = HubServer::bind(&sock_path, hub)?;

    let received_actions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let active_profile = Arc::new(Mutex::new("personal".to_owned()));
    let auth_stop = Arc::new(AtomicBool::new(false));
    let auth_stop_thread = Arc::clone(&auth_stop);
    let auth_actions_thread = Arc::clone(&received_actions);
    let active_prof_thread = Arc::clone(&active_profile);
    let auth_sock = sock_path.clone();

    let auth_handle = thread::spawn(move || -> Result<(), String> {
        let mut client =
            CtlClient::connect(&auth_sock, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        let hello = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: PROTOCOL_VERSION,
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                instance_id: "mock-auth-mux-test".to_owned(),
                version: "2.0.0".to_owned(),
                pid: std::process::id(),
                service_id: Some("auth".to_owned()),
            },
            capabilities: vec!["state".to_owned()],
            features: Vec::new(),
            required_features: Vec::new(),
        };
        let _ = client.handshake(&hello).map_err(|e| e.to_string())?;
        let reg = json!({
            "service_id": "auth",
            "version": "2.0.0",
            "pid": std::process::id(),
            "capabilities": ["state"],
            "abilities": {
                "commands": [
                    { "name": "auth.list", "description": "list", "input_schema": {"type":"object"}, "output_schema": {"type":"object"}, "risk_tier": "read_only", "requires_approval": false, "async_job": false, "idempotent": true, "deprecated": false },
                    { "name": "auth.switch", "description": "switch", "input_schema": {"type":"object"}, "output_schema": {"type":"object"}, "risk_tier": "write", "requires_approval": false, "async_job": false, "idempotent": false, "deprecated": false },
                    { "name": "auth.switch_confirm", "description": "confirm", "input_schema": {"type":"object"}, "output_schema": {"type":"object"}, "risk_tier": "write", "requires_approval": true, "async_job": false, "idempotent": false, "deprecated": false },
                    { "name": "auth.probe", "description": "probe", "input_schema": {"type":"object"}, "output_schema": {"type":"object"}, "risk_tier": "write", "requires_approval": false, "async_job": false, "idempotent": true, "deprecated": false }
                ],
                "events": [],
                "surfaces": [],
                "macro_layers": []
            }
        });
        let _ = client
            .call(
                "service.register",
                reg.as_object().cloned().ok_or_else(|| "reg".to_owned())?,
            )
            .map_err(|e| e.to_string())?;
        let mut stream = client.into_inner();
        let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
        let mut pending_confirm = false;
        while !auth_stop_thread.load(Ordering::Acquire) {
            match read_frame(&mut stream, MAX_FRAME_BYTES) {
                Ok(Envelope::Req { id, method, params }) if method == "service.call" => {
                    let action = params
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if let Ok(mut g) = auth_actions_thread.lock() {
                        g.push(action.clone());
                    }
                    let cur_prof = active_prof_thread
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "personal".to_owned());
                    let res = match action.as_str() {
                        "switch" => {
                            pending_confirm = true;
                            json!({
                                "host_id": "local",
                                "provider": "claude",
                                "tier": "tier2_resume",
                                "target_profile": "team-pro",
                                "previous_profile": cur_prof,
                                "applied": false,
                                "status": "awaiting_confirmation",
                                "requires_confirm": true,
                                "handoff": {
                                    "handoff_id": "hnd_live_1",
                                    "host_id": "local",
                                    "provider": "claude",
                                    "from_profile": "personal",
                                    "to_profile": "team-pro",
                                    "tier": "tier2_resume",
                                    "status": "pending_confirm",
                                    "handoff_markdown": "# Live Handoff\nclaude -> team-pro",
                                    "created_at_unix_ms": 100
                                }
                            })
                        }
                        "switch_confirm" => {
                            pending_confirm = false;
                            if let Ok(mut g) = active_prof_thread.lock() {
                                *g = "team-pro".to_owned();
                            }
                            json!({
                                "host_id": "local",
                                "provider": "claude",
                                "tier": "tier2_resume",
                                "target_profile": "team-pro",
                                "previous_profile": "personal",
                                "applied": true,
                                "status": "completed",
                                "requires_confirm": false
                            })
                        }
                        "probe" => json!({ "host_id": "local", "probed_count": 1, "results": [] }),
                        _ => {
                            let prof_now = active_prof_thread
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_else(|_| "personal".to_owned());
                            let handoffs = if pending_confirm {
                                json!([{
                                    "handoff_id": "hnd_live_1",
                                    "host_id": "local",
                                    "provider": "claude",
                                    "from_profile": "personal",
                                    "to_profile": "team-pro",
                                    "tier": "tier2_resume",
                                    "status": "pending_confirm",
                                    "handoff_markdown": "# Live Handoff\nclaude -> team-pro",
                                    "created_at_unix_ms": 100
                                }])
                            } else {
                                json!([])
                            };
                            json!({
                                "host_id": "local",
                                "enabled_providers": ["claude"],
                                "switch_confirm": true,
                                "profiles": [
                                    {
                                        "host_id": "local",
                                        "provider": "claude",
                                        "tier": "tier2_resume",
                                        "profile": "personal",
                                        "account_label": "claude-personal",
                                        "status": "fresh",
                                        "has_credential": true,
                                        "is_active": prof_now == "personal",
                                        "updated_at_unix_ms": 1
                                    },
                                    {
                                        "host_id": "local",
                                        "provider": "claude",
                                        "tier": "tier2_resume",
                                        "profile": "team-pro",
                                        "account_label": "claude-team",
                                        "status": "fresh",
                                        "has_credential": true,
                                        "is_active": prof_now == "team-pro",
                                        "updated_at_unix_ms": 2
                                    }
                                ],
                                "tunnels": [],
                                "pending_handoffs": handoffs
                            })
                        }
                    };
                    let _ = write_frame(
                        &mut stream,
                        &Envelope::ResOk {
                            id,
                            result: res.as_object().cloned().unwrap_or_default(),
                        },
                        MAX_FRAME_BYTES,
                    );
                }
                Ok(Envelope::Ping { ts_ms }) => {
                    let _ = write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                }
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        Ok(())
    });

    thread::sleep(Duration::from_millis(80));

    let rt = Arc::new(Mutex::new(MuxRuntime::new_live(
        ManualClock::new(1_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        false,
        Some(dir.0.clone()),
    )?));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_stop_thread = Arc::clone(&mux_stop);
    let rt_thread = Arc::clone(&rt);
    let mux_sock = sock_path.clone();
    let mux_handle =
        thread::spawn(move || run_owod_mux_loop(&mux_sock, rt_thread, mux_stop_thread));

    // Wait for initial `auth.list` hydration in `TopBarState`.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Ok(guard) = rt.lock() {
            if guard
                .shell()
                .top_bar()
                .auth_providers
                .iter()
                .any(|p| p.id == "claude" && p.profile == "personal")
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Click Auth pill -> select `claude` -> click `team-pro` profile.
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        let _ = guard.inject(&batch(vec![
            click_target("top_bar_auth"),
            click_target("auth_tab_claude"),
            click_target("auth_profile_claude_team-pro"),
        ]))?;
    }

    // Wait for live `auth.switch` reply to populate `pending_handoff` with server `hnd_live_1`.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(guard) = rt.lock() {
            if guard
                .shell()
                .top_bar()
                .pending_handoff
                .as_ref()
                .and_then(|h| h.handoff_id.as_deref())
                == Some("hnd_live_1")
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    {
        let guard = rt.lock().map_err(|_| "rt lock")?;
        assert_eq!(
            guard
                .shell()
                .top_bar()
                .pending_handoff
                .as_ref()
                .and_then(|h| h.handoff_id.as_deref()),
            Some("hnd_live_1")
        );
    }

    // Click `auth_handoff_confirm` -> dispatches `auth.switch_confirm` -> refreshes `auth.list`.
    {
        let mut guard = rt.lock().map_err(|_| "rt lock")?;
        let _ = guard.inject(&batch(vec![click_target("auth_handoff_confirm")]))?;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(guard) = rt.lock() {
            if guard.shell().top_bar().pending_handoff.is_none()
                && guard.shell().top_bar().auth_providers.iter().any(|p| {
                    p.id == "claude"
                        && p.profile == "team-pro"
                        && p.status == AuthProviderStatus::Fresh
                })
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    {
        let guard = rt.lock().map_err(|_| "rt lock")?;
        let claude = guard
            .shell()
            .top_bar()
            .auth_providers
            .iter()
            .find(|p| p.id == "claude")
            .ok_or("claude provider missing")?;
        assert_eq!(claude.profile, "team-pro");
        assert_eq!(claude.status, AuthProviderStatus::Fresh);
        assert!(guard.shell().top_bar().pending_handoff.is_none());
    }

    let seen = received_actions.lock().map_err(|_| "lock")?.clone();
    assert!(seen.iter().any(|a| a == "switch"));
    assert!(seen.iter().any(|a| a == "switch_confirm"));

    mux_stop.store(true, Ordering::Release);
    auth_stop.store(true, Ordering::Release);
    server.stop();
    let _ = mux_handle.join();
    let _ = auth_handle.join();
    Ok(())
}
