//! Consolidated `MuxControlFixture` and `IsolatedHub` test harness (`#604`).
//!
//! Replaces repeated `MicrokernelHub` / `HubServer::bind` / `MuxRuntime::new_live` /
//! `run_owod_mux_loop` / CLI / MCP / temp-dir scaffolding across `crates/owo-mux/tests/` with
//! one RAII-cleaned fixture that drives `mux.inject`, `mux.capture`, `mux.status`, and `owod`
//! RPCs over an isolated private Unix socket (never touching a live user `$OWO_HOME`).

#![allow(dead_code)]

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::{Clock, InjectEvent, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::caffeine::Power;
use owo_mux::clock::ManualClock;
use owo_mux::host_probe::{FakeHostProbe, HostProbePort, LiveMacOsHostProbe};
use owo_mux::mux_controller::{HostEffect, RecordingHostEffectExecutor};
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::RenderError;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxExitReason, MuxRuntime};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::stage_shipped_packs_in_owo_home;

pub type FixtureResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
pub type FixtureRuntime = MuxRuntime<SceneRasterTarget, ManualClock, MockAudioBackend>;

pub const DEFAULT_CONTROL_LIMIT: Duration = Duration::from_secs(3);

static FIXTURE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Isolated `0o700` temp directory with monotonic unique suffix and unconditional `Drop` cleanup.
pub struct FixtureTempDir(PathBuf);

