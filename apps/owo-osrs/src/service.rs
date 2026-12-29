// SPDX-License-Identifier: Apache-2.0

//! `OsrsService`: `AbilityManifest` for `service_id: "osrs"`, idempotent RuneLite PGID
//! lifecycle (`osrs.launch`, `osrs.close`, `osrs.status`), zero-TCC screenshot orchestration
//! (`osrs.capture`, `osrs.screenshot`, `capture` alias), and internal bridge callbacks
//! (`bridge_state`, `bridge_screenshot_ready`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owo_ctl::{AbilityManifest, CommandSpec, EventSpec, RiskTier, SurfaceSpec};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

pub use crate::capture::DEFAULT_CAPTURE_TIMEOUT;
use crate::capture::{BridgeScreenshotReady, CaptureBridgePort, CaptureCoordinator};
use crate::error::OsrsError;
use crate::launcher::{LauncherConfig, PosixProcessRunner, ProcessRunner};
use crate::state::{BridgeStateUpdate, OSRS_SERVICE_ID, OsrsSessionState, now_unix_ms};
use crate::supervisor::SupervisorHandle;

/// Canonical list of advertised `osrs.*` commands in `AbilityManifest`.
pub const OSRS_TOOL_NAMES: [&str; 5] = [
    "osrs.launch",
    "osrs.close",
    "osrs.status",
    "osrs.capture",
    "osrs.screenshot",
];

/// Event topic asking the in-process RuneLite bridge to save and exit cleanly.
pub const EVENT_CMD_CLOSE: &str = "osrs.cmd.close";

/// Event topic requesting an in-process `DrawManager` PNG screenshot from the RuneLite bridge.
pub const EVENT_CMD_SCREENSHOT: &str = "osrs.cmd.screenshot";

/// Event topic emitted whenever `osrs.session` lifecycle or bridge state changes.
pub const EVENT_SESSION_CHANGED: &str = "osrs.session.changed";

/// Outgoing `events.emit` payload queued by [`OsrsService`] for the active `owod` session.
#[derive(Debug, Clone)]
pub struct OutgoingEvent {
    pub topic: String,
    pub payload: Map<String, Value>,
}

/// Shared `owod` event sink used by [`OsrsService`] and [`crate::supervisor::RuneLiteSupervisor`].
#[derive(Clone, Default)]
pub struct EventSink {
    inner: Arc<Mutex<Option<mpsc::Sender<OutgoingEvent>>>>,
}

impl EventSink {
    /// Attaches an active `owod` event sink.
    pub fn attach(&self, tx: mpsc::Sender<OutgoingEvent>) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(tx);
        }
    }

    /// Detaches the active `owod` event sink.
    pub fn detach(&self) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = None;
        }
    }

    /// Best-effort non-blocking emit used for `osrs.session.changed`.
    pub fn try_emit(&self, topic: &str, payload: Map<String, Value>) {
        let sender = self.inner.lock().ok().and_then(|s| s.clone());
        if let Some(tx) = sender {
            let _ = tx.try_send(OutgoingEvent {
                topic: topic.to_owned(),
                payload,
            });
        }
    }

    /// Reliable emit with a 1 s bound. Returns `false` when the sink is missing or full.
    pub async fn emit_reliable(&self, topic: &str, payload: Map<String, Value>) -> bool {
        let sender = self.inner.lock().ok().and_then(|s| s.clone());
        let Some(tx) = sender else {
            return false;
        };
        matches!(
            tokio::time::timeout(
                Duration::from_secs(1),
                tx.send(OutgoingEvent {
                    topic: topic.to_owned(),
                    payload,
                }),
            )
            .await,
            Ok(Ok(()))
        )
    }
}

fn empty_object_schema() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), Value::Object(Map::new()));
    map
}

fn object_schema(properties: Value) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), properties);
    map
}

fn command_spec(
    name: &str,
    description: &str,
    input_schema: Map<String, Value>,
    risk_tier: RiskTier,
    idempotent: bool,
) -> CommandSpec {
    CommandSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema: empty_object_schema(),
        risk_tier,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    }
}

fn event_spec(topic: &str, description: &str) -> EventSpec {
    EventSpec {
        topic: topic.to_owned(),
        description: description.to_owned(),
        payload_schema: None,
        extra: Map::new(),
    }
}

