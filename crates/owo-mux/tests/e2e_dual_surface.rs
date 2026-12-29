//! Headless Dual-Surface Chord->Jump E2E, Standalone OwO Pad, and Live Binary Integration Tests
//! (`OwO-Workshop/owo-core-v2#12`, `CHARTER.md` §§5, 6, 9, 10).

mod common;

use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_buddyd::{BuddyService, BuddyServiceConfig, run_owod_service_loop as run_buddy_loop};
use owo_ctl::{
    AbilityManifest, ClientIdentity, Clock, CommandSpec, CtlClient, Envelope, EventSpec,
    EventSubscribeParams, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, HelloParams, InjectBatchParams,
    InjectEvent, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR, PeerAuthPolicy, PeerRole, PollInterest, RegisterParams, RiskTier,
    ServiceCallParams, StateGetParams, SurfaceSpec, read_frame, wait_ready, write_frame,
};
use owo_hw_broker::{
    DEFAULT_PSRAM_BUDGET_BYTES, HwBroker, HwBrokerConfig,
    run_owod_service_loop as run_hw_loop,
};
use owo_mux::ChromeStyle;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::LiveClockCatchUp;
use owo_mux::headless::DEFAULT_BORING_SKIN;
use owo_mux::render_target::{DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MetalOffscreenTarget};
use owo_mux::runtime_bridge::{MuxRuntime, run_owod_mux_loop};
use owo_mux::shell::WindowSurfaceSeam;
use owo_packs::png_crc32;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, io::Error> {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owoe2e-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(mut cmd: Command) -> io::Result<Self> {
        let child = cmd.spawn()?;
        Ok(Self(Some(child)))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Debug)]
struct SharedManualClock {
    now_ms: AtomicU64,
    live_anchor: Mutex<Option<Instant>>,
}

impl SharedManualClock {
    const fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
            live_anchor: Mutex::new(None),
        }
    }
}

impl Clock for SharedManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.now_ms.fetch_add(ms, Ordering::AcqRel);
    }
}

impl LiveClockCatchUp for SharedManualClock {
    fn catch_up_live(&self) {
        let Ok(mut anchor) = self.live_anchor.lock() else {
            return;
        };
        let now = Instant::now();
        match *anchor {
            None => *anchor = Some(now),
            Some(prev) => {
                let delta_ms = u64::try_from(now.saturating_duration_since(prev).as_millis())
                    .unwrap_or(u64::MAX);
                if delta_ms > 0 {
                    self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
                    *anchor = Some(prev + Duration::from_millis(delta_ms));
                }
            }
        }
    }
}

#[derive(Clone)]
struct ArcClockAdapter(Arc<SharedManualClock>);