impl FixtureTempDir {
    pub fn new(prefix: &str) -> FixtureResult<Self> {
        let seq = FIXTURE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for FixtureTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Polls `ready` with a monotonic [`UptimeClock`] deadline (zero `Instant::now()`).
pub fn until_with(
    limit: Duration,
    mut ready: impl FnMut() -> FixtureResult<bool>,
) -> FixtureResult {
    let clock = UptimeClock::new();
    let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let deadline_ms = clock.now_ms().saturating_add(limit_ms);
    while !ready()? {
        if clock.now_ms() >= deadline_ms {
            return Err("timed out waiting for Control condition".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Polls `ready` up to [`DEFAULT_CONTROL_LIMIT`].
pub fn until(ready: impl FnMut() -> FixtureResult<bool>) -> FixtureResult {
    until_with(DEFAULT_CONTROL_LIMIT, ready)
}

/// Canonical entry surfaces for Tier 5 control-plane parity checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceEntry {
    Ui,
    Settings,
    Keyboard,
    Simulator,
    Cli,
    Mcp,
}

/// Disposable isolated `owod` microkernel hub bound to a private `0600` Unix socket.
pub struct IsolatedHub {
    _temp: Option<FixtureTempDir>,
    root: PathBuf,
    socket: PathBuf,
    _server: Option<HubServer>,
}

impl IsolatedHub {
    /// Starts a fresh isolated `owod` hub in a new `0o700` temp directory.
    pub fn start(prefix: &str) -> FixtureResult<Self> {
        let temp = FixtureTempDir::new(prefix)?;
        let root = temp.path().to_path_buf();
        let socket = root.join("owod.sock");
        let server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
        Ok(Self {
            _temp: Some(temp),
            root,
            socket,
            _server: Some(server),
        })
    }

    /// Starts an isolated `owod` hub inside an existing caller-managed directory.
    pub fn start_in_dir(root: &Path) -> FixtureResult<Self> {
        let socket = root.join("owod.sock");
        let server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
        Ok(Self {
            _temp: None,
            root: root.to_path_buf(),
            socket,
            _server: Some(server),
        })
    }

    /// Attaches a lightweight client handle to an already-running isolated hub without re-binding
    /// the Unix socket or taking the `owo.db` writer lock.
    #[must_use]
    pub fn attach(root: PathBuf, socket: PathBuf) -> Self {
        Self {
            _temp: None,
            root,
            socket,
            _server: None,
        }
    }

    /// Starts an isolated `owod` hub from a caller-constructed [`MicrokernelHub`].
    pub fn start_with_hub(prefix: &str, hub: MicrokernelHub) -> FixtureResult<Self> {
        let temp = FixtureTempDir::new(prefix)?;
        let root = temp.path().to_path_buf();
        let socket = root.join("owod.sock");
        let server = HubServer::bind(&socket, hub)?;
        Ok(Self {
            _temp: Some(temp),
            root,
            socket,
            _server: Some(server),
        })
    }

    /// Starts an isolated `owod` hub inside an existing dir from a caller-constructed [`MicrokernelHub`].
    pub fn start_in_dir_with_hub(root: &Path, hub: MicrokernelHub) -> FixtureResult<Self> {
        let socket = root.join("owod.sock");
        let server = HubServer::bind(&socket, hub)?;
        Ok(Self {
            _temp: None,
            root: root.to_path_buf(),
            socket,
            _server: Some(server),
        })
    }

    /// Starts an isolated `owod` hub with a customized [`HubConfig`].
    pub fn start_with_config(
        prefix: &str,
        cfg_fn: impl FnOnce(&Path) -> HubConfig,
    ) -> FixtureResult<Self> {
        let temp = FixtureTempDir::new(prefix)?;
        let root = temp.path().to_path_buf();
        let socket = root.join("owod.sock");
        let server = HubServer::bind(&socket, MicrokernelHub::open(cfg_fn(&root))?)?;
        Ok(Self {
            _temp: Some(temp),
            root,
            socket,
            _server: Some(server),
        })
    }

    /// Stops the owned `HubServer` early (no-op on attached handles).
    pub fn stop(&mut self) {
        if let Some(mut server) = self._server.take() {
            server.stop();
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn connect_client(&self) -> FixtureResult<RpcClient<UnixStream>> {
        Ok(RpcClient::connect(&self.socket, DEFAULT_CONTROL_LIMIT)?)
    }

    pub fn call_raw(
        &self,
        method: &str,
        params: Map<String, Value>,
    ) -> FixtureResult<Map<String, Value>> {
        let mut client = self.connect_client()?;
        Ok(client.call_raw(method, params)?)
    }

    pub fn dispatch_dynamic(
        &self,
        service: &str,
        action: &str,
        args: Map<String, Value>,
    ) -> FixtureResult<Map<String, Value>> {
        let mut client = self.connect_client()?;
        Ok(client.dispatch_dynamic(service, action, args, None)?)
    }

    pub fn config_get(&self) -> FixtureResult<Value> {
        Ok(Value::Object(self.call_raw("config.get", Map::new())?))
    }

    pub fn config_rev(&self) -> FixtureResult<u64> {
        Ok(self
            .config_get()?
            .get("config_rev")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    pub fn config_set(&self, key: &str, value: Value) -> FixtureResult<Value> {
        self.config_set_entries(json!([{ "key": key, "value": value }]))
    }

    pub fn config_set_entries(&self, entries: Value) -> FixtureResult<Value> {
        let mut params = Map::new();
        params.insert("entries".into(), entries);
        Ok(Value::Object(self.call_raw("config.set", params)?))
    }

    pub fn state_get(&self, service_id: &str, key: &str) -> FixtureResult<Value> {
        let params: Map<String, Value> =
            serde_json::from_value(json!({ "service_id": service_id, "key": key }))?;
        Ok(Value::Object(self.call_raw("state.get", params)?))
    }

    /// Reads the monotonic `owod` StateTable sequence counter via `state.watch`.
    pub fn state_seq(&self) -> FixtureResult<u64> {
        let res = self.call_raw("state.watch", Map::new())?;
        Ok(res.get("seq").and_then(Value::as_u64).unwrap_or(0))
    }

    /// Invokes a service action through the production `owo` CLI parser and dynamic dispatcher.
    pub fn invoke_cli(&self, product: &str, verb: &str, input: Value) -> FixtureResult<Value> {
        invoke_cli_on_socket(&self.socket, product, verb, input)
    }

    /// Invokes a service action through the production `owo mcp` stdio JSON-RPC server.
    pub fn invoke_mcp(&self, product: &str, verb: &str, input: Value) -> FixtureResult<Value> {
        invoke_mcp_on_socket(&self.socket, product, verb, input)
    }

    /// Invokes `Cli` or `Mcp` through the exact production frontends.
    pub fn invoke_frontend(
        &self,
        entry: SurfaceEntry,
        product: &str,
        verb: &str,
        input: Value,
    ) -> FixtureResult<Option<Value>> {
        match entry {
            SurfaceEntry::Cli => Ok(Some(self.invoke_cli(product, verb, input)?)),
            SurfaceEntry::Mcp => Ok(Some(self.invoke_mcp(product, verb, input)?)),
            _ => Err("human action requires its product handler".into()),
        }
    }

    /// Invokes `owo config set <key>=<value>` via the production CLI config executor.
    pub fn invoke_cli_config_set(&self, key: &str, value_str: &str) -> FixtureResult<String> {
        let mut cli = self.connect_client()?;
        let mut out = Vec::new();
        owo_cli::execute_config_cmd(&mut cli, "set", &[format!("{key}={value_str}")], &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    /// Invokes `owo_config_set` via the production MCP stdio JSON-RPC server.
    pub fn invoke_mcp_config_set(&self, key: &str, value: Value) -> FixtureResult<Value> {
        self.invoke_mcp_config_set_entries(json!([{ "key": key, "value": value }]))
    }

    /// Invokes `owo_config_set` with multiple entries via the production MCP stdio JSON-RPC server.
    pub fn invoke_mcp_config_set_entries(&self, entries: Value) -> FixtureResult<Value> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "owo_config_set",
                "arguments": { "entries": entries }
            }
        });
        let mut mcp = McpServer::new(self.connect_client()?);
        let mut bytes = Vec::new();
        mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
        let lines = String::from_utf8(bytes)?;
        let replies: Vec<Value> = lines
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let response = replies
            .into_iter()
            .find(|r| r["id"] == 1)
            .ok_or("missing MCP owo_config_set response")?;
        Ok(response)
    }

    /// Injects a REAL duplicate config write + restore cycle through `owod` so the final stored
    /// config value is unchanged while `config_rev` increments by 2.
    pub fn inject_real_config_bounce(
        &self,
        key: &str,
        intermediate: Value,
        restore: Value,
    ) -> FixtureResult<u64> {
        let _ = self.config_set(key, intermediate)?;
        let _ = self.config_set(key, restore)?;
        self.config_rev()
    }
}

/// Production `owo` CLI frontend invocation against `socket`.
pub fn invoke_cli_on_socket(
    socket: &Path,
    product: &str,
    verb: &str,
    input: Value,
) -> FixtureResult<Value> {
    let owo_cli::Route::ServiceCall {
        service,
        action,
        args,
    } = owo_cli::parse_route(&[product, verb, "--json", &input.to_string()])
    else {
        return Err(format!("CLI no longer routes {product} {verb}").into());
    };
    let args = parse_service_call_arguments(&service, &action, &args)?;
    let mut cli = RpcClient::connect(socket, DEFAULT_CONTROL_LIMIT)?;
    Ok(match cli.dispatch_dynamic(&service, &action, args, None) {
        Ok(reply) => Value::Object(reply),
        Err(err) => Value::String(err.format_three_part()),
    })
}

/// Production `owo mcp` stdio JSON-RPC invocation against `socket`.
pub fn invoke_mcp_on_socket(
    socket: &Path,
    product: &str,
    verb: &str,
    input: Value,
) -> FixtureResult<Value> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": format!("owo_{product}_{verb}"),
            "arguments": input
        }
    });
    let mut mcp = McpServer::new(RpcClient::connect(socket, DEFAULT_CONTROL_LIMIT)?);
    let mut bytes = Vec::new();
    mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
    let lines = String::from_utf8(bytes)?;
    let replies = lines
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let responses: Vec<_> = replies.iter().filter(|r| r["id"] == 1).collect();
    if responses.len() != 1 {
        return Err(format!("expected 1 MCP response, got {}", responses.len()).into());
    }
    if responses[0]["error"]["code"] == -32602 {
        if let Some(message) = responses[0]["error"]["message"].as_str() {
            return Ok(Value::String(message.to_owned()));
        }
    }
    let body = &responses[0]["result"];
    let text = body["content"][0]["text"]
        .as_str()
        .ok_or("MCP response missing text")?;
    Ok(if body["isError"].as_bool().ok_or("missing MCP status")? {
        Value::String(text.into())
    } else {
        serde_json::from_str(text)?
    })
}

type RuntimeSetupFn = Box<dyn FnOnce(&mut FixtureRuntime) -> FixtureResult<()>>;

/// Builder for [`MuxControlFixture`].
pub struct MuxControlFixtureBuilder {
    prefix: String,
    existing_root: Option<PathBuf>,
    attach_hub: Option<(PathBuf, PathBuf)>,
    initial_clock_ms: u64,
    staged_packs: bool,
    demo_mode: bool,
    initial_cwd: Option<PathBuf>,
    probe: FakeHostProbe,
    use_live_probe: bool,
    caffeine_power: Option<Box<dyn Power>>,
    wait_ready: bool,
    runtime_setup: Option<RuntimeSetupFn>,
}

impl MuxControlFixtureBuilder {
    #[must_use]
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            existing_root: None,
            attach_hub: None,
            initial_clock_ms: 10_000,
            staged_packs: false,
            demo_mode: false,
            initial_cwd: None,
            probe: FakeHostProbe::new(),
            use_live_probe: false,
            caffeine_power: None,
            wait_ready: true,
            runtime_setup: None,
        }
    }

    #[must_use]
    pub fn in_dir(mut self, root: PathBuf) -> Self {
        self.existing_root = Some(root);
        self
    }

    /// Attaches `MuxRuntime` to an already-running [`IsolatedHub`] without re-opening `owod`.
    #[must_use]
    pub fn attach_to_hub(mut self, hub: &IsolatedHub) -> Self {
        self.attach_hub = Some((hub.root().to_path_buf(), hub.socket().to_path_buf()));
        self
    }

    #[must_use]
    pub fn clock_ms(mut self, ms: u64) -> Self {
        self.initial_clock_ms = ms;
        self
    }

    #[must_use]
    pub fn staged_packs(mut self, enabled: bool) -> Self {
        self.staged_packs = enabled;
        self
    }

    #[must_use]
    pub fn demo_mode(mut self, demo: bool) -> Self {
        self.demo_mode = demo;
        self
    }

    #[must_use]
    pub fn initial_cwd(mut self, cwd: PathBuf) -> Self {
        self.initial_cwd = Some(cwd);
        self
    }

    #[must_use]
    pub fn host_probe(mut self, probe: FakeHostProbe) -> Self {
        self.probe = probe;
        self.use_live_probe = false;
        self
    }

    #[must_use]
    pub fn use_live_host_probe(mut self) -> Self {
        self.use_live_probe = true;
        self
    }

    #[must_use]
    pub fn caffeine_power(mut self, power: Box<dyn Power>) -> Self {
        self.caffeine_power = Some(power);
        self
    }

    #[must_use]
    pub fn wait_ready(mut self, wait: bool) -> Self {
        self.wait_ready = wait;
        self
    }

    #[must_use]
    pub fn with_runtime_setup<F>(mut self, f: F) -> Self
    where
        F: FnOnce(&mut FixtureRuntime) -> FixtureResult<()> + 'static,
    {
        self.runtime_setup = Some(Box::new(f));
        self
    }

    pub fn spawn(self) -> FixtureResult<MuxControlFixture> {
        let hub = if let Some((root, socket)) = self.attach_hub {
            IsolatedHub::attach(root, socket)
        } else if let Some(dir) = self.existing_root {
            IsolatedHub::start_in_dir(&dir)?
        } else {
            IsolatedHub::start(&self.prefix)?
        };
        if self.staged_packs {
            stage_shipped_packs_in_owo_home(hub.root())?;
        }
        let clock = ManualClock::new(self.initial_clock_ms);
        let cwd = self.initial_cwd.unwrap_or_else(|| hub.root().to_path_buf());
        let mut app = if self.demo_mode {
            MuxRuntime::new_demo(
                clock.clone(),
                SceneRasterTarget::new()?,
                MockAudioBackend::new(),
            )?
        } else {
            MuxRuntime::new_live(
                clock.clone(),
                SceneRasterTarget::new()?,
                MockAudioBackend::new(),
                Some(cwd),
            )?
        };
        // Always isolate `owo_home` inside the fixture root so tests never touch live `~/.owo`.
        app = app.with_owo_home(hub.root().to_path_buf());
        let probe_arc: Arc<dyn HostProbePort> = if self.use_live_probe {
            Arc::new(LiveMacOsHostProbe)
        } else {
            Arc::new(self.probe.clone())
        };
        app.set_host_probe(probe_arc);

        let host_effects = Arc::new(Mutex::new(RecordingHostEffectExecutor::new()));
        let exec_trait: Arc<Mutex<dyn owo_mux::mux_controller::HostEffectExecutor + Send>> =
            host_effects.clone();
        app.set_host_effect_executor(Some(exec_trait));

        let host_wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&host_wakes);
        app.set_host_wake_callback(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));