/// Builds the `AbilityManifest` registered with `owod` under `service_id: "osrs"`.
#[must_use]
pub fn osrs_ability_manifest() -> AbilityManifest {
    let capture_schema = object_schema(json!({
        "out_path": { "type": "string", "description": "Optional absolute .png output path" },
        "surface": { "type": "string" },
        "width": { "type": "integer", "minimum": 1, "maximum": 4096 },
        "height": { "type": "integer", "minimum": 1, "maximum": 4096 },
        "scale": { "type": "number", "minimum": 0.25, "maximum": 8.0 }
    }));

    AbilityManifest {
        commands: vec![
            command_spec(
                "osrs.launch",
                "Launch Old School RuneScape (RuneLite) locally in an isolated process group (idempotent).",
                empty_object_schema(),
                RiskTier::Write,
                true,
            ),
            command_spec(
                "osrs.close",
                "Close the local Old School RuneScape (RuneLite) session cleanly via osrs.cmd.close with PGID fallback (idempotent).",
                object_schema(json!({
                    "force": { "type": "boolean", "description": "Skip graceful wait and kill process group immediately" }
                })),
                RiskTier::Write,
                true,
            ),
            command_spec(
                "osrs.status",
                "Get the current Old School RuneScape (RuneLite) session lifecycle, bridge, docking, and attention status.",
                empty_object_schema(),
                RiskTier::ReadOnly,
                true,
            ),
            command_spec(
                "osrs.capture",
                "Capture an in-process zero-TCC PNG screenshot of Old School RuneScape via RuneLite DrawManager.",
                capture_schema.clone(),
                RiskTier::ReadOnly,
                false,
            ),
            command_spec(
                "osrs.screenshot",
                "Alias for osrs.capture: capture an in-process zero-TCC PNG screenshot of Old School RuneScape.",
                capture_schema,
                RiskTier::ReadOnly,
                false,
            ),
            // Internal RuneLite bridge callbacks (`bridge.*` stays hidden from LLM MCP tools
            // while passing `owod`'s fail-closed advertised-ability check, `BR-02`).
            command_spec(
                "bridge.bridge_state",
                "Internal RuneLite bridge state sync callback (liveness, docking, attention).",
                empty_object_schema(),
                RiskTier::Write,
                true,
            ),
            command_spec(
                "bridge.bridge_screenshot_ready",
                "Internal RuneLite bridge screenshot completion callback.",
                empty_object_schema(),
                RiskTier::Write,
                false,
            ),
        ],
        events: vec![
            event_spec(
                EVENT_CMD_CLOSE,
                "Command emitted by owo-osrsd asking the RuneLite bridge to exit cleanly.",
            ),
            event_spec(
                EVENT_CMD_SCREENSHOT,
                "Command emitted by owo-osrsd requesting an in-process DrawManager PNG capture.",
            ),
            event_spec(
                EVENT_SESSION_CHANGED,
                "Emitted whenever the local OSRS / RuneLite session state changes.",
            ),
        ],
        surfaces: vec![SurfaceSpec {
            surface: OSRS_SERVICE_ID.to_owned(),
            path: None,
            title: "Old School RuneScape (OSRS)".to_owned(),
            description: "Old School RuneScape (RuneLite) game viewport".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: false,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Core stateful service handling `osrs.*` actions, RuneLite child process lifecycle,
/// zero-TCC screenshots, and `osrs.session` state publishing.
pub struct OsrsService {
    config: Mutex<LauncherConfig>,
    saved_config_rev: AtomicU64,
    state_tx: watch::Sender<OsrsSessionState>,
    state_rx: watch::Receiver<OsrsSessionState>,
    supervisor: Mutex<Option<SupervisorHandle>>,
    runner: Arc<dyn ProcessRunner>,
    events: EventSink,
    captures: Arc<CaptureCoordinator>,
}

impl OsrsService {
    /// Creates a new [`OsrsService`] with the given launcher configuration.
    #[must_use]
    pub fn new(config: LauncherConfig) -> Self {
        Self::with_process_runner(config, Arc::new(PosixProcessRunner))
    }

    /// Creates a service with an explicit [`ProcessRunner`] (production or test double).
    #[must_use]
    pub fn with_process_runner(config: LauncherConfig, runner: Arc<dyn ProcessRunner>) -> Self {
        let initial = OsrsSessionState::stopped(now_unix_ms());
        let (state_tx, state_rx) = watch::channel(initial);
        Self {
            config: Mutex::new(config),
            saved_config_rev: AtomicU64::new(0),
            state_tx,
            state_rx,
            supervisor: Mutex::new(None),
            runner,
            events: EventSink::default(),
            captures: Arc::new(CaptureCoordinator::default()),
        }
    }

    /// Overrides the bounded screenshot wait timeout (primarily for fast tests).
    #[must_use]
    pub fn with_capture_timeout(mut self, timeout: Duration) -> Self {
        self.captures = Arc::new(CaptureCoordinator::new(timeout));
        self
    }

    /// Returns a watch receiver for reactive `StateTable` (`osrs.session`) publishing.
    #[must_use]
    pub fn state_receiver(&self) -> watch::Receiver<OsrsSessionState> {
        self.state_rx.clone()
    }

    /// Returns a snapshot of the current `osrs.session` state.
    #[must_use]
    pub fn current_state(&self) -> OsrsSessionState {
        self.state_rx.borrow().clone()
    }

    /// Returns the bounded `<= 4_096` B JSON object for `StateTable` key `osrs.session`.
    #[must_use]
    pub fn current_session_payload(&self) -> Map<String, Value> {
        self.state_rx.borrow().to_bounded_json_map()
    }

    /// Attaches an active `owod` event sink for `events.emit` notifications.
    pub fn attach_event_sink(&self, tx: mpsc::Sender<OutgoingEvent>) {
        self.events.attach(tx);
    }

    /// Detaches the active `owod` event sink, cancels in-flight captures, and resets
    /// `bridge_connected` so reconnects never republish stale bridge presence.
    pub fn on_owod_disconnected(&self) {
        self.events.detach();
        self.captures.cancel_all();
        if let Ok(slot) = self.supervisor.lock()
            && let Some(handle) = slot.as_ref()
        {
            handle.owod_disconnected();
        } else if self.current_state().bridge_connected {
            self.state_tx.send_modify(|s| {
                s.on_bridge_disconnected(now_unix_ms());
                if s.state == crate::state::SessionLifecycleState::Running {
                    s.on_stopped(now_unix_ms());
                }
            });
        }
    }

    /// Updates the socket path propagated as `OWO_CTL_SOCK` to spawned RuneLite children.
    pub fn set_socket_path(&self, socket_path: PathBuf) {
        if let Ok(mut cfg) = self.config.lock() {
            cfg.socket_path = Some(socket_path);
            self.notify_config(cfg.clone());
        }
    }

    /// Applies `osrs.*` config overrides from `owod` `config.get` (supporting both flat
    /// `"osrs.jre_path"` KV entries and nested `{"osrs": {"jre_path": ...}}` objects).
    pub fn apply_owod_config(&self, config_map: &Map<String, Value>) {
        let Ok(mut cfg) = self.config.lock() else {
            return;
        };
        let nested = config_map.get("osrs").and_then(Value::as_object);
        let lookup = |short: &str, flat: &str| -> Option<&Value> {
            config_map
                .get(flat)
                .or_else(|| nested.and_then(|n| n.get(short)))
        };
        if let Some(v) = lookup("jre_path", "osrs.jre_path") {
            cfg.jre_path = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("runelite_path", "osrs.runelite_path") {
            cfg.runelite_path = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("repo_dir", "osrs.repo_dir") {
            cfg.repo_dir = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("play_kit_jar", "osrs.play_kit_jar") {
            cfg.play_kit_jar = parse_optional_path_value(v);
        }
        let rev = self.saved_config_rev.fetch_add(1, Ordering::SeqCst) + 1;
        self.notify_config_with_rev(cfg.clone(), rev);
    }

    fn notify_config(&self, config: LauncherConfig) {
        let rev = self.saved_config_rev.load(Ordering::SeqCst);
        self.notify_config_with_rev(config, rev);
    }

    fn notify_config_with_rev(&self, config: LauncherConfig, rev: u64) {
        if let Ok(slot) = self.supervisor.lock()
            && let Some(handle) = slot.as_ref()
        {
            handle.update_config(config, rev);
        }
    }

    fn snapshot_config(&self) -> LauncherConfig {
        self.config
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    fn ensure_supervisor(&self) -> Result<SupervisorHandle, OsrsError> {
        let mut slot = self.supervisor.lock().map_err(|_| {
            OsrsError::Internal("supervisor lock poisoned".to_owned())
        })?;
        if let Some(handle) = slot.as_ref() {
            return Ok(handle.clone());
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(OsrsError::Unavailable(
                "RuneLite supervisor requires a Tokio runtime".to_owned(),
            ));
        }
        let handle = SupervisorHandle::spawn(
            self.snapshot_config(),
            self.saved_config_rev.load(Ordering::SeqCst),
            Arc::clone(&self.runner),
            self.events.clone(),
            self.captures.clone(),
            self.state_tx.clone(),
            self.state_rx.clone(),
        );
        *slot = Some(handle.clone());
        Ok(handle)
    }

    /// Dispatches a `service.call` action (accepting `"osrs.<action>"`, `"<action>"`,
    /// `"capture"` alias, and internal `"bridge_state"` / `"bridge_screenshot_ready"` callbacks).
    pub async fn handle_call(
        self: &Arc<Self>,
        action: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let canonical = action.strip_prefix("osrs.").unwrap_or(action);
        match canonical {
            "launch" => self.ensure_supervisor()?.launch().await,
            "close" => {
                let parsed: CloseArgs = parse_args(args)?;
                self.ensure_supervisor()?
                    .close(parsed.force.unwrap_or(false))
                    .await
            }
            "status" => Ok(self.current_session_payload()),
            "capture" | "screenshot" => self.call_capture(args).await,
            "bridge_state" => {
                let parsed: BridgeStateArgs = parse_args(args)?;
                self.ensure_supervisor()?
                    .bridge_state(parsed.session_epoch, parsed.into_update())
                    .await
            }
            "bridge_screenshot_ready" => self.call_bridge_screenshot_ready(args),
            other => Err(OsrsError::MethodNotFound(format!(
                "unknown osrs action '{other}'"
            ))),
        }
    }

    /// Terminates any active managed RuneLite process group cleanly on daemon shutdown
    /// (`lifecycle.quit`, `SIGTERM`/`SIGINT`, `SecurityHalted`, or `CONFLICT`).
    pub async fn shutdown_child(self: &Arc<Self>) {
        if let Ok(handle) = self.ensure_supervisor() {
            handle.shutdown().await;
        }
    }

    async fn call_capture(
        self: &Arc<Self>,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let parsed: CaptureArgs = parse_args(args)?;
        let owo_home = self.snapshot_config().effective_owo_home().ok_or_else(|| {
            OsrsError::Unavailable("cannot resolve OWO_HOME for capture storage".to_owned())
        })?;
        let state = self.current_state();
        let capture_result = self
            .captures
            .capture(
                owo_home,
                parsed.out_path,
                state.bridge_connected,
                state.docked,
                self.as_ref(),
            )
            .await?;

        match serde_json::to_value(&capture_result) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(OsrsError::Internal(
                "CaptureResult did not serialize to JSON object".to_owned(),
            )),
            Err(err) => Err(OsrsError::Internal(format!(
                "failed serializing CaptureResult: {err}"
            ))),
        }
    }

    fn call_bridge_screenshot_ready(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let parsed: BridgeScreenshotReadyArgs = parse_args(args)?;
        let request_id = parsed
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| OsrsError::InvalidParams("field 'request_id' is required".to_owned()))?
            .to_owned();

        let ready = BridgeScreenshotReady {
            request_id: request_id.clone(),
            ok: parsed.ok.unwrap_or(true),
            out_path: parsed.out_path,
            sha256: parsed.sha256,
            error: parsed.error,
        };
        self.captures.on_bridge_screenshot_ready(ready)?;

        let mut out = Map::new();
        out.insert("accepted".to_owned(), Value::Bool(true));
        out.insert("request_id".to_owned(), Value::String(request_id));
        Ok(out)
    }
}

impl CaptureBridgePort for OsrsService {
    async fn send_screenshot_command(
        &self,
        request_id: &str,
        staged_path: &Path,
    ) -> Result<(), OsrsError> {
        let mut evt = Map::new();
        evt.insert("request_id".to_owned(), Value::String(request_id.to_owned()));
        evt.insert(
            "out_path".to_owned(),
            Value::String(staged_path.to_string_lossy().into_owned()),
        );
        if self.events.emit_reliable(EVENT_CMD_SCREENSHOT, evt).await {
            Ok(())
        } else {
            Err(OsrsError::Unavailable(
                "owod event sink disconnected before screenshot command could be queued".to_owned(),
            ))
        }
    }
}

/// `osrs.close` arguments.
#[derive(Debug, Default, Deserialize)]
struct CloseArgs {
    #[serde(default)]
    force: Option<bool>,
}

/// `osrs.capture` / `osrs.screenshot` arguments.
#[derive(Debug, Default, Deserialize)]
struct CaptureArgs {
    #[serde(default)]
    out_path: Option<String>,
}

/// Internal `bridge_state` callback arguments.
#[derive(Debug, Default, Deserialize)]
struct BridgeStateArgs {
    #[serde(default)]
    bridge_connected: Option<bool>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    needs_attention: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_explicit_option")]
    attention_reason: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_explicit_option")]
    game_state: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_explicit_option")]
    world: Option<Option<u32>>,
    #[serde(default)]
    docked: Option<bool>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    running: Option<bool>,
    #[serde(default)]
    session_epoch: Option<u64>,
}

impl BridgeStateArgs {
    fn into_update(self) -> BridgeStateUpdate {
        BridgeStateUpdate {
            bridge_connected: self.bridge_connected,
            subtitle: self.subtitle,
            needs_attention: self.needs_attention,
            attention_reason: self.attention_reason,
            game_state: self.game_state,
            world: self.world,
            docked: self.docked,
            pid: self.pid,
            running: self.running,
        }
    }
}

/// Internal `bridge_screenshot_ready` callback arguments.
#[derive(Debug, Default, Deserialize)]
struct BridgeScreenshotReadyArgs {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    out_path: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn deserialize_explicit_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

fn parse_args<T: DeserializeOwned>(args: &Map<String, Value>) -> Result<T, OsrsError> {
    serde_json::from_value(Value::Object(args.clone())).map_err(|err| {
        OsrsError::InvalidParams(format!("invalid action arguments: {err}"))
    })
}

fn parse_optional_path_value(val: &Value) -> Option<PathBuf> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::synthetic_png;
    use crate::supervisor::{FakeProcessRunner, FakeStopBehavior, wait_until};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn make_launch_fixture(
        tag: &str,
    ) -> Result<(PathBuf, LauncherConfig), Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-svc-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let fake_jre = root.join("fake-java");
        fs::write(&fake_jre, b"not-executed")?;
        fs::set_permissions(&fake_jre, fs::Permissions::from_mode(0o700))?;
        let rl_home = root.join("runelite");
        let repo_dir = rl_home.join("repository2");
        fs::create_dir_all(&repo_dir)?;
        fs::write(repo_dir.join("client.jar"), b"jar")?;
        let cfg = LauncherConfig {
            jre_path: Some(fake_jre),
            runelite_home: Some(rl_home),
            repo_dir: Some(repo_dir),
            owo_home: Some(root.join("owo")),
            close_grace: Duration::from_millis(40),
            sigterm_grace: Duration::from_millis(40),
            ..LauncherConfig::default()
        };
        Ok((root, cfg))
    }

    #[test]
    fn ability_manifest_validates_strictly_with_owo_ctl() -> Result<(), Box<dyn std::error::Error>> {
        let manifest = osrs_ability_manifest();
        manifest.validate()?;
        let public_names: Vec<&str> = manifest
            .commands
            .iter()
            .map(|c| c.name.as_str())
            .filter(|n| !n.starts_with("bridge."))
            .collect();
        assert_eq!(public_names, OSRS_TOOL_NAMES);
        assert!(
            manifest
                .commands
                .iter()
                .any(|c| c.name == "bridge.bridge_state")
        );
        assert!(
            manifest
                .commands
                .iter()
                .any(|c| c.name == "bridge.bridge_screenshot_ready")
        );
        assert_eq!(manifest.surfaces.len(), 1);
        assert_eq!(manifest.surfaces[0].surface, "osrs");
        assert!(manifest.surfaces[0].supports_capture);
        assert!(!manifest.surfaces[0].supports_inject);
        let topics: Vec<&str> = manifest.events.iter().map(|e| e.topic.as_str()).collect();
        assert_eq!(
            topics,
            vec![EVENT_CMD_CLOSE, EVENT_CMD_SCREENSHOT, EVENT_SESSION_CHANGED]
        );
        Ok(())
    }

    #[test]
    fn component_manifest_parses_strictly_via_owo_ctl() -> Result<(), Box<dyn std::error::Error>> {
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
        let bytes = fs::read(&manifest_path)?;
        let parsed = owo_ctl::manifest::parse_component_manifest_bytes(
            &bytes,
            &manifest_path,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            None,
            owo_ctl::manifest::ManifestParseMode::StrictV2,
        )?;
        assert_eq!(parsed.service_id, "osrs");
        assert_eq!(parsed.name.as_deref(), Some("OwO OSRS"));
        assert_eq!(parsed.display_name, "Old School RuneScape (OSRS)");
        let launch = parsed.launch.as_ref().ok_or("missing launch section")?;
        assert!(launch.on_demand);
        assert!(!launch.run_at_load);
        assert_eq!(launch.label.as_deref(), Some("dev.owo.osrsd"));
        assert_eq!(launch.bundle_name.as_deref(), Some("OwO OSRS.app"));
        Ok(())
    }

    #[test]
    fn apply_owod_config_handles_flat_and_nested_overrides_and_clears() {
        let svc = OsrsService::new(LauncherConfig::default());
        let mut flat = Map::new();
        flat.insert("osrs.jre_path".into(), json!("/custom/java"));
        flat.insert("osrs.repo_dir".into(), json!("/custom/repo"));
        svc.apply_owod_config(&flat);
        let snap1 = svc.snapshot_config();
        assert_eq!(snap1.jre_path.as_deref(), Some(Path::new("/custom/java")));
        assert_eq!(snap1.repo_dir.as_deref(), Some(Path::new("/custom/repo")));

        let mut nested = Map::new();
        nested.insert(
            "osrs".into(),
            json!({ "jre_path": null, "play_kit_jar": "/custom/kit.jar" }),
        );
        svc.apply_owod_config(&nested);
        let snap2 = svc.snapshot_config();
        assert!(snap2.jre_path.is_none());
        assert_eq!(
            snap2.play_kit_jar.as_deref(),
            Some(Path::new("/custom/kit.jar"))
        );
    }

    #[tokio::test]
    async fn concurrent_launch_is_idempotent_single_spawn_and_close_when_stopped_is_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, cfg) = make_launch_fixture("idemp")?;
        let runner = Arc::new(FakeProcessRunner::new(FakeStopBehavior::Graceful));
        let svc = Arc::new(OsrsService::with_process_runner(
            cfg,
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));

        let closed_idle = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed_idle["already_stopped"], Value::Bool(true));

        let empty = Map::new();
        let (r1, r2, r3, r4) = tokio::join!(
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
        );
        let results = [r1?, r2?, r3?, r4?];
        let launched_count = results
            .iter()
            .filter(|r| r["launched"] == Value::Bool(true))
            .count();
        assert_eq!(launched_count, 1);
        assert_eq!(runner.spawn_count(), 1);
        let pid0 = results[0]["pid"].as_u64().ok_or("missing pid")?;
        assert!(pid0 > 0);
        assert!(results.iter().all(|r| r["pid"].as_u64() == Some(pid0)));

        let closed = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed["closed"], Value::Bool(true));
        let closed_again = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed_again["already_stopped"], Value::Bool(true));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn stale_bridge_state_after_close_cannot_wedge_launch()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, cfg) = make_launch_fixture("epoch")?;
        let runner = Arc::new(FakeProcessRunner::new(FakeStopBehavior::Graceful));
        let svc = Arc::new(OsrsService::with_process_runner(
            cfg,
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));
        let launched = svc.handle_call("osrs.launch", &Map::new()).await?;
        assert_eq!(launched["launched"], Value::Bool(true));

        let mut live = Map::new();
        live.insert("bridge_connected".to_owned(), Value::Bool(true));
        live.insert("running".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &live).await?;

        let closed = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed["closed"], Value::Bool(true));
        assert_eq!(svc.current_state().state, crate::state::SessionLifecycleState::Stopped);

        let stale = svc.handle_call("bridge_state", &live).await?;
        assert_eq!(stale["session"]["state"], Value::String("stopped".to_owned()));
        assert_eq!(
            svc.current_state().state,
            crate::state::SessionLifecycleState::Stopped
        );

        let relaunch = svc.handle_call("osrs.launch", &Map::new()).await?;
        assert_eq!(relaunch["launched"], Value::Bool(true));
        assert_eq!(relaunch["already_running"], Value::Bool(false));
        assert_eq!(runner.spawn_count(), 2);

        let _ = svc.handle_call("osrs.close", &Map::new()).await?;
        let mut disconnected = Map::new();
        disconnected.insert("bridge_connected".to_owned(), Value::Bool(false));
        let _ = svc.handle_call("bridge_state", &disconnected).await?;
        let reconnected = svc.handle_call("bridge_state", &live).await?;
        assert_eq!(
            reconnected["session"]["state"],
            Value::String("running".to_owned())
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn external_bridge_close_fails_closed_when_cmd_close_cannot_be_queued()
    -> Result<(), Box<dyn std::error::Error>> {
        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let mut live = Map::new();
        live.insert("bridge_connected".to_owned(), Value::Bool(true));
        live.insert("running".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &live).await?;
        assert!(svc.current_state().bridge_connected);

        let err = svc
            .handle_call("osrs.close", &Map::new())
            .await
            .err()
            .ok_or("expected unavailable close")?;
        assert_eq!(err.code(), owo_ctl::ErrorCode::Unavailable);
        assert!(svc.current_state().bridge_connected);
        assert_eq!(
            svc.current_state().state,
            crate::state::SessionLifecycleState::Running
        );
        Ok(())
    }

    #[tokio::test]
    async fn typed_args_preserve_null_vs_omitted_and_reject_wrong_types()
    -> Result<(), Box<dyn std::error::Error>> {
        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let mut live = Map::new();
        live.insert("bridge_connected".to_owned(), Value::Bool(true));
        live.insert(
            "attention_reason".to_owned(),
            Value::String("needs login".to_owned()),
        );
        live.insert("world".to_owned(), Value::from(330));
        live.insert("game_state".to_owned(), Value::String("LOGGED_IN".to_owned()));
        live.insert("needs_attention".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &live).await?;
        assert_eq!(
            svc.current_state().attention_reason.as_deref(),
            Some("needs login")
        );
        assert_eq!(svc.current_state().world, Some(330));

        let mut omitted = Map::new();
        omitted.insert("bridge_connected".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &omitted).await?;
        assert_eq!(
            svc.current_state().attention_reason.as_deref(),
            Some("needs login")
        );
        assert_eq!(svc.current_state().world, Some(330));

        let mut clear = Map::new();
        clear.insert("bridge_connected".to_owned(), Value::Bool(true));
        clear.insert("attention_reason".to_owned(), Value::Null);
        clear.insert("world".to_owned(), Value::Null);
        clear.insert("game_state".to_owned(), Value::Null);
        let _ = svc.handle_call("bridge_state", &clear).await?;
        assert!(svc.current_state().attention_reason.is_none());
        assert!(svc.current_state().world.is_none());
        assert!(svc.current_state().game_state.is_none());

        let mut bad_close = Map::new();
        bad_close.insert("force".to_owned(), Value::String("yes".to_owned()));
        let err = svc
            .handle_call("osrs.close", &bad_close)
            .await
            .err()
            .ok_or("expected invalid force")?;
        assert_eq!(err.code(), owo_ctl::ErrorCode::InvalidParams);

        let mut bad_world = Map::new();
        bad_world.insert("world".to_owned(), Value::String("330".to_owned()));
        let err = svc
            .handle_call("bridge_state", &bad_world)
            .await
            .err()
            .ok_or("expected invalid world")?;
        assert_eq!(err.code(), owo_ctl::ErrorCode::InvalidParams);
        Ok(())
    }

    #[tokio::test]
    async fn idle_running_session_detects_child_exit_without_poll_timer()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, cfg) = make_launch_fixture("idle")?;
        let runner = Arc::new(FakeProcessRunner::new(FakeStopBehavior::SigTerm));
        let svc = Arc::new(OsrsService::with_process_runner(
            cfg,
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));
        let _ = svc.handle_call("osrs.launch", &Map::new()).await?;
        assert!(svc.current_state().running);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(svc.current_state().running);

        runner.complete_live_child();
        let stopped = wait_until(Duration::from_millis(50), || {
            svc.current_state().state == crate::state::SessionLifecycleState::Stopped
        })
        .await;
        assert!(stopped, "child exit must stop the session without a 100ms poll");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn fake_close_escalation_matrix_covers_graceful_sigterm_sigkill_and_force()
    -> Result<(), Box<dyn std::error::Error>> {
        for (behavior, force, expected) in [
            (FakeStopBehavior::Graceful, false, "graceful_event"),
            (FakeStopBehavior::SigTerm, false, "sigterm"),
            (FakeStopBehavior::SigKill, false, "sigkill"),
            (FakeStopBehavior::SigKill, true, "sigkill"),
        ] {
            let (root, cfg) = make_launch_fixture("esc")?;
            let runner = Arc::new(FakeProcessRunner::new(behavior));
            let svc = Arc::new(OsrsService::with_process_runner(
                cfg,
                runner as Arc<dyn ProcessRunner>,
            ));
            let _ = svc.handle_call("osrs.launch", &Map::new()).await?;
            let mut args = Map::new();
            if force {
                args.insert("force".to_owned(), Value::Bool(true));
            }
            let closed = svc.handle_call("osrs.close", &args).await?;
            assert_eq!(closed["escalation"], Value::String(expected.to_owned()));
            let _ = fs::remove_dir_all(&root);
        }
        Ok(())
    }

    #[tokio::test]
    async fn already_exited_child_close_reports_already_exited_or_already_stopped()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, cfg) = make_launch_fixture("already")?;
        let runner = Arc::new(FakeProcessRunner::new(FakeStopBehavior::Graceful));
        let svc = Arc::new(OsrsService::with_process_runner(
            cfg,
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));
        let _ = svc.handle_call("osrs.launch", &Map::new()).await?;
        runner.complete_live_child();
        let closed = svc.handle_call("osrs.close", &Map::new()).await?;
        let already_exited = closed.get("escalation") == Some(&Value::String("already_exited".to_owned()));
        let already_stopped = closed.get("already_stopped") == Some(&Value::Bool(true));
        assert!(
            already_exited || already_stopped,
            "close after child exit must be already_exited or already_stopped, got {closed:?}"
        );
        assert_eq!(
            svc.current_state().state,
            crate::state::SessionLifecycleState::Stopped
        );
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn paused_time_interleaves_launch_close_bridge_and_disconnect_without_wedging()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, cfg) = make_launch_fixture("sim")?;
        let runner = Arc::new(FakeProcessRunner::new(FakeStopBehavior::Graceful));
        let svc = Arc::new(OsrsService::with_process_runner(
            cfg,
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));
        tokio::time::pause();
        let _ = svc.handle_call("osrs.launch", &Map::new()).await?;
        let mut live = Map::new();
        live.insert("bridge_connected".to_owned(), Value::Bool(true));
        live.insert("running".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &live).await?;
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(svc.current_state().running);

        let close_svc = Arc::clone(&svc);
        let close_task = tokio::spawn(async move { close_svc.handle_call("osrs.close", &Map::new()).await });
        let stale_svc = Arc::clone(&svc);
        let stale_live = live.clone();
        let stale_task = tokio::spawn(async move { stale_svc.handle_call("bridge_state", &stale_live).await });
        let _ = close_task.await??;
        let _ = stale_task.await??;
        assert_eq!(
            svc.current_state().state,
            crate::state::SessionLifecycleState::Stopped
        );

        svc.on_owod_disconnected();
        let relaunch = svc.handle_call("osrs.launch", &Map::new()).await?;
        assert_eq!(relaunch["launched"], Value::Bool(true));
        runner.complete_live_child();
        let stopped = wait_until(Duration::from_secs(1), || {
            svc.current_state().state == crate::state::SessionLifecycleState::Stopped
        })
        .await;
        assert!(stopped);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn capture_round_trip_validates_png_cleans_bad_auto_files_and_preserves_existing_out_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-svc-cap-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;

        let svc = Arc::new(
            OsrsService::new(LauncherConfig {
                owo_home: Some(root.join("owo")),
                ..LauncherConfig::default()
            })
            .with_capture_timeout(Duration::from_millis(250)),
        );
        let (evt_tx, mut evt_rx) = mpsc::channel(16);
        svc.attach_event_sink(evt_tx);

        let mut bs = Map::new();
        bs.insert("bridge_connected".to_owned(), Value::Bool(true));
        bs.insert("docked".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &bs).await?;
        let _ = evt_rx.try_recv();

        let svc_clone = Arc::clone(&svc);
        let cap_task = tokio::spawn(async move { svc_clone.handle_call("capture", &Map::new()).await });

        let cmd_evt = loop {
            let e = evt_rx.recv().await.ok_or("event sink closed")?;
            if e.topic == EVENT_CMD_SCREENSHOT {
                break e;
            }
        };
        let req_id = cmd_evt.payload["request_id"]
            .as_str()
            .ok_or("missing request_id")?
            .to_owned();
        let out_path = cmd_evt.payload["out_path"]
            .as_str()
            .ok_or("missing out_path")?
            .to_owned();
        let png = synthetic_png(800, 600);
        fs::write(&out_path, &png)?;

        let mut ready = Map::new();
        ready.insert("request_id".to_owned(), Value::String(req_id));
        ready.insert("ok".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_screenshot_ready", &ready).await?;

        let cap_res = cap_task.await??;
        assert_eq!(cap_res["width"], Value::from(800));
        assert_eq!(cap_res["height"], Value::from(600));
        assert_eq!(cap_res["display_mode"], Value::String("docked".to_owned()));
        assert_eq!(cap_res["sha256"], Value::String(owo_ctl::sha256_hex(&png)));

        let svc_clone2 = Arc::clone(&svc);
        let cap_task2 =
            tokio::spawn(async move { svc_clone2.handle_call("osrs.screenshot", &Map::new()).await });
        let cmd_evt2 = loop {
            let e = evt_rx.recv().await.ok_or("event sink closed")?;
            if e.topic == EVENT_CMD_SCREENSHOT {
                break e;
            }
        };
        let req_id2 = cmd_evt2.payload["request_id"]
            .as_str()
            .ok_or("missing request_id")?
            .to_owned();
        let out_path2 = cmd_evt2.payload["out_path"]
            .as_str()
            .ok_or("missing out_path")?
            .to_owned();
        fs::write(&out_path2, b"not-a-valid-png")?;
        let mut ready2 = Map::new();
        ready2.insert("request_id".to_owned(), Value::String(req_id2));
        ready2.insert("ok".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_screenshot_ready", &ready2).await?;
        assert!(cap_task2.await?.is_err());
        assert!(!Path::new(&out_path2).exists(), "corrupt auto-allocated PNG should be removed");

        let user_png = root.join("keep-me.png");
        fs::write(&user_png, &png)?;
        let mut out_args = Map::new();
        out_args.insert(
            "out_path".to_owned(),
            Value::String(user_png.to_string_lossy().into_owned()),
        );
        assert!(svc.handle_call("osrs.capture", &out_args).await.is_err());
        assert_eq!(fs::read(&user_png)?, png);

        svc.on_owod_disconnected();
        let mut bs2 = Map::new();
        bs2.insert("bridge_connected".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &bs2).await?;
        let err = svc
            .handle_call("osrs.capture", &Map::new())
            .await
            .err()
            .ok_or("expected unavailable error")?;
        assert_eq!(err.code(), owo_ctl::ErrorCode::Unavailable);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn external_out_path_stays_jailed_in_cmd_event_and_promotes_atomically()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-svc-ext-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let external_dir = root.join("approved");
        fs::create_dir_all(&external_dir)?;
        fs::set_permissions(&external_dir, fs::Permissions::from_mode(0o700))?;

        let owo_home = root.join("owo");
        let captures_root = owo_home.join("global/captures");

        let svc = Arc::new(
            OsrsService::new(LauncherConfig {
                owo_home: Some(owo_home.clone()),
                ..LauncherConfig::default()
            })
            .with_capture_timeout(Duration::from_secs(2)),
        );
        let (evt_tx, mut evt_rx) = mpsc::channel(16);
        svc.attach_event_sink(evt_tx);
        let mut bs = Map::new();
        bs.insert("bridge_connected".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &bs).await?;
        let _ = evt_rx.try_recv();

        let external_target = external_dir.join("shot.png");
        let mut args = Map::new();
        args.insert(
            "out_path".to_owned(),
            Value::String(external_target.to_string_lossy().into_owned()),
        );
        let svc_c1 = Arc::clone(&svc);
        let task_c1 = tokio::spawn(async move { svc_c1.handle_call("osrs.capture", &args).await });
        let cmd_evt = loop {
            let e = evt_rx.recv().await.ok_or("event sink closed")?;
            if e.topic == EVENT_CMD_SCREENSHOT {
                break e;
            }
        };
        let emitted_path = PathBuf::from(
            cmd_evt.payload["out_path"]
                .as_str()
                .ok_or("missing out_path")?,
        );
        let req_id = cmd_evt.payload["request_id"]
            .as_str()
            .ok_or("missing request_id")?
            .to_owned();

        assert!(
            emitted_path.starts_with(&captures_root),
            "osrs.cmd.screenshot must stay jailed under '{}', got '{}'",
            captures_root.display(),
            emitted_path.display()
        );
        assert!(
            !external_target.exists(),
            "external --out must not be pre-created before bridge writes & validates"
        );

        let png = synthetic_png(320, 240);
        fs::write(&emitted_path, &png)?;
        fs::set_permissions(&emitted_path, fs::Permissions::from_mode(0o600))?;
        let mut ready = Map::new();
        ready.insert("request_id".to_owned(), Value::String(req_id));
        ready.insert("ok".to_owned(), Value::Bool(true));
        ready.insert(
            "out_path".to_owned(),
            Value::String(emitted_path.to_string_lossy().into_owned()),
        );
        ready.insert("sha256".to_owned(), Value::String(owo_ctl::sha256_hex(&png)));
        let _ = svc.handle_call("bridge_screenshot_ready", &ready).await?;

        let cap_res = task_c1.await??;
        assert_eq!(
            cap_res["png_path"],
            Value::String(external_target.to_string_lossy().into_owned())
        );
        assert_eq!(cap_res["sha256"], Value::String(owo_ctl::sha256_hex(&png)));
        assert_eq!(fs::read(&external_target)?, png);
        assert_eq!(
            fs::symlink_metadata(&external_target)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(!emitted_path.exists(), "staged file must be removed after promotion");

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