impl Clock for ArcClockAdapter {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

impl LiveClockCatchUp for ArcClockAdapter {
    fn catch_up_live(&self) {
        self.0.catch_up_live();
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn discover_swift_macros_binary() -> Option<PathBuf> {
    let explicit = env::var("OWO_MACROS_BIN").ok()?;
    if explicit.is_empty() {
        return None;
    }
    let path = PathBuf::from(explicit);
    path.is_file().then_some(path)
}

fn make_valid_png(width: u32, height: u32, seed_byte: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    push_png_chunk(&mut out, *b"IHDR", &ihdr);
    let idat = [0x78, 0x9C, 0x63, seed_byte, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01];
    push_png_chunk(&mut out, *b"IDAT", &idat);
    push_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn seed_pincer_buddy_pack(buddy_root: &Path) -> TestResult {
    let dir = buddy_root.join("global").join("buddies").join("pincer");
    fs::create_dir_all(&dir)?;
    let spec_pincer = workspace_root().join("spec/buddies/pincer/buddy.json");
    let json_bytes = fs::read(spec_pincer)?;
    fs::write(dir.join("buddy.json"), json_bytes)?;
    fs::write(dir.join("sheet.png"), make_valid_png(512, 256, 42))?;
    Ok(())
}

fn assert_valid_png_dims(bytes: &[u8], expected_w: u32, expected_h: u32) -> TestResult {
    if bytes.len() < 33 {
        return Err(format!("PNG too small: {} bytes", bytes.len()).into());
    }
    if bytes[..8] != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Err("invalid PNG header signature".into());
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("missing IHDR chunk".into());
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if (w, h) != (expected_w, expected_h) {
        return Err(format!("PNG dimensions {w}x{h} != {expected_w}x{expected_h}").into());
    }
    Ok(())
}

fn connect_client(socket_path: &Path, instance_id: &str) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: instance_id.to_owned(),
        },
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn call_service(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let call = ServiceCallParams {
        service_id: service_id.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(3_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let map = match serde_json::to_value(&call)? {
        Value::Object(m) => m,
        _ => return Err("ServiceCallParams must serialize to JSON object".into()),
    };
    Ok(client.call("service.call", map)?)
}

fn wait_for_service(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    timeout: Duration,
) -> TestResult {
    let deadline = Instant::now() + timeout;
    loop {
        let res = client.call("service.discover", Map::new())?;
        if let Some(products) = res.get("products").and_then(Value::as_array) {
            if products
                .iter()
                .any(|p| p.get("service_id").and_then(Value::as_str) == Some(service_id))
            {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for service '{service_id}'").into());
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn run_macro_chord_bridge(
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
    register_macros_service: bool,
    fired_counter: Arc<AtomicU64>,
) -> Result<(), String> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(3),
        &PeerAuthPolicy::default(),
    )
    .map_err(|e| format!("macros bridge connect: {e}"))?;
    let role = if register_macros_service {
        PeerRole::Product
    } else {
        PeerRole::Client
    };
    let svc_opt = if register_macros_service {
        Some("macros".to_owned())
    } else {
        None
    };
    client
        .handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role,
            client: ClientIdentity {
                service_id: svc_opt,
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                instance_id: "owo-macros-bridge".to_owned(),
            },
            capabilities: vec!["commands".into(), "events".into(), "state".into()],
            features: vec![FEATURE_RPC_CANCEL.into()],
            required_features: Vec::new(),
        })
        .map_err(|e| format!("macros bridge handshake: {e}"))?;

    let sub = EventSubscribeParams {
        topics: vec!["hw.input.key".to_owned()],
        hub_epoch: None,
        since_seq: None,
        extra: Map::new(),
    };
    let sub_map = match serde_json::to_value(&sub) {
        Ok(Value::Object(m)) => m,
        _ => return Err("serialize event subscribe".into()),
    };
    client
        .call("events.subscribe", sub_map)
        .map_err(|e| format!("macros subscribe: {e}"))?;

    if register_macros_service {
        let mut empty_schema = Map::new();
        empty_schema.insert("type".into(), Value::String("object".into()));
        let manifest = AbilityManifest {
            commands: vec![CommandSpec {
                name: "macros.status".to_owned(),
                description: "Wire-faithful macros chord bridge status".to_owned(),
                input_schema: empty_schema.clone(),
                output_schema: empty_schema,
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: None,
                extra: Map::new(),
            }],
            events: vec![EventSpec {
                topic: "macros.fired".to_owned(),
                description: "Emitted when a chord macro fires".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            }],
            surfaces: vec![SurfaceSpec {
                surface: "macros".to_owned(),
                path: None,
                title: "OwO Macros".to_owned(),
                description: "Wire-faithful macros chord bridge".to_owned(),
                route_params: Vec::new(),
                supports_capture: false,
                supports_inject: true,
                extra: Map::new(),
            }],
            macro_layers: Vec::new(),
            extra: Map::new(),
        };
        let reg = RegisterParams {
            service_id: "macros".to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into(), "events".into(), "state".into()],
            abilities: manifest,
            extra: Map::new(),
        };
        let reg_map = match serde_json::to_value(&reg) {
            Ok(Value::Object(m)) => m,
            _ => return Err("serialize register".into()),
        };
        client
            .call("service.register", reg_map)
            .map_err(|e| format!("macros register: {e}"))?;
    }

    let max_frame_bytes = client.max_frame_bytes();
    let mut stream = client.into_inner();
    let mut down_times: [Option<u64>; 3] = [None, None, None];
    let mut req_id = 10_001u64;

    while !shutdown.load(Ordering::Acquire) {
        match wait_ready(stream.as_raw_fd(), PollInterest::Readable, Duration::from_millis(20)) {
            Ok(r) if r.readable => {}
            Ok(r) if r.hangup => return Ok(()),
            Ok(_) => continue,
            Err(e) => return Err(format!("wait_ready: {e}")),
        }
        let env = match read_frame(&mut stream, max_frame_bytes) {
            Ok(e) => e,
            Err(_) => return Ok(()),
        };
        match env {
            Envelope::Ping { ts_ms } => {
                let _ = write_frame(&mut stream, &Envelope::Pong { ts_ms }, max_frame_bytes);
            }
            Envelope::Req { id, method, .. } if method == "service.call" => {
                let mut res = Map::new();
                res.insert("service_id".into(), Value::String("macros".into()));
                res.insert("fired".into(), Value::from(fired_counter.load(Ordering::Acquire)));
                let _ = write_frame(&mut stream, &Envelope::ResOk { id, result: res }, max_frame_bytes);
            }
            Envelope::Notify { method, params, .. } if method == "event.emit" => {
                if params.get("topic").and_then(Value::as_str) != Some("hw.input.key") {
                    continue;
                }
                let Some(payload) = params.get("payload").and_then(Value::as_object) else {
                    continue;
                };
                let key_id = payload.get("key_id").and_then(Value::as_str).unwrap_or("");
                let pressed = payload.get("pressed").and_then(Value::as_bool).unwrap_or(false);
                let ts = payload.get("timestamp_ms").and_then(Value::as_u64).unwrap_or(0);
                let idx = match key_id {
                    "k1" => 0usize,
                    "k2" => 1usize,
                    "k3" => 2usize,
                    _ => continue,
                };
                if !pressed {
                    down_times[idx] = None;
                    continue;
                }
                down_times[idx] = Some(ts);
                if let [Some(t1), Some(t2), Some(t3)] = down_times {
                    let min_t = t1.min(t2).min(t3);
                    let max_t = t1.max(t2).max(t3);
                    if max_t.saturating_sub(min_t) <= 60 {
                        down_times = [None, None, None];
                        let stack = if register_macros_service {
                            vec!["macros".to_owned()]
                        } else {
                            Vec::new()
                        };
                        let start_call = ServiceCallParams {
                            service_id: "buddy".to_owned(),
                            action: "minigame_start".to_owned(),
                            arguments: json!({ "game_id": "crabby-jump", "seed": 7 })
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            timeout_ms: Some(1_000),
                            call_stack: stack.clone(),
                            deadline_unix_ms: None,
                            idempotency_key: None,
                            target_host: None,
                            approval_token: None,
                        };
                        if let Ok(Value::Object(m)) = serde_json::to_value(&start_call) {
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::Req {
                                    id: req_id,
                                    method: "service.call".to_owned(),
                                    params: m,
                                },
                                max_frame_bytes,
                            );
                            req_id += 2;
                        }
                        let jump_call = ServiceCallParams {
                            service_id: "buddy".to_owned(),
                            action: "minigame_input".to_owned(),
                            arguments: json!({ "input": "jump" })
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            timeout_ms: Some(1_000),
                            call_stack: stack,
                            deadline_unix_ms: None,
                            idempotency_key: None,
                            target_host: None,
                            approval_token: None,
                        };
                        if let Ok(Value::Object(m)) = serde_json::to_value(&jump_call) {
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::Req {
                                    id: req_id,
                                    method: "service.call".to_owned(),
                                    params: m,
                                },
                                max_frame_bytes,
                            );
                            req_id += 2;
                        }
                        let mut log_params = Map::new();
                        log_params.insert("service".into(), Value::String("macros".into()));
                        log_params.insert("kind".into(), Value::String("event".into()));
                        log_params.insert("message".into(), Value::String("macro.fired".into()));
                        log_params.insert(
                            "payload".into(),
                            json!({ "event": "macro.fired", "binding_id": "chord-3", "keys": ["k1", "k2", "k3"] }),
                        );
                        let _ = write_frame(
                            &mut stream,
                            &Envelope::Notify {
                                method: "log.emit".to_owned(),
                                seq: None,
                                ts_ms: None,
                                params: log_params,
                            },
                            max_frame_bytes,
                        );
                        fired_counter.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn chord_three_keys_triggers_dual_capture_jump_parity_and_invariant_layout() -> TestResult {
    let tmp = TempDir::new("dual-surface")?;
    let hub_dir = tmp.path().join("hub");
    let buddy_root = tmp.path().join("buddy");
    let captures_dir = tmp.path().join("owo-home");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&captures_dir)?;
    seed_pincer_buddy_pack(&buddy_root)?;

    let sock_path = hub_dir.join("owod.sock");
    let shared_clock = Arc::new(SharedManualClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&shared_clock) as _;

    let hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(&hub_dir), Arc::clone(&clock_dyn))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let shutdown = Arc::new(AtomicBool::new(false));

    // Pin the baseline before Mux can queue its own delayed config seed.
    let mut admin = connect_client(&sock_path, "e2e-admin")?;
    admin.call(
        "config.set",
        Map::from_iter([(
            "entries".into(),
            json!([
                { "key": "display.biome", "value": "slate-dark" }
            ]),
        )]),
    )?;

    let hw_broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(captures_dir.clone()),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock_dyn),
    )?;
    let hw_arc = Arc::new(Mutex::new(hw_broker));
    let hw_thread = {
        let sock = sock_path.clone();
        let broker = Arc::clone(&hw_arc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || {
            let _ = run_hw_loop(&sock, broker, stop);
        })
    };

    common::stage_shipped_packs_in_owo_home(&captures_dir)?;
    let metal = MetalOffscreenTarget::new()?;
    let mux_rt = MuxRuntime::new(
        ArcClockAdapter(Arc::clone(&shared_clock)),
        metal,
        MockAudioBackend::new(),
    )?
    .with_owo_home(captures_dir.clone());
    let mux_arc = Arc::new(Mutex::new(mux_rt));
    let mux_thread = {
        let sock = sock_path.clone();
        let rt = Arc::clone(&mux_arc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || {
            let _ = run_owod_mux_loop(&sock, rt, stop);
        })
    };

    let swift_bin = discover_swift_macros_binary();
    if env::var("OWO_E2E_REQUIRE_SWIFT_MACROS").ok().as_deref() == Some("1")
        && swift_bin.is_none()
    {
        return Err("OWO_E2E_REQUIRE_SWIFT_MACROS=1 set but Swift owo-macrosd binary was not found".into());
    }
    let mut _swift_child: Option<ChildGuard> = None;
    let swift_active = if let Some(ref bin) = swift_bin {
        let self_check_out = Command::new(bin)
            .arg("--self-check")
            .env("HOME", tmp.path())
            .env("OWO_HOME", tmp.path())
            .env("OWO_LAUNCHCTL", "forbid")
            .output()?;
        if !self_check_out.status.success() {
            return Err(format!(
                "real Swift owo-macrosd --self-check failed: {}",
                String::from_utf8_lossy(&self_check_out.stderr)
            )
            .into());
        }
        let sc_json: Value = serde_json::from_slice(&self_check_out.stdout)?;
        assert_eq!(sc_json.get("chord_dispatched"), Some(&Value::Bool(true)));
        assert_eq!(sc_json.get("log_message"), Some(&Value::String("macro.fired".into())));

        let mut cmd = Command::new(bin);
        cmd.arg("--socket")
            .arg(&sock_path)
            .env("HOME", tmp.path())
            .env("OWO_HOME", tmp.path())
            .env("OWO_LAUNCHCTL", "forbid")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        _swift_child = Some(ChildGuard::spawn(cmd)?);
        true
    } else {
        false
    };

    let macro_fired = Arc::new(AtomicU64::new(0));
    let macro_thread = {
        let sock = sock_path.clone();
        let stop = Arc::clone(&shutdown);
        let fired = Arc::clone(&macro_fired);
        let register_as_macros = !swift_active;
        thread::spawn(move || {
            let _ = run_macro_chord_bridge(&sock, stop, register_as_macros, fired);
        })
    };

    wait_for_service(&mut admin, "hw", Duration::from_secs(3))?;
    wait_for_service(&mut admin, "mux", Duration::from_secs(3))?;
    wait_for_service(&mut admin, "macros", Duration::from_secs(3))?;

    if swift_active {
        let macro_status = call_service(&mut admin, "macros", "status", Map::new())?;
        assert_eq!(macro_status.get("service_id"), Some(&Value::String("macros".into())));
    }

    let boring_mux_cap = call_service(
        &mut admin,
        "mux",
        "capture",
        json!({
            "surface": "mux",
            "width": DEFAULT_CAPTURE_WIDTH,
            "height": DEFAULT_CAPTURE_HEIGHT,
            "scale": 1.0,
            "include_layout_rects": true
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;
    assert_eq!(boring_mux_cap.get("display_mode"), Some(&Value::String("boring".into())));
    assert_eq!(
        boring_mux_cap.get("skin"),
        Some(&Value::String(DEFAULT_BORING_SKIN.to_owned()))
    );
    let boring_rects_json = boring_mux_cap
        .get("layout_rects")
        .cloned()
        .ok_or("missing layout_rects on boring capture")?;

    // Activate Tier 0 baseline display lease so `hw.display_active == true` (mirrors `owo-stats`
    // parking fallback on a connected Terminal) before `owo-buddyd` enters Fun mode.
    let _tier0_lease = call_service(
        &mut admin,
        "hw",
        "lease_acquire",
        json!({
            "tier": 0,
            "owner_id": "e2e-tier0-fallback",
            "owner_pid": std::process::id().max(1),
            "pidversion": 1,
            "ttl_ms": 30_000,
            "audio_policy": "allow"
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let _ = admin.call(
        "config.set",
        json!({
            "entries": [
                { "key": "display.biome", "value": "deep-ocean" },
                { "key": "buddy.enabled", "value": true }
            ]
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let mut buddy_cfg = BuddyServiceConfig::new(buddy_root);
    buddy_cfg.display_biome = "deep-ocean".to_owned();
    buddy_cfg.buddy_enabled = true;
    let (buddy_svc, _) = BuddyService::new_manual(buddy_cfg, Arc::clone(&clock_dyn))?;
    let buddy_arc = Arc::new(Mutex::new(buddy_svc));
    let buddy_thread = {
        let sock = sock_path.clone();
        let svc = Arc::clone(&buddy_arc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || {
            let _ = run_buddy_loop(&sock, svc, stop);
        })
    };

    wait_for_service(&mut admin, "buddy", Duration::from_secs(3))?;
    let fun_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st = call_service(&mut admin, "mux", "status", Map::new())?;
        let buddy_attached = buddy_arc.lock().map_err(|_| "buddy lock poisoned")?.shm_stream_count() > 0;
        if st.get("chrome_style").and_then(Value::as_str) == Some("pixel")
            && st.get("shm_attached").and_then(Value::as_bool) == Some(true)
            && buddy_attached
        {
            break;
        }
        if Instant::now() >= fun_deadline {
            return Err(format!("timed out waiting for Pixel habitat stream, buddy_attached={buddy_attached}, mux={st:?}").into());
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Settle the virtual OwO Terminal (250ms USB settle) BEFORE taking baseline captures so
    // `before_hw_packets` excludes any pre-chord deferred ambient packets.
    let _ = call_service(
        &mut admin,
        "hw",
        "inject",
        serde_json::to_value(&InjectBatchParams {
            surface: Some("hw".into()),
            events: vec![InjectEvent::AdvanceMs { ms: 260 }],
            extra: Map::new(),
        })?
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let before_hw_status = call_service(&mut admin, "hw", "status", Map::new())?;
    let before_hw_packets = before_hw_status
        .get("terminal_packets_sent")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let before_buddy_status = call_service(&mut admin, "buddy", "status", Map::new())?;
    let before_buddy_draws = before_buddy_status
        .get("hw")
        .and_then(|h| h.get("draw_calls"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let before_hw_cap = call_service(
        &mut admin,
        "hw",
        "capture",
        json!({ "surface": "hw", "include_layout_rects": true })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    )?;
    let before_mux_cap = call_service(
        &mut admin,
        "mux",
        "capture",
        json!({
            "surface": "mux",
            "width": DEFAULT_CAPTURE_WIDTH,
            "height": DEFAULT_CAPTURE_HEIGHT,
            "scale": 1.0,
            "include_layout_rects": true
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let _ = call_service(
        &mut admin,
        "hw",
        "inject",
        serde_json::to_value(&InjectBatchParams {
            surface: Some("hw".into()),
            events: vec![
                InjectEvent::HardwareKey {
                    key_id: "k1".into(),
                    pressed: true,
                },
                InjectEvent::AdvanceMs { ms: 20 },
                InjectEvent::HardwareKey {
                    key_id: "k2".into(),
                    pressed: true,
                },
                InjectEvent::AdvanceMs { ms: 20 },
                InjectEvent::HardwareKey {
                    key_id: "k3".into(),
                    pressed: true,
                },
            ],
            extra: Map::new(),
        })?
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let jump_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let mg_state = admin.call(
            "state.get",
            serde_json::to_value(&StateGetParams {
                service_id: Some("buddy".into()),
                key: Some("buddy.minigame".into()),
                host_id: None,
            })?
            .as_object()
            .cloned()
            .unwrap_or_default(),
        )?;
        let hw_status = call_service(&mut admin, "hw", "status", Map::new())?;
        let buddy_status = call_service(&mut admin, "buddy", "status", Map::new())?;
        let mg_tick = mg_state
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|e| e.get("payload"))
            .and_then(|p| p.get("tick"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let hw_tier = hw_status
            .get("display_active")
            .and_then(|d| d.get("active_tier"))
            .and_then(Value::as_u64);
        let hw_packets = hw_status
            .get("terminal_packets_sent")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let buddy_hw_tier = buddy_status
            .get("hw")
            .and_then(|h| h.get("active_tier"))
            .and_then(Value::as_u64);
        let buddy_draws = buddy_status
            .get("hw")
            .and_then(|h| h.get("draw_calls"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if macro_fired.load(Ordering::Acquire) >= 1
            && mg_tick >= 1
            && hw_tier == Some(2)
            && buddy_hw_tier == Some(2)
            && buddy_draws > before_buddy_draws
            && hw_packets > before_hw_packets
        {
            break;
        }
        if Instant::now() >= jump_deadline {
            return Err(format!(
                "timed out waiting for chord->jump state: fired={}, mg_tick={mg_tick}, hw_tier={hw_tier:?}, buddy_hw_tier={buddy_hw_tier:?}, buddy_draws={buddy_draws} (before={before_buddy_draws}), hw_packets={hw_packets} (before={before_hw_packets})",
                macro_fired.load(Ordering::Acquire)
            )
            .into());
        }
        thread::sleep(Duration::from_millis(20));
    }

    let after_hw_cap = call_service(
        &mut admin,
        "hw",
        "capture",
        json!({ "surface": "hw", "include_layout_rects": true })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    )?;
    let after_mux_cap = call_service(
        &mut admin,
        "mux",
        "capture",
        json!({
            "surface": "mux",
            "width": DEFAULT_CAPTURE_WIDTH,
            "height": DEFAULT_CAPTURE_HEIGHT,
            "scale": 1.0,
            "include_layout_rects": true
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;

    let hw_before_path = before_hw_cap.get("png_path").and_then(Value::as_str).ok_or("missing hw png_path")?;
    let hw_after_path = after_hw_cap.get("png_path").and_then(Value::as_str).ok_or("missing hw jump png_path")?;
    let _mux_before_path = before_mux_cap.get("png_path").and_then(Value::as_str).ok_or("missing mux png_path")?;
    let mux_after_path = after_mux_cap.get("png_path").and_then(Value::as_str).ok_or("missing mux jump png_path")?;
    let mux_boring_path = boring_mux_cap.get("png_path").and_then(Value::as_str).ok_or("missing mux boring png_path")?;

    let hw_after_png = fs::read(hw_after_path)?;
    let mux_after_png = fs::read(mux_after_path)?;
    assert_valid_png_dims(&hw_after_png, 600, 450)?;
    assert_valid_png_dims(&mux_after_png, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)?;
    assert_ne!(
        before_hw_cap.get("sha256"),
        after_hw_cap.get("sha256"),
        "hw.capture PNG must reflect jump render"
    );
    assert_ne!(
        before_mux_cap.get("sha256"),
        after_mux_cap.get("sha256"),
        "mux.capture PNG must reflect shm SlotCanvas jump render"
    );
    assert_ne!(
        boring_mux_cap.get("sha256"),
        after_mux_cap.get("sha256"),
        "Fun jump mux.capture must differ visually from Boring boot"
    );
    assert_eq!(
        after_mux_cap.get("layout_rects"),
        Some(&boring_rects_json),
        "Variant #16 layout_rects MUST remain strictly §3.4 invariant across Boring and Fun jump!"
    );

    if let Ok(proof_dir) = env::var("OWO_E2E_PROOF_DIR") {
        if !proof_dir.is_empty() {
            let dir = PathBuf::from(proof_dir);
            fs::create_dir_all(&dir)?;
            fs::copy(hw_before_path, dir.join("hw_before.png"))?;
            fs::copy(hw_after_path, dir.join("hw_jump.png"))?;
            fs::copy(mux_boring_path, dir.join("mux_boring.png"))?;
            fs::copy(mux_after_path, dir.join("mux_jump.png"))?;
            let report = json!({
                "swift_owo_macrosd_exercised": swift_active,
                "swift_bin": swift_bin.as_ref().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
                "macro_fired_count": macro_fired.load(Ordering::Acquire),
                "hw_before_sha256": before_hw_cap.get("sha256"),
                "hw_jump_sha256": after_hw_cap.get("sha256"),
                "mux_boring_sha256": boring_mux_cap.get("sha256"),
                "mux_jump_sha256": after_mux_cap.get("sha256"),
                "layout_rects_invariant": true,
            });
            fs::write(dir.join("e2e_dual_capture.json"), serde_json::to_vec_pretty(&report)?)?;
        }
    }

    shutdown.store(true, Ordering::Release);
    drop(_swift_child);
    drop(admin);
    let _ = hw_thread.join();
    let _ = buddy_thread.join();
    let _ = mux_thread.join();
    let _ = macro_thread.join();
    server.stop();
    Ok(())
}

#[test]
fn standalone_virtual_pad_operates_with_zero_terminals_over_owod() -> TestResult {
    let tmp = TempDir::new("standalone-pad")?;
    let hub_dir = tmp.path().join("hub");
    let captures_dir = tmp.path().join("owo-home");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&captures_dir)?;

    let sock_path = hub_dir.join("owod.sock");
    let shared_clock = Arc::new(SharedManualClock::new(5_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&shared_clock) as _;

    let hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(&hub_dir), Arc::clone(&clock_dyn))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    let shutdown = Arc::new(AtomicBool::new(false));

    let hw_broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: false,
            owo_home: Some(captures_dir),
            socket_path: Some(sock_path.clone()),
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock_dyn),
    )?;
    let hw_arc = Arc::new(Mutex::new(hw_broker));
    let hw_thread = {
        let sock = sock_path.clone();
        let broker = Arc::clone(&hw_arc);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || {
            let _ = run_hw_loop(&sock, broker, stop);
        })
    };

    let mut client = connect_client(&sock_path, "pad-admin")?;
    let mut listener = connect_client(&sock_path, "pad-listener")?;
    wait_for_service(&mut client, "hw", Duration::from_secs(3))?;
    let status = call_service(&mut client, "hw", "status", Map::new())?;
    assert_eq!(status.get("pad_connected"), Some(&Value::Bool(true)));
    assert_eq!(status.get("terminal_connected"), Some(&Value::Bool(false)));

    let sub = EventSubscribeParams {
        topics: vec!["hw.input.key".to_owned()],
        hub_epoch: None,
        since_seq: None,
        extra: Map::new(),
    };
    let sub_map = match serde_json::to_value(&sub)? {
        Value::Object(m) => m,
        _ => return Err("serialize sub".into()),
    };
    let _ = listener.call("events.subscribe", sub_map)?;

    let inject_res = call_service(
        &mut client,
        "hw",
        "inject",
        serde_json::to_value(&InjectBatchParams {
            surface: Some("hw".into()),
            events: vec![
                InjectEvent::HardwareKey {
                    key_id: "k1".into(),
                    pressed: true,
                },
                InjectEvent::AdvanceMs { ms: 20 },
                InjectEvent::HardwareKey {
                    key_id: "k2".into(),
                    pressed: true,
                },
                InjectEvent::AdvanceMs { ms: 20 },
                InjectEvent::HardwareKey {
                    key_id: "k3".into(),
                    pressed: true,
                },
            ],
            extra: Map::new(),
        })?
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )?;
    let emitted = inject_res
        .get("events_emitted")
        .and_then(Value::as_array)
        .ok_or("missing events_emitted")?;
    assert_eq!(emitted.len(), 3);
    let last = emitted[2]
        .as_object()
        .ok_or("3-key inject must emit a k3 edge")?;
    assert_eq!(last.get("key_id").and_then(Value::as_str), Some("k3"));
    assert_eq!(last.get("active_keys"), Some(&json!(["k1", "k2", "k3"])));
    assert!(
        last.get("chord").is_none() || last.get("chord") == Some(&Value::Null),
        "broker must emit raw edges; GestureEngine classifies the 3-key chord"
    );

    let mut stream = listener.into_inner();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut saw_k3_notify = false;
    for _ in 0..8 {
        if let Ok(Envelope::Notify { method, params, .. }) = read_frame(&mut stream, MAX_FRAME_BYTES) {
            if method == "event.emit"
                && params.get("topic").and_then(Value::as_str) == Some("hw.input.key")
                && params
                    .get("payload")
                    .and_then(|p| p.get("key_id"))
                    .and_then(Value::as_str)
                    == Some("k3")
            {
                let chord = params.get("payload").and_then(|p| p.get("chord"));
                assert!(
                    chord.is_none() || chord == Some(&Value::Null),
                    "live hw.input.key notify must carry a raw k3 edge"
                );
                saw_k3_notify = true;
                break;
            }
        }
    }
    assert!(saw_k3_notify, "expected live raw k3 hw.input.key notify");

    shutdown.store(true, Ordering::Release);
    drop(client);
    drop(stream);
    let _ = hw_thread.join();
    server.stop();
    Ok(())
}

struct MockWindowSurface {
    presents: Vec<(ChromeStyle, String, usize)>,
}

impl WindowSurfaceSeam for MockWindowSurface {
    fn logical_size(&self) -> (u32, u32) {
        (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)
    }

    fn backing_scale(&self) -> f64 {
        2.0
    }

    fn present_scene(
        &mut self,
        scene: &owo_mux::render_target::RenderScene,
    ) -> Result<(), owo_mux::render_target::RenderError> {
        self.presents
            .push((scene.chrome_style, scene.skin.clone(), scene.quads.len()));
        Ok(())
    }
}

#[test]
fn display_pack_store_serves_both_windowed_and_headless_modes() -> TestResult {
    let tmp = TempDir::new("window-and-cli")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;
    let shot_path = tmp.path().join("mux-cli-shot.png");

    let target = MetalOffscreenTarget::new()?;
    let mut rt = MuxRuntime::new(
        owo_mux::clock::ManualClock::new(1_000),
        target,
        MockAudioBackend::new(),
    )?
    .with_owo_home(tmp.path().to_path_buf());

    let mut win = MockWindowSurface {
        presents: Vec::new(),
    };
    let boring_rects = rt.render_window_frame(&mut win)?;
    let _ = rt.apply_config_map(
        json!({ "display.biome": "deep-ocean" })
            .as_object()
            .ok_or("obj")?,
    )?;
    let fun_rects = rt.render_window_frame(&mut win)?;
    for id in [
        "top_bar",
        "left_rail",
        "habitat_stage",
        "terminal_viewport",
        "right_panel",
    ] {
        let b = boring_rects.iter().find(|r| r.id == id).ok_or("missing minimal rect")?;
        let f = fun_rects.iter().find(|r| r.id == id).ok_or("missing pixel rect")?;
        assert_eq!((b.x, b.y, b.width, b.height), (f.x, f.y, f.width, f.height));
    }
    assert_eq!(win.presents.len(), 2);
    assert_eq!(win.presents[0].0, ChromeStyle::Minimal);
    assert_eq!(win.presents[1].0, ChromeStyle::Pixel);

    let mux_bin = env!("CARGO_BIN_EXE_owo-mux");
    let mux_owo_home = tmp.path().join("owo-home");
    let out = Command::new(mux_bin)
        .arg("--owo-home")
        .arg(&mux_owo_home)
        .arg("--headless-capture")
        .arg(&shot_path)
        .env("HOME", tmp.path())
        .env("OWO_HOME", &mux_owo_home)
        .env("TMPDIR", tmp.path())
        .env("OWO_LAUNCHCTL", "forbid")
        .env_remove("HOMEBREW_PREFIX")
        .env_remove("OWO_PREFIX")
        .env_remove("OWO_CTL_SOCK")
        .output()?;
    assert!(out.status.success(), "owo-mux --headless-capture failed: {}", String::from_utf8_lossy(&out.stderr));
    let png = fs::read(&shot_path)?;
    assert_valid_png_dims(&png, DEFAULT_CAPTURE_WIDTH * 2, DEFAULT_CAPTURE_HEIGHT * 2)?;

    let bad_out = Command::new(mux_bin)
        .arg("--owo-home")
        .arg(&mux_owo_home)
        .arg("--headless-capture")
        .arg("../escape.png")
        .env("HOME", tmp.path())
        .env("OWO_HOME", &mux_owo_home)
        .env("TMPDIR", tmp.path())
        .env("OWO_LAUNCHCTL", "forbid")
        .env_remove("HOMEBREW_PREFIX")
        .env_remove("OWO_PREFIX")
        .env_remove("OWO_CTL_SOCK")
        .output()?;
    assert!(!bad_out.status.success(), "path traversal capture MUST fail closed");
    Ok(())
}

/// Deterministic SplitMix64 PRNG for seeded Tier 4 stateful fuzzing (zero external deps).
#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (bound as u64)).unwrap_or(0)
    }
}

/// Stateful operations mixed by the Tier 4 seeded sequence fuzzer across `MuxRuntime`,
/// `WorkspaceDataEngine<FakeHostProbe, ManualClock>`, `ShmRegion`, `DisplayPackStore`, and
/// `RecordingHostEffectExecutor`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FuzzOp {
    WriteValidShm { tick: u32, score: u32, jumping: bool },
    WriteAdversarialShm { kind: u8, noise: u64 },
    SwitchWorkspace { slot: u8 },
    DeliverSessionTickets { slot: u8, count: u8 },
    DeliverSessionArtifacts { slot: u8, count: u8 },
    TccTransition { mode: u8 },
    TickWorkspaceEngine { advance_ms: u64 },
    SetValidBiome { idx: u8 },
    SetInvalidBiome { idx: u8 },
    ApplyOversizedAmbient { extra_bytes: usize },
    SpeakListeningAudio { listening: bool },
    InjectUiBatch { kind: u8 },
    AdversarialCapture { symlink: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FuzzFaultMode {
    None,
    /// Deliberate fault injected only in the shrinker self-test: forces an unauthorized probe
    /// against an `EpermLatched` Documents folder so the oracle catches it and the shrinker
    /// reduces a long failing trace to the exact minimal reproducer.
    ProbeLatchedDocsFolder,
    /// Deliberate fault injected only in the shrinker self-test: emits a duplicate SFX play while
    /// Speak is actively listening (`audio_muted == true`).
    DuplicateAudioWhileMuted,
}

fn generate_fuzz_sequence(rng: &mut SplitMix64, len: usize) -> Vec<FuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for step in 0..len {
        let pick = rng.next_usize(13);
        let op = match pick {
            0 => FuzzOp::WriteValidShm {
                tick: u32::try_from((step as u64) + (rng.next_u64() % 50) + 1).unwrap_or(1),
                score: u32::try_from(rng.next_u64() % 500).unwrap_or(0),
                jumping: (rng.next_u64() & 1) == 1,
            },
            1 => FuzzOp::WriteAdversarialShm {
                kind: (rng.next_u64() % 6) as u8,
                noise: rng.next_u64(),
            },
            2 => FuzzOp::SwitchWorkspace {
                slot: (rng.next_u64() % 3) as u8,
            },
            3 => FuzzOp::DeliverSessionTickets {
                slot: (rng.next_u64() % 3) as u8,
                count: (rng.next_u64() % 4) as u8,
            },
            4 => FuzzOp::DeliverSessionArtifacts {
                slot: (rng.next_u64() % 3) as u8,
                count: (rng.next_u64() % 4) as u8,
            },
            5 => FuzzOp::TccTransition {
                mode: (rng.next_u64() % 5) as u8,
            },
            6 => FuzzOp::TickWorkspaceEngine {
                advance_ms: [500, 2_000, 5_000, 10_000][rng.next_usize(4)],
            },
            7 => FuzzOp::SetValidBiome {
                idx: (rng.next_u64() % 3) as u8,
            },
            8 => FuzzOp::SetInvalidBiome {
                idx: (rng.next_u64() % 3) as u8,
            },
            9 => FuzzOp::ApplyOversizedAmbient {
                extra_bytes: 4_100 + rng.next_usize(2_048),
            },
            10 => FuzzOp::SpeakListeningAudio {
                listening: (rng.next_u64() & 1) == 1,
            },
            11 => FuzzOp::InjectUiBatch {
                kind: (rng.next_u64() % 4) as u8,
            },
            _ => FuzzOp::AdversarialCapture {
                symlink: (rng.next_u64() & 1) == 1,
            },
        };
        ops.push(op);
    }
    ops
}

#[derive(Debug, Default, Clone, Copy)]
struct FuzzSequenceStats {
    eperm_latch_hits: usize,
    unlock_successes: usize,
    unlock_refusals: usize,
}

/// Runs a complete stateful fuzz sequence against a fresh isolated `MuxRuntime` +
/// `WorkspaceDataEngine<FakeHostProbe, ManualClock>` + `ShmRegion` + `DisplayPackStore` and
/// checks an independent missing/duplicate-action oracle at EVERY step.
fn run_tier4_fuzz_sequence(
    base_dir: &Path,
    ops: &[FuzzOp],
    fault_mode: FuzzFaultMode,
) -> Result<FuzzSequenceStats, String> {
    use owo_ctl::{TccDrState, TccProtectedFolder};
    use owo_mux::clock::ManualClock;
    use owo_mux::host_probe::FakeHostProbe;
    use owo_mux::live_data::{IssuesRefresh, LiveDataUpdate};
    use owo_mux::right_panel::{ArtifactEntry, TicketEntry};
    use owo_mux::workspace_data_engine::WorkspaceDataEngine;

    let shm_dir = base_dir.join("shm");
    fs::create_dir_all(&shm_dir).map_err(|e| format!("create shm dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod shm: {e}"))?;
    }
    let (shm_writer, shm_fd) =
        owo_ctl::ShmRegion::create_unlinked(&shm_dir, 16 * 1024).map_err(|e| e.to_string())?;

    let fake_home = PathBuf::from("/fake/fuzz-home");
    let ws_paths = [
        PathBuf::from("/fake/work/alpha"),
        fake_home.join("Documents/protected-repo"),
        PathBuf::from("/fake/work/beta"),
    ];
    let session_ids = ["sess-0", "sess-1", "sess-2"];

    // Seed a deterministic FakeHostProbe BEFORE constructing MuxRuntime so zero live OS probes occur.
    let probe = FakeHostProbe::new();
    probe.set_env("HOME", fake_home.as_os_str());
    probe.set_unix_now_ms(1_750_000_000_000);
    probe.add_dir(&ws_paths[0]);
    probe.add_dir(&ws_paths[1]);
    probe.add_dir(&ws_paths[2]);
    probe.add_file(ws_paths[0].join("artifacts/plan.md"), "# Alpha Plan\n", 100);
    probe.add_file(
        ws_paths[1].join("artifacts/secret.md"),
        "# Docs Artifact\n",
        100,
    );
    probe.add_file(ws_paths[2].join("artifacts/notes.md"), "# Beta Notes\n", 100);

    let clock = ManualClock::new(5_000);
    let target = MetalOffscreenTarget::new().map_err(|e| e.to_string())?;
    let mut rt = MuxRuntime::new_live_with_probe(
        clock.clone(),
        target,
        MockAudioBackend::new(),
        Some(base_dir.to_path_buf()),
        Arc::new(probe.clone()),
    )
    .map_err(|e| e.to_string())?
    .with_owo_home(base_dir.to_path_buf());
    rt.attach_shm_fd(&shm_fd).map_err(|e| e.to_string())?;

    // Seed 3 deterministic sessions across clean & TCC-protected Documents workspaces.
    let pty_seed = json!({
        "sessions": [
            { "session_id": "sess-0", "title": "alpha", "cwd": ws_paths[0], "live": true },
            { "session_id": "sess-1", "title": "docs-proj", "cwd": ws_paths[1], "live": true },
            { "session_id": "sess-2", "title": "beta", "cwd": ws_paths[2], "live": true }
        ]
    });
    let _ = rt.apply_live_ptyd_sessions(
        pty_seed
            .as_object()
            .ok_or_else(|| "pty seed object".to_owned())?,
    );

    let mut engine = WorkspaceDataEngine::new(probe.clone(), clock.clone());
    engine.set_tcc_home_override(Some(fake_home.clone()));
    engine.set_tcc_dr_state(TccDrState::Stable);
    engine.set_active_workspace("sess-0", ws_paths[0].clone());

    let _ = rt
        .apply_config_map(
            json!({ "display.biome": "ancient-temple", "display.audio": true })
                .as_object()
                .ok_or_else(|| "cfg map".to_owned())?,
        )
        .map_err(|e| e.to_string())?;
    let valid_boot = json!({
        "game_id": "crabby-jump",
        "tick": 1,
        "score": 10,
        "player_x": 120,
        "player_y": 240,
        "jumping": true,
        "obstacles": []
    });
    let _ = shm_writer
        .write_slot(valid_boot.to_string().as_bytes(), 1)
        .map_err(|e| e.to_string())?;
    let (boot_scene, lkg_rects) = rt
        .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)
        .map_err(|e| e.to_string())?;
    if boot_scene.quads.is_empty() {
        return Err("boot LKG scene had 0 quads".into());
    }

    let core_region_rects = |rects: &[owo_ctl::LayoutRect]| -> Vec<(&'static str, f64, f64, f64, f64)> {
        [
            "top_bar",
            "left_rail",
            "habitat_stage",
            "terminal_viewport",
            "right_panel",
        ]
        .into_iter()
        .filter_map(|id| {
            rects
                .iter()
                .find(|r| r.id == id)
                .map(|r| (id, r.x, r.y, r.width, r.height))
        })
        .collect()
    };
    let lkg_core_rects = core_region_rects(&lkg_rects);
    if lkg_core_rects.len() != 5 {
        return Err("boot LKG scene missing core Variant #16 layout_rects".into());
    }

    let symlink_target = base_dir.join("outside-target.png");
    let symlink_path = base_dir
        .join("global")
        .join("captures")
        .join("escape-link.png");
    fs::create_dir_all(base_dir.join("global").join("captures"))
        .map_err(|e| format!("create captures dir: {e}"))?;
    let _ = fs::remove_file(&symlink_target);
    let _ = fs::remove_file(&symlink_path);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&symlink_target, &symlink_path)
        .map_err(|e| format!("symlink: {e}"))?;

    let mut standalone_store = owo_mux::display_pack_store::DisplayPackStore::new();

    // Independent oracle state.
    let mut expected_corrupt_shm: u64 = 0;
    let mut pending_corrupt_slot = false;
    let mut expected_biome = "ancient-temple".to_owned();
    let mut active_slot: usize = 0;
    let mut expected_tickets: [Vec<String>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut expected_artifacts: [Vec<String>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut docs_latched = false;
    let mut docs_dr_state = TccDrState::Stable;
    let mut eperm_latch_hits: usize = 0;
    let mut unlock_successes: usize = 0;
    let mut unlock_refusals: usize = 0;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            FuzzOp::WriteValidShm {
                tick,
                score,
                jumping,
            } => {
                let frame = json!({
                    "game_id": "crabby-jump",
                    "tick": tick,
                    "score": score,
                    "player_x": 120,
                    "player_y": 240,
                    "jumping": jumping,
                    "obstacles": []
                });
                let _ = shm_writer
                    .write_slot(frame.to_string().as_bytes(), 1)
                    .map_err(|e| format!("step {step_idx} write valid shm: {e}"))?;
                pending_corrupt_slot = false;
                let (scene, rects) = rt
                    .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)
                    .map_err(|e| format!("step {step_idx} build_scene: {e}"))?;
                if scene.quads.is_empty() {
                    return Err(format!("step {step_idx}: valid SHM wiped scene quads"));
                }
                if core_region_rects(&rects) != lkg_core_rects {
                    return Err(format!("step {step_idx}: valid SHM broke §3.4 layout_rects"));
                }
                let got_corrupt = rt
                    .status()
                    .get("corrupt_shm_frames")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX);
                if got_corrupt != expected_corrupt_shm {
                    return Err(format!(
                        "step {step_idx}: valid SHM unexpectedly changed corrupt_shm_frames ({got_corrupt} != {expected_corrupt_shm})"
                    ));
                }
            }
            FuzzOp::WriteAdversarialShm { kind, noise } => {
                let mut dynamic_noise = Vec::with_capacity(24);
                dynamic_noise.extend_from_slice(&noise.to_le_bytes());
                dynamic_noise.extend_from_slice(&(!noise).to_be_bytes());
                let payload: &[u8] = match kind % 6 {
                    0 => b"OWOS\x01\x00",
                    1 => b"OWOS\x01\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x3c\x00\xff\xff",
                    2 => b"{not valid json!!!",
                    3 => &dynamic_noise,
                    4 => b"{\"player_y\": \"not-a-number\"}",
                    _ => b"{\"game_id\": 12345, \"tick\": -9}",
                };
                let (_, rects_before_corrupt) = rt
                    .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)
                    .map_err(|e| format!("step {step_idx} build_scene pre-corrupt: {e}"))?;
                let _ = shm_writer
                    .write_slot(payload, 1)
                    .map_err(|e| format!("step {step_idx} write corrupt shm: {e}"))?;
                let (scene, rects) = rt
                    .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)
                    .map_err(|e| format!("step {step_idx} build_scene corrupt: {e}"))?;
                if expected_biome != "minimal" {
                    expected_corrupt_shm += 1;
                    pending_corrupt_slot = false;
                } else {
                    // Biome #1 (`minimal`) intentionally parks buddy SHM reads (`#596`).
                    pending_corrupt_slot = true;
                }
                if scene.quads.is_empty() {
                    return Err(format!("step {step_idx}: corrupt SHM wiped LKG quads"));
                }
                if core_region_rects(&rects) != lkg_core_rects || rects != rects_before_corrupt {
                    return Err(format!("step {step_idx}: corrupt SHM broke §3.4 layout_rects"));
                }
                let got_corrupt = rt
                    .status()
                    .get("corrupt_shm_frames")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX);
                if got_corrupt != expected_corrupt_shm {
                    return Err(format!(
                        "step {step_idx}: corrupt SHM oracle mismatch (got {got_corrupt}, expected {expected_corrupt_shm}, biome={expected_biome})"
                    ));
                }
            }
            FuzzOp::SwitchWorkspace { slot } => {
                let idx = usize::from(*slot % 3);
                active_slot = idx;
                let sid = session_ids[idx];
                let _ = rt
                    .inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![
                            InjectEvent::KeyTap {
                                key: "Escape".into(),
                                modifiers: Vec::new(),
                                count: 1,
                            },
                            InjectEvent::PointerClick {
                                x: 0.0,
                                y: 0.0,
                                button: Some("left".into()),
                                count: 1,
                                target_id: Some(format!("session_tile_{sid}")),
                                meta: false,
                            },
                        ],
                        extra: Map::new(),
                    })
                    .map_err(|e| format!("step {step_idx} switch session {sid}: {e}"))?;
                let actual_sid = rt.shell().left_rail().active_session_id();
                if actual_sid != sid {
                    return Err(format!(
                        "step {step_idx}: session switch missing effect (active={actual_sid}, expected={sid})"
                    ));
                }
                // Independent zero-bleed check: Right Panel tickets & artifacts MUST match the
                // active session's expected IDs, never a sibling session's items.
                let actual_ticket_ids: Vec<String> = rt
                    .shell()
                    .right_panel()
                    .tickets
                    .iter()
                    .map(|t| t.id.clone())
                    .collect();
                if actual_ticket_ids != expected_tickets[idx] {
                    return Err(format!(
                        "step {step_idx}: cross-session ticket bleed on {sid}: got {actual_ticket_ids:?}, expected {:?}",
                        expected_tickets[idx]
                    ));
                }
                let actual_art_titles: Vec<String> = rt
                    .shell()
                    .right_panel()
                    .artifacts
                    .iter()
                    .map(|a| a.title.clone())
                    .collect();
                if actual_art_titles != expected_artifacts[idx] {
                    return Err(format!(
                        "step {step_idx}: cross-session artifact bleed on {sid}: got {actual_art_titles:?}, expected {:?}",
                        expected_artifacts[idx]
                    ));
                }
            }
            FuzzOp::DeliverSessionTickets { slot, count } => {
                let idx = usize::from(*slot % 3);
                let sid = session_ids[idx];
                let n = usize::from(*count % 4);
                let tickets: Vec<TicketEntry> = (0..n)
                    .map(|i| TicketEntry {
                        id: format!("#{idx}{i}"),
                        repo: format!("org/ws-{idx}"),
                        title: format!("Ticket {idx}-{i}"),
                        status: "open".into(),
                        labels: vec!["fuzz".into()],
                        body: "seeded".into(),
                        url: None,
                    })
                    .collect();
                expected_tickets[idx] = tickets.iter().map(|t| t.id.clone()).collect();
                rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
                    session_id: sid.to_owned(),
                    cwd: ws_paths[idx].clone(),
                    refresh: IssuesRefresh {
                        tickets,
                        empty_message: String::new(),
                    },
                    updated_unix_ms: clock.now_ms(),
                });
                let actual_ids: Vec<String> = rt
                    .shell()
                    .right_panel()
                    .tickets
                    .iter()
                    .map(|t| t.id.clone())
                    .collect();
                if actual_ids != expected_tickets[active_slot] {
                    return Err(format!(
                        "step {step_idx}: ticket update bled across sessions (active={active_slot}, got {actual_ids:?}, expected {:?})",
                        expected_tickets[active_slot]
                    ));
                }
            }
            FuzzOp::DeliverSessionArtifacts { slot, count } => {
                let idx = usize::from(*slot % 3);
                let sid = session_ids[idx];
                let n = usize::from(*count % 4);
                let files: Vec<ArtifactEntry> = (0..n)
                    .map(|i| ArtifactEntry {
                        title: format!("s{idx}-a{i}.md"),
                        path: Some(ws_paths[idx].join(format!("s{idx}-a{i}.md"))),
                        kind: "Markdown".into(),
                        updated_label: "just now".into(),
                        preview: String::new(),
                        remote_ref: None,
                    })
                    .collect();
                expected_artifacts[idx] = files.iter().map(|a| a.title.clone()).collect();
                rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
                    session_id: sid.to_owned(),
                    cwd: ws_paths[idx].clone(),
                    files,
                });
                let actual_titles: Vec<String> = rt
                    .shell()
                    .right_panel()
                    .artifacts
                    .iter()
                    .map(|a| a.title.clone())
                    .collect();
                if actual_titles != expected_artifacts[active_slot] {
                    return Err(format!(
                        "step {step_idx}: artifact update bled across sessions (active={active_slot}, got {actual_titles:?}, expected {:?})",
                        expected_artifacts[active_slot]
                    ));
                }
            }
            FuzzOp::TccTransition { mode } => match mode % 5 {
                0 => {
                    docs_dr_state = TccDrState::Unaudited;
                    engine.set_tcc_dr_state(docs_dr_state);
                }
                1 => {
                    docs_dr_state = TccDrState::Unstable;
                    engine.set_tcc_dr_state(docs_dr_state);
                }
                2 => {
                    docs_dr_state = TccDrState::Stable;
                    let granted = json!({
                        "items": [
                            { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                            { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
                        ]
                    });
                    let _ = engine.apply_permissions_projection(
                        granted.as_object().ok_or_else(|| "perm obj".to_owned())?,
                        true,
                    );
                }
                3 => {
                    // Latch Documents folder via REAL EPERM on canonicalize/read_dir when DR is
                    // Stable and folder permission is granted.
                    probe.set_path_error(&ws_paths[1], Some(io::ErrorKind::PermissionDenied));
                    let is_latched = matches!(
                        engine.gate_workspace_path(&ws_paths[1]),
                        owo_ctl::TccGateDecision::Paused {
                            reason: owo_ctl::TccGateBlockReason::EpermLatched,
                            ..
                        }
                    );
                    if docs_dr_state == TccDrState::Stable && !is_latched {
                        let granted = json!({
                            "items": [
                                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
                            ]
                        });
                        let _ = engine.apply_permissions_projection(
                            granted.as_object().ok_or_else(|| "perm obj".to_owned())?,
                            true,
                        );
                        engine.set_active_workspace("sess-1", ws_paths[1].clone());
                        engine.trigger_refresh();
                        let _ = engine.tick();
                        let now_latched = matches!(
                            engine.gate_workspace_path(&ws_paths[1]),
                            owo_ctl::TccGateDecision::Paused {
                                reason: owo_ctl::TccGateBlockReason::EpermLatched,
                                ..
                            }
                        );
                        if !now_latched {
                            return Err(format!(
                                "step {step_idx}: EPERM on Documents under Stable+Granted failed to latch EpermLatched"
                            ));
                        }
                        docs_latched = true;
                        eperm_latch_hits += 1;
                    }
                }
                _ => {
                    // Explicit user unlock MUST succeed iff DR is Stable; refuses fail-closed otherwise.
                    let unlocked = engine.unlock_tcc_scope(TccProtectedFolder::Documents);
                    let expected_unlocked = docs_dr_state == TccDrState::Stable;
                    if unlocked != expected_unlocked {
                        return Err(format!(
                            "step {step_idx}: unlock_tcc_scope returned {unlocked}, expected {expected_unlocked} (dr={docs_dr_state:?})"
                        ));
                    }
                    if unlocked {
                        probe.set_path_error(&ws_paths[1], None);
                        docs_latched = false;
                        unlock_successes += 1;
                    } else {
                        unlock_refusals += 1;
                    }
                }
            },
            FuzzOp::TickWorkspaceEngine { advance_ms } => {
                clock.advance_ms(*advance_ms);
                engine.set_active_workspace(
                    session_ids[active_slot],
                    ws_paths[active_slot].clone(),
                );
                let docs_probes_before = probe.path_probe_count(&ws_paths[1]);
                let blocked_before =
                    docs_latched || docs_dr_state != TccDrState::Stable;
                let _ = engine.tick();
                if fault_mode == FuzzFaultMode::ProbeLatchedDocsFolder && docs_latched {
                    // Deliberate fault for shrinker self-test: poke the EPERM-latched Documents folder!
                    let _ = owo_mux::host_probe::HostProbePort::read_dir(&probe, &ws_paths[1]);
                }
                let docs_probes_after = probe.path_probe_count(&ws_paths[1]);
                if blocked_before && docs_probes_after > docs_probes_before {
                    return Err(format!(
                        "step {step_idx}: TCC-blocked Documents folder was probed ({docs_probes_before} -> {docs_probes_after}; dr={docs_dr_state:?}, latched={docs_latched})"
                    ));
                }
            }
            FuzzOp::SetValidBiome { idx } => {
                let biome = ["minimal", "ancient-temple", "deep-ocean"][usize::from(*idx % 3)];
                let _ = rt
                    .apply_config_map(
                        json!({ "display.biome": biome })
                            .as_object()
                            .ok_or_else(|| "biome obj".to_owned())?,
                    )
                    .map_err(|e| format!("step {step_idx} valid biome {biome}: {e}"))?;
                expected_biome = biome.to_owned();
                if rt.active_biome_id() != expected_biome {
                    return Err(format!(
                        "step {step_idx}: biome switch missing effect (got {}, expected {expected_biome})",
                        rt.active_biome_id()
                    ));
                }
                let (_, rects) = rt
                    .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)
                    .map_err(|e| format!("step {step_idx} biome scene: {e}"))?;
                if expected_biome != "minimal" && pending_corrupt_slot {
                    // Resuming a Pixel biome drains the latest unread SHM slot once.
                    expected_corrupt_shm += 1;
                    pending_corrupt_slot = false;
                }
                if core_region_rects(&rects) != lkg_core_rects {
                    return Err(format!(
                        "step {step_idx}: biome {biome} broke §3.4 layout_rects"
                    ));
                }
            }
            FuzzOp::SetInvalidBiome { idx } => {
                let bad = [
                    "../../etc/passwd",
                    "INVALID/BIOME",
                    "biome\0null",
                ][usize::from(*idx % 3)];
                if rt
                    .apply_config_map(
                        json!({ "display.biome": bad })
                            .as_object()
                            .ok_or_else(|| "bad biome obj".to_owned())?,
                    )
                    .is_ok()
                {
                    return Err(format!(
                        "step {step_idx}: invalid display.biome '{bad}' failed OPEN"
                    ));
                }
                if rt.active_biome_id() != expected_biome {
                    return Err(format!(
                        "step {step_idx}: rejected display.biome mutated active biome to {}",
                        rt.active_biome_id()
                    ));
                }
            }
            FuzzOp::ApplyOversizedAmbient { extra_bytes } => {
                let huge = format!(
                    "{{\"pack_rev\":1,\"frame_seq\":2,\"pad\":\"{}\"}}",
                    "A".repeat(*extra_bytes)
                );
                if standalone_store.apply_ambient_json(huge.as_bytes()).is_ok() {
                    return Err(format!(
                        "step {step_idx}: oversized ambient JSON ({} B) failed OPEN",
                        huge.len()
                    ));
                }
            }
            FuzzOp::SpeakListeningAudio { listening } => {
                let expected_audio_muted = *listening;
                rt.apply_state_delta(
                    Some("speak"),
                    "speak.state",
                    false,
                    json!({ "listening": *listening }).as_object(),
                );
                let play_payload = serde_json::to_value(owo_ctl::AudioCmd::PlayCue {
                    cue_id: "minigame.jump".into(),
                    gain: Some(0.9),
                    pack_id: None,
                })
                .map_err(|e| format!("encode AudioCmd: {e}"))?;
                let play_map = play_payload
                    .as_object()
                    .ok_or_else(|| "audio cmd obj".to_owned())?;
                let clips_before = rt.audio_engine_mut().backend().enqueued_clips.len();
                if fault_mode == FuzzFaultMode::DuplicateAudioWhileMuted && *listening {
                    // REAL leaf-level fault for shrinker self-test: leak an audio clip directly
                    // into MockAudioBackend while Speak hard-mute is active (final `audio_muted`
                    // stays `true`, proving the leaf-counter oracle catches silent leaks!).
                    rt.audio_engine_mut().set_display_audio_enabled(true);
                    rt.audio_engine_mut().set_speak_listening(false);
                    let _ = rt.apply_event("buddy.audio.cmd", play_map);
                    rt.audio_engine_mut().set_speak_listening(true);
                } else {
                    let _ = rt.apply_event("buddy.audio.cmd", play_map);
                }
                let clips_after = rt.audio_engine_mut().backend().enqueued_clips.len();
                let observed_muted = rt
                    .status()
                    .get("audio_muted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if observed_muted != expected_audio_muted {
                    return Err(format!(
                        "step {step_idx}: audio mute oracle mismatch (got {observed_muted}, expected {expected_audio_muted})"
                    ));
                }
                if *listening && clips_after > clips_before {
                    return Err(format!(
                        "step {step_idx}: audio backend enqueued clip while Speak muted ({clips_before} -> {clips_after})"
                    ));
                }
            }
            FuzzOp::InjectUiBatch { kind } => {
                let event = match kind % 4 {
                    0 => InjectEvent::KeyTap {
                        key: ",".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    },
                    1 => InjectEvent::KeyTap {
                        key: "m".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    },
                    2 => InjectEvent::KeyTap {
                        key: "Escape".into(),
                        modifiers: Vec::new(),
                        count: 1,
                    },
                    _ => InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("right_tab_files".into()),
                        meta: false,
                    },
                };
                let outcome = rt
                    .inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![event],
                        extra: Map::new(),
                    })
                    .map_err(|e| format!("step {step_idx} valid inject: {e}"))?;
                if outcome.dispatched.len() != 1 {
                    return Err(format!(
                        "step {step_idx}: inject missing/duplicate dispatch count {} != 1",
                        outcome.dispatched.len()
                    ));
                }
            }
            FuzzOp::AdversarialCapture { symlink } => {
                let out_path = if *symlink {
                    symlink_path.to_string_lossy().into_owned()
                } else {
                    "../escape.png".to_owned()
                };
                if rt
                    .capture(&owo_ctl::CaptureRequest {
                        surface: Some("mux".into()),
                        out_path: Some(out_path.clone()),
                        width: Some(DEFAULT_CAPTURE_WIDTH),
                        height: Some(DEFAULT_CAPTURE_HEIGHT),
                        scale: Some(1.0),
                        include_layout_rects: false,
                        host_id: None,
                        extra: Map::new(),
                    })
                    .is_ok()
                {
                    return Err(format!(
                        "step {step_idx}: adversarial capture out_path '{out_path}' failed OPEN"
                    ));
                }
                if symlink_target.exists() {
                    return Err(format!(
                        "step {step_idx}: symlink target was created despite rejection"
                    ));
                }
            }
        }
    }
    Ok(FuzzSequenceStats {
        eperm_latch_hits,
        unlock_successes,
        unlock_refusals,
    })
}

/// Delta-debugger minimal-sequence shrinker (`ddmin` + 1-minimal backward pass).
/// Reduces any failing `FuzzOp` sequence to a 1-minimal reproducer under `predicate`.
fn shrink_failing_sequence(
    initial: &[FuzzOp],
    mut fails: impl FnMut(&[FuzzOp]) -> bool,
) -> Vec<FuzzOp> {
    let mut best = initial.to_vec();
    if best.len() <= 1 || !fails(&best) {
        return best;
    }
    // Phase 1: coarse chunk removal (halving granularity).
    let mut chunk = best.len() / 2;
    while chunk >= 1 {
        let mut i = 0;
        let mut shrunk_in_round = false;
        while i < best.len() && best.len() > 1 {
            let end = (i + chunk).min(best.len());
            let mut candidate = Vec::with_capacity(best.len() - (end - i));
            candidate.extend_from_slice(&best[..i]);
            candidate.extend_from_slice(&best[end..]);
            if !candidate.is_empty() && fails(&candidate) {
                best = candidate;
                shrunk_in_round = true;
            } else {
                i += chunk;
            }
        }
        if !shrunk_in_round {
            chunk /= 2;
        }
    }
    // Phase 2: 1-minimal pass until fixpoint.
    loop {
        let mut removed = false;
        let mut idx = best.len();
        while idx > 0 && best.len() > 1 {
            idx -= 1;
            let mut candidate = best.clone();
            candidate.remove(idx);
            if fails(&candidate) {
                best = candidate;
                removed = true;
                break;
            }
        }
        if !removed {
            break;
        }
    }
    best
}

#[test]
fn tier4_adversarial_fuzzing_boundaries_fail_closed_and_preserve_lkg() -> TestResult {
    let tmp = TempDir::new("tier4-fuzz")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;

    let base_seed: u64 = env::var("OWO_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0x0000_0604_CAFE_BABE);
    let mut master_rng = SplitMix64::new(base_seed);
    let sequence_count: usize = 220;
    let mut op_coverage = [0usize; 13];
    let mut total_ops = 0usize;
    let mut total_eperm_latch_hits = 0usize;
    let mut total_unlock_successes = 0usize;
    let mut total_unlock_refusals = 0usize;

    for seq_idx in 0..sequence_count {
        let seq_seed = master_rng.next_u64();
        let mut seq_rng = SplitMix64::new(seq_seed);
        let len = 12 + seq_rng.next_usize(13); // 12..=24 ops per sequence
        let ops = generate_fuzz_sequence(&mut seq_rng, len);
        for op in &ops {
            let bucket = match op {
                FuzzOp::WriteValidShm { .. } => 0,
                FuzzOp::WriteAdversarialShm { .. } => 1,
                FuzzOp::SwitchWorkspace { .. } => 2,
                FuzzOp::DeliverSessionTickets { .. } => 3,
                FuzzOp::DeliverSessionArtifacts { .. } => 4,
                FuzzOp::TccTransition { .. } => 5,
                FuzzOp::TickWorkspaceEngine { .. } => 6,
                FuzzOp::SetValidBiome { .. } => 7,
                FuzzOp::SetInvalidBiome { .. } => 8,
                FuzzOp::ApplyOversizedAmbient { .. } => 9,
                FuzzOp::SpeakListeningAudio { .. } => 10,
                FuzzOp::InjectUiBatch { .. } => 11,
                FuzzOp::AdversarialCapture { .. } => 12,
            };
            op_coverage[bucket] += 1;
            total_ops += 1;
        }

        match run_tier4_fuzz_sequence(tmp.path(), &ops, FuzzFaultMode::None) {
            Ok(stats) => {
                total_eperm_latch_hits += stats.eperm_latch_hits;
                total_unlock_successes += stats.unlock_successes;
                total_unlock_refusals += stats.unlock_refusals;
            }
            Err(err) => {
                let minimal = shrink_failing_sequence(&ops, |cand| {
                    run_tier4_fuzz_sequence(tmp.path(), cand, FuzzFaultMode::None).is_err()
                });
                return Err(format!(
                    "Tier 4 seeded fuzzer failed on seq={seq_idx} (base_seed={base_seed:#x}, seq_seed={seq_seed:#x}): {err}\n  original_len={} -> shrunk_len={}\n  minimal_reproducer={minimal:?}",
                    ops.len(),
                    minimal.len()
                )
                .into());
            }
        }
    }

    assert!(
        total_ops >= 3_000,
        "expected >= 3,000 fuzzed stateful operations, got {total_ops}"
    );
    assert!(
        total_eperm_latch_hits > 0,
        "Tier 4 fuzzer must exercise real EpermLatched transitions (got 0)"
    );
    assert!(
        total_unlock_successes > 0 && total_unlock_refusals > 0,
        "Tier 4 fuzzer must exercise both Stable unlock successes ({total_unlock_successes}) and non-Stable fail-closed refusals ({total_unlock_refusals})"
    );
    for (bucket, count) in op_coverage.iter().enumerate() {
        assert!(
            *count > 0,
            "Tier 4 fuzzer op bucket {bucket} had 0 coverage across {sequence_count} sequences"
        );
    }
    println!(
        "{}",
        json!({
            "tier": 4,
            "base_seed": format!("{base_seed:#x}"),
            "sequences": sequence_count,
            "total_ops": total_ops,
            "op_coverage": op_coverage,
            "eperm_latch_hits": total_eperm_latch_hits,
            "unlock_successes": total_unlock_successes,
            "unlock_refusals": total_unlock_refusals,
            "status": "verified"
        })
    );
    Ok(())
}

#[test]
fn tier4_fuzzer_shrinker_reduces_seeded_fault_to_minimal_reproducer() -> TestResult {
    let tmp = TempDir::new("tier4-shrink")?;
    common::stage_shipped_packs_in_owo_home(tmp.path())?;

    // 1. Seed a 19-step noise sequence containing a REAL EpermLatched probe fault: oracle must
    //    catch it and delta-shrinker must reduce it to <= 2 ops (`[TccTransition(3), TickWorkspaceEngine]`).
    let mut rng = SplitMix64::new(0xDEAD_BEEF_0604);
    let mut long_tcc_seq = generate_fuzz_sequence(&mut rng, 15);
    long_tcc_seq.push(FuzzOp::TccTransition { mode: 2 }); // Stable + Granted
    long_tcc_seq.push(FuzzOp::TccTransition { mode: 3 }); // Real EPERM -> EpermLatched
    long_tcc_seq.push(FuzzOp::TickWorkspaceEngine { advance_ms: 2_000 });
    long_tcc_seq.push(FuzzOp::SetValidBiome { idx: 1 });
    assert!(
        run_tier4_fuzz_sequence(tmp.path(), &long_tcc_seq, FuzzFaultMode::ProbeLatchedDocsFolder)
            .is_err(),
        "oracle MUST reject deliberate probe against EpermLatched Documents folder"
    );
    let shrunk_tcc = shrink_failing_sequence(&long_tcc_seq, |cand| {
        run_tier4_fuzz_sequence(tmp.path(), cand, FuzzFaultMode::ProbeLatchedDocsFolder).is_err()
    });
    assert!(
        shrunk_tcc.len() <= 2,
        "shrinker must reduce 19-step EpermLatched fault to <= 2 ops; got len={} ({shrunk_tcc:?})",
        shrunk_tcc.len()
    );
    assert!(
        shrunk_tcc
            .iter()
            .any(|op| matches!(op, FuzzOp::TccTransition { mode } if mode % 5 == 3))
            && shrunk_tcc
                .iter()
                .any(|op| matches!(op, FuzzOp::TickWorkspaceEngine { .. })),
        "shrunk EpermLatched reproducer must contain TccTransition(mode=3) and TickWorkspaceEngine: {shrunk_tcc:?}"
    );

    // 2. Seed a 16-step sequence containing a REAL audio-clip leak while muted: shrinker must
    //    reduce it to the exact 1-op minimal reproducer (`[SpeakListeningAudio { listening: true }]`).
    let mut long_audio_seq = generate_fuzz_sequence(&mut rng, 15);
    long_audio_seq.push(FuzzOp::SpeakListeningAudio { listening: true });
    assert!(
        run_tier4_fuzz_sequence(
            tmp.path(),
            &long_audio_seq,
            FuzzFaultMode::DuplicateAudioWhileMuted
        )
        .is_err(),
        "oracle MUST reject real audio clip enqueued while Speak muted"
    );
    let shrunk_audio = shrink_failing_sequence(&long_audio_seq, |cand| {
        run_tier4_fuzz_sequence(tmp.path(), cand, FuzzFaultMode::DuplicateAudioWhileMuted).is_err()
    });
    assert_eq!(
        shrunk_audio,
        vec![FuzzOp::SpeakListeningAudio { listening: true }],
        "shrinker must reduce 16-step real audio leak fault to exact 1-op reproducer"
    );
    Ok(())
}