        let caffeine_changes = self.caffeine_power.map(|power| app.install_caffeine(power));

        if let Some(setup) = self.runtime_setup {
            setup(&mut app)?;
        }

        let runtime = Arc::new(Mutex::new(app));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let rt = Arc::clone(&runtime);
            let sock = hub.socket().to_path_buf();
            let shutdown = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&sock, rt, shutdown))
        };
        let caffeine_worker = caffeine_changes.map(|changes| {
            let rt = Arc::clone(&runtime);
            let sock = hub.socket().to_path_buf();
            let shutdown = Arc::clone(&stop);
            thread::spawn(move || MuxRuntime::run_caffeine(rt, Some(sock), changes, shutdown))
        });

        let fixture = MuxControlFixture {
            hub,
            runtime,
            clock,
            probe: self.probe,
            host_effects,
            host_wakes,
            stop,
            worker: Some(worker),
            caffeine_worker,
        };

        if self.wait_ready {
            fixture.wait_until_mux_ready()?;
        }

        Ok(fixture)
    }
}

/// Unified disposable `owod` + `MuxRuntime` control-plane test fixture (`#604`).
///
/// Drives UI, CLI, and MCP paths through `mux.inject`, `mux.capture`, `mux.status`, and `owod`
/// RPCs with injected [`ManualClock`], [`FakeHostProbe`], and [`RecordingHostEffectExecutor`].
/// Cleans up worker threads, Unix socket, and temp dir automatically on `Drop`.
pub struct MuxControlFixture {
    hub: IsolatedHub,
    runtime: Arc<Mutex<FixtureRuntime>>,
    clock: ManualClock,
    probe: FakeHostProbe,
    host_effects: Arc<Mutex<RecordingHostEffectExecutor>>,
    host_wakes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<MuxExitReason, RenderError>>>,
    caffeine_worker: Option<JoinHandle<()>>,
}

impl MuxControlFixture {
    #[must_use]
    pub fn builder(prefix: impl Into<String>) -> MuxControlFixtureBuilder {
        MuxControlFixtureBuilder::new(prefix)
    }

    /// Spawns a default live [`MuxControlFixture`] with [`ManualClock`] and [`FakeHostProbe`].
    pub fn spawn(prefix: impl Into<String>) -> FixtureResult<Self> {
        Self::builder(prefix).spawn()
    }

    /// Waits until `mux.status` answers over `owod.sock` (no fixed sleep).
    pub fn wait_until_mux_ready(&self) -> FixtureResult {
        let mut observer = self.hub.connect_client()?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })
    }

    #[must_use]
    pub fn hub(&self) -> &IsolatedHub {
        &self.hub
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.hub.root()
    }

    #[must_use]
    pub fn socket(&self) -> &Path {
        self.hub.socket()
    }

    #[must_use]
    pub fn clock(&self) -> &ManualClock {
        &self.clock
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.clock.advance_ms(delta_ms)
    }

    #[must_use]
    pub fn probe(&self) -> &FakeHostProbe {
        &self.probe
    }

    #[must_use]
    pub fn runtime(&self) -> &Arc<Mutex<FixtureRuntime>> {
        &self.runtime
    }

    #[must_use]
    pub fn host_effects_sink(&self) -> &Arc<Mutex<RecordingHostEffectExecutor>> {
        &self.host_effects
    }

    #[must_use]
    pub fn host_effects(&self) -> Vec<HostEffect> {
        self.host_effects
            .lock()
            .map(|g| g.executed.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn take_host_effects(&self) -> Vec<HostEffect> {
        self.host_effects
            .lock()
            .map(|mut g| std::mem::take(&mut g.executed))
            .unwrap_or_default()
    }

    #[must_use]
    pub fn host_wake_count(&self) -> usize {
        self.host_wakes.load(Ordering::SeqCst)
    }

    /// Reads `mux.status` over `owod`.
    pub fn status(&self) -> FixtureResult<Value> {
        Ok(Value::Object(self.hub.dispatch_dynamic(
            "mux",
            "status",
            Map::new(),
        )?))
    }

    /// Sends a batch of `InputEvent`s through `mux.inject` over `owod`.
    pub fn inject_events(&self, events: Value) -> FixtureResult<Value> {
        let mut args = Map::new();
        args.insert("surface".into(), json!("mux"));
        args.insert("events".into(), events);
        Ok(Value::Object(
            self.hub.dispatch_dynamic("mux", "inject", args)?,
        ))
    }

    /// Sends typed [`InjectEvent`]s through `mux.inject` over `owod`.
    pub fn inject_typed(&self, events: &[InjectEvent]) -> FixtureResult<Value> {
        self.inject_events(serde_json::to_value(events)?)
    }

    /// Clicks a semantic `target_id` through `mux.inject`.
    pub fn click_target(&self, target_id: &str) -> FixtureResult<Value> {
        self.inject_typed(&[InjectEvent::PointerClick {
            x: 0.0,
            y: 0.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(target_id.to_owned()),
            meta: false,
        }])
    }

    /// Clicks an exact `(x, y)` viewport coordinate through `mux.inject`.
    pub fn click_point(&self, x: f64, y: f64) -> FixtureResult<Value> {
        self.inject_typed(&[InjectEvent::PointerClick {
            x,
            y,
            button: Some("left".into()),
            count: 1,
            target_id: None,
            meta: false,
        }])
    }

    /// Sends a keyboard `key_tap` through `mux.inject`.
    pub fn press_key(&self, key: &str, cmd: bool, shift: bool) -> FixtureResult<Value> {
        let mut modifiers = Vec::new();
        if cmd {
            modifiers.push("cmd".to_owned());
        }
        if shift {
            modifiers.push("shift".to_owned());
        }
        self.inject_typed(&[InjectEvent::KeyTap {
            key: key.to_owned(),
            modifiers,
            count: 1,
        }])
    }

    /// Sends a keyboard `key_tap` with explicit modifiers (`cmd`, `shift`, `ctrl`, `alt`).
    pub fn press_key_mods(&self, key: &str, modifiers: &[&str], count: u8) -> FixtureResult<Value> {
        self.inject_typed(&[InjectEvent::KeyTap {
            key: key.to_owned(),
            modifiers: modifiers.iter().map(|m| (*m).to_owned()).collect(),
            count,
        }])
    }

    /// Sends UTF-8 text input through `mux.inject`.
    pub fn type_text(&self, text: &str) -> FixtureResult<Value> {
        self.inject_typed(&[InjectEvent::Text {
            text: text.to_owned(),
        }])
    }

    /// Sends a scroll gesture through `mux.inject`.
    pub fn scroll(&self, x: f64, y: f64, dx: f64, dy: f64) -> FixtureResult<Value> {
        self.inject_typed(&[InjectEvent::Scroll { x, y, dx, dy }])
    }

    /// Opens Settings (`Cmd+,`) through `mux.inject`.
    pub fn open_settings(&self) -> FixtureResult<Value> {
        self.press_key(",", true, false)
    }

    /// Opens Settings (`Cmd+,`) and selects a category tab (e.g. `"auth"`, `"display"`).
    pub fn open_settings_category(&self, category_id: &str) -> FixtureResult<Value> {
        let _ = self.open_settings()?;
        self.click_target(&format!("settings_cat_{category_id}"))
    }

    /// Cycles Monitor / Wire Inspector (`Cmd+M`) through `mux.inject`.
    pub fn open_monitor(&self) -> FixtureResult<Value> {
        self.press_key("m", true, false)
    }

    /// Captures a headless PNG screenshot and optional `layout_rects` through `mux.capture`.
    pub fn capture(
        &self,
        out_path: Option<&Path>,
        include_layout_rects: bool,
    ) -> FixtureResult<Value> {
        self.capture_sized(None, None, out_path, include_layout_rects)
    }

    /// Captures a headless PNG screenshot at explicit dimensions through `mux.capture`.
    pub fn capture_sized(
        &self,
        width: Option<u32>,
        height: Option<u32>,
        out_path: Option<&Path>,
        include_layout_rects: bool,
    ) -> FixtureResult<Value> {
        let mut args = Map::new();
        args.insert("surface".into(), json!("mux"));
        if let Some(w) = width {
            args.insert("width".into(), json!(w));
        }
        if let Some(h) = height {
            args.insert("height".into(), json!(h));
        }
        if width.is_some() || height.is_some() {
            args.insert("scale".into(), json!(1.0));
        }
        if let Some(p) = out_path {
            args.insert("out_path".into(), json!(p.to_string_lossy()));
        }
        args.insert("include_layout_rects".into(), json!(include_layout_rects));
        Ok(Value::Object(
            self.hub.dispatch_dynamic("mux", "capture", args)?,
        ))
    }

    /// Cleanly stops worker threads and propagates any worker error before `Drop`.
    pub fn shutdown(mut self) -> FixtureResult {
        self.stop.store(true, Ordering::Release);
        if let Some(caffeine) = self.caffeine_worker.take() {
            caffeine.join().map_err(|_| "caffeine worker panicked")?;
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join().map_err(|_| "mux worker panicked")??;
        }
        Ok(())
    }
}

impl Drop for MuxControlFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(caffeine) = self.caffeine_worker.take() {
            let _ = caffeine.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Verifies all surface traces match identically.
pub fn assert_parity_traces_match(traces: &[Value], context: &str) -> FixtureResult {
    if traces.len() < 2 {
        return Err(format!("{context}: need at least 2 surface traces to check parity").into());
    }
    for (idx, trace) in traces.iter().enumerate().skip(1) {
        if &traces[0] != trace {
            return Err(format!(
                "{context}: parity mismatch between surface 0 and surface {idx}:\n  expected: {}\n  actual:   {}",
                traces[0], trace
            )
            .into());
        }
    }
    Ok(())
}

/// Verifies a REAL fixture-level fault-injected trace is rejected by the parity checker even when
/// final observable state matches identically (`#604`, Almanac Ch 1 "Test the checker itself").
///
/// Unlike mutating captured JSON in memory, `fault_injected` MUST be produced by actually
/// executing an extra leaf effect inside a disposable fixture. Every key in
/// `same_final_state_keys` is asserted EQUAL between `baseline` and `fault_injected` while the
/// full trace comparator is asserted to REJECT the pair.
pub fn assert_real_fault_rejected(
    baseline: &Value,
    fault_injected: &Value,
    same_final_state_keys: &[&str],
    context: &str,
) -> FixtureResult {
    for key in same_final_state_keys {
        let base_val = baseline.get(*key);
        let fault_val = fault_injected.get(*key);
        if base_val != fault_val {
            return Err(format!(
                "{context}: real fault-injection self-test expected identical final state on key '{key}', got baseline={base_val:?} vs fault={fault_val:?}"
            )
            .into());
        }
    }
    if baseline == fault_injected {
        return Err(format!(
            "{context}: parity checker FAILED TO DETECT real injected duplicate leaf effect! baseline == fault_injected == {baseline}"
        )
        .into());
    }
    Ok(())
}
