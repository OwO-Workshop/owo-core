//! Thin `owod.sock` RPC client wrapper for `owo-cli` (zero `rusqlite` dependency).

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use owo_ctl::{
    AbilitiesGetParams, AbilitiesGetResult, ClientIdentity, ConfigSetEntry, ConfigSetParams,
    CtlClient, CtlError, Envelope, ErrorCode, FEATURE_INBAND_STREAMS, FEATURE_RPC_CANCEL,
    HelloParams, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR, PeerAuthPolicy, PeerRole, ServiceCallParams, is_valid_service_id,
    resolve_socket_path, validate_third_party_service_id,
};
use serde_json::{Map, Value};

/// Default timeout when dialing `owod.sock`.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Config key prefix for explicit third-party plugin opt-in state (`plugins.<id>.enabled`).
pub const PLUGIN_ENABLED_CONFIG_PREFIX: &str = "plugins.";

/// Config key suffix for explicit third-party plugin opt-in state (`plugins.<id>.enabled`).
pub const PLUGIN_ENABLED_CONFIG_SUFFIX: &str = ".enabled";

/// Maximum non-response frames tolerated while waiting for a single RPC reply.
pub const MAX_INTERLEAVED_FRAMES: usize = 64;

/// Maximum buffered async notifications retained per client session (drop-oldest).
const MAX_BUFFERED_NOTIFICATIONS: usize = 128;

/// Async notification frame received while awaiting a synchronous RPC response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedNotification {
    pub method: String,
    pub seq: Option<u64>,
    pub ts_ms: Option<u64>,
    pub params: Map<String, Value>,
}

/// Typed errors returned by `owo-cli` RPC, dynamic dispatch, capture, and MCP layers.
#[derive(Debug)]
pub enum RpcError {
    Ctl(CtlError),
    ServiceNotFound {
        service_id: String,
    },
    ServiceOffline {
        service_id: String,
    },
    CommandNotFound {
        service_id: String,
        action: String,
        available: Vec<String>,
    },
    InvalidArgument(String),
    Protocol(String),
}

impl RpcError {
    /// Formats a 3-part plain-English error (`Error` / `Cause` / `Fix`) per `CHARTER.md` §1.3.
    #[must_use]
    pub fn format_three_part(&self) -> String {
        match self {
            Self::Ctl(err) => {
                let fix = match err {
                    CtlError::Io { .. } => "Verify `owod` is running (try `owo daemon status` or `owo doctor --fix`).",
                    CtlError::HandshakeRequired | CtlError::UnsupportedVersion(_) => {
                        "Restart or upgrade `owod` so it speaks `owo-ctl` v2.0.0."
                    }
                    CtlError::PeerAuth(_) => {
                        "Check socket ownership (`0700` dir, `0600` `owod.sock`) and run `owo doctor --fix`."
                    }
                    CtlError::Remote(remote) => match remote.code {
                        ErrorCode::MethodNotFound => {
                            "Run `owo <service> --help` or `owo mcp --list-tools` to inspect supported methods."
                        }
                        ErrorCode::Unavailable => {
                            "Start the target service or inspect `owod` logs before retrying."
                        }
                        _ => "Check the command arguments and retry.",
                    },
                    _ => "Inspect `owod` status or run `owo doctor` for diagnostics.",
                };
                format!("Error: RPC call failed.\nCause: {err}\nFix: {fix}")
            }
            Self::ServiceNotFound { service_id } => format!(
                "Error: Service '{service_id}' was not found.\nCause: No registered service with ID '{service_id}' is advertised by `owod`.\nFix: Ensure the service is installed and connected to `owod.sock`."
            ),
            Self::ServiceOffline { service_id } => format!(
                "Error: Service '{service_id}' is offline.\nCause: The service manifest is registered, but no live process is connected to `owod`.\nFix: Start '{service_id}' and retry."
            ),
            Self::CommandNotFound {
                service_id,
                action,
                available,
            } => {
                let avail_str = if available.is_empty() {
                    "(none)".to_owned()
                } else {
                    available.join(", ")
                };
                format!(
                    "Error: Command '{service_id}.{action}' is not advertised.\nCause: Service '{service_id}' does not declare action '{action}' in its AbilityManifest.\nFix: Use one of the advertised actions: {avail_str}."
                )
            }
            Self::InvalidArgument(msg) => format!(
                "Error: Invalid CLI argument.\nCause: {msg}\nFix: Pass valid arguments and run `owo --help` for usage."
            ),
            Self::Protocol(msg) => format!(
                "Error: Control-plane protocol violation.\nCause: {msg}\nFix: Verify `owod` and service versions match `owo-ctl` v2.0.0."
            ),
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_three_part())
    }
}

impl std::error::Error for RpcError {}

impl From<CtlError> for RpcError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

/// Returns the canonical `owod` config KV key storing opt-in state for a third-party plugin.
///
/// Fails closed if `plugin_id` is invalid or falls in the reserved first-party `owo`/`owod`/`owo-*`
/// namespace.
pub fn plugin_enabled_key(plugin_id: &str) -> Result<String, RpcError> {
    validate_third_party_service_id(plugin_id)?;
    Ok(format!(
        "{PLUGIN_ENABLED_CONFIG_PREFIX}{plugin_id}{PLUGIN_ENABLED_CONFIG_SUFFIX}"
    ))
}

/// Builds canonical `owo-ctl` v2 `HelloParams` for the `owo` CLI client.
#[must_use]
pub fn default_hello_params() -> HelloParams {
    let pid = std::process::id().max(1);
    HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("owo-cli-{pid}"),
        },
        capabilities: vec!["commands".into(), "config.get".into(), "config.set".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_INBAND_STREAMS.into()],
        required_features: Vec::new(),
    }
}

/// Thin synchronous RPC client over `owod.sock` wrapping [`owo_ctl::CtlClient`].
pub struct RpcClient<S> {
    client: CtlClient<S>,
    notifications: VecDeque<BufferedNotification>,
}

impl RpcClient<UnixStream> {
    /// Connects to the default resolved `owod.sock` path and completes the v2 `hello` handshake.
    pub fn connect_default() -> Result<Self, RpcError> {
        let path = resolve_socket_path()?;
        Self::connect(&path, DEFAULT_CONNECT_TIMEOUT)
    }

    /// Connects to `path` with default fail-closed peer authentication and completes `hello`.
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, RpcError> {
        let client = CtlClient::connect(path, timeout)?;
        Self::from_client_with_handshake(client, &default_hello_params())
    }

    /// Connects to `path` with an explicit [`PeerAuthPolicy`] and completes `hello`.
    pub fn connect_with_policy(
        path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
    ) -> Result<Self, RpcError> {
        let client = CtlClient::connect_with_policy(path, timeout, policy)?;
        Self::from_client_with_handshake(client, &default_hello_params())
    }
}

impl<S: Read + Write> RpcClient<S> {
    /// Executes the mandatory frame #1 `hello` handshake on `client` and wraps it.
    pub fn from_client_with_handshake(
        mut client: CtlClient<S>,
        hello: &HelloParams,
    ) -> Result<Self, RpcError> {
        let _ = client.handshake(hello)?;
        Ok(Self {
            client,
            notifications: VecDeque::new(),
        })
    }

    /// Wraps an already-handshaken [`CtlClient`], failing closed if `hello` was not completed.
    pub fn from_handshaken(client: CtlClient<S>) -> Result<Self, RpcError> {
        if !client.is_handshaken() {
            return Err(RpcError::Ctl(CtlError::HandshakeRequired));
        }
        Ok(Self {
            client,
            notifications: VecDeque::new(),
        })
    }

    /// Returns a shared reference to the underlying `owo-ctl` client.
    #[must_use]
    pub fn client(&self) -> &CtlClient<S> {
        &self.client
    }

    /// Drains all buffered notifications observed while awaiting RPC responses.
    pub fn drain_notifications(&mut self) -> Vec<BufferedNotification> {
        self.notifications.drain(..).collect()
    }

    /// Sends a synchronous RPC request, answering interleaved `Ping` frames and buffering
    /// interleaved `Notify` frames until the matching response arrives.
    pub fn call_raw(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        if !self.client.is_handshaken() {
            return Err(RpcError::Ctl(CtlError::HandshakeRequired));
        }
        let req_id = self.client.send_request(method, params)?;
        for _ in 0..=MAX_INTERLEAVED_FRAMES {
            match self.client.recv_envelope()? {
                Envelope::ResOk { id, result } if id == req_id => return Ok(result),
                Envelope::ResErr { id, error } if id == req_id => {
                    return Err(RpcError::Ctl(CtlError::Remote(error)));
                }
                Envelope::Ping { ts_ms } => {
                    self.client.send_pong(ts_ms)?;
                }
                Envelope::Pong { .. } => {}
                Envelope::Notify {
                    method,
                    seq,
                    ts_ms,
                    params,
                } => {
                    if let (Some(epoch), Some(s)) = (self.client.hub_epoch(), seq) {
                        let _ = self.client.observe_notify_seq(epoch, s);
                    }
                    if self.notifications.len() >= MAX_BUFFERED_NOTIFICATIONS {
                        let _ = self.notifications.pop_front();
                    }
                    self.notifications.push_back(BufferedNotification {
                        method,
                        seq,
                        ts_ms,
                        params,
                    });
                }
                other => {
                    return Err(RpcError::Protocol(format!(
                        "unexpected envelope while awaiting response for id {req_id}: {other:?}"
                    )));
                }
            }
        }
        Err(RpcError::Protocol(format!(
            "exceeded {MAX_INTERLEAVED_FRAMES} interleaved frames awaiting response for id {req_id}"
        )))
    }

    /// Calls `service.discover` (falling back once to `abilities.get` only on `METHOD_NOT_FOUND`)
    /// and validates the returned product abilities records.
    pub fn service_discover(
        &mut self,
        service_id: Option<&str>,
        include_offline: bool,
    ) -> Result<AbilitiesGetResult, RpcError> {
        let req = AbilitiesGetParams {
            service_id: service_id.map(str::to_owned),
            include_offline,
        };
        req.validate()?;
        let params = serialize_to_object(&req, "service.discover")?;

        let raw_map = match self.call_raw("service.discover", params.clone()) {
            Ok(map) => map,
            Err(RpcError::Ctl(CtlError::Remote(ref err)))
                if err.code == ErrorCode::MethodNotFound =>
            {
                self.call_raw("abilities.get", params)?
            }
            Err(err) => return Err(err),
        };

        parse_abilities_result(raw_map)
    }

    /// Validates and executes a `service.call` RPC over `owod.sock`.
    pub fn service_call(
        &mut self,
        params: &ServiceCallParams,
    ) -> Result<Map<String, Value>, RpcError> {
        params.validate()?;
        let map = serialize_to_object(params, "service.call")?;
        self.call_raw("service.call", map)
    }

    /// Dynamically discovers `<service_id>` via `service.discover`, verifies the action is
    /// advertised in its `AbilityManifest`, and dispatches via `service.call`.
    pub fn dispatch_dynamic(
        &mut self,
        service_id: &str,
        raw_action: &str,
        arguments: Map<String, Value>,
        timeout_ms: Option<u64>,
    ) -> Result<Map<String, Value>, RpcError> {
        if !is_valid_service_id(service_id) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid service_id '{service_id}' (expected lowercase letters, digits, or '-')"
            )));
        }
        if raw_action.is_empty() {
            return Err(RpcError::InvalidArgument(
                "missing command action name".to_owned(),
            ));
        }

        let discovered = self.service_discover(Some(service_id), true)?;
        let Some(product) = discovered
            .products
            .iter()
            .find(|p| p.service_id == service_id)
        else {
            return Err(RpcError::ServiceNotFound {
                service_id: service_id.to_owned(),
            });
        };
        if !product.online {
            return Err(RpcError::ServiceOffline {
                service_id: service_id.to_owned(),
            });
        }

        let normalized = raw_action.replace('-', "_");
        let prefix = format!("{service_id}.");
        let mut available = Vec::new();
        let mut resolved_action = None;

        for cmd in &product.abilities.commands {
            let Some(act) = cmd.name.strip_prefix(&prefix) else {
                continue;
            };
            available.push(act.to_owned());
            if act == raw_action || act == normalized {
                resolved_action = Some(act.to_owned());
            }
        }

        let Some(action) = resolved_action else {
            available.sort();
            return Err(RpcError::CommandNotFound {
                service_id: service_id.to_owned(),
                action: raw_action.to_owned(),
                available,
            });
        };

        let call = ServiceCallParams {
            service_id: service_id.to_owned(),
            action,
            arguments,
            timeout_ms,
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        self.service_call(&call)
    }

    /// Queries `owod` via `config.get` for explicitly enabled third-party plugins
    /// (`plugins.<id>.enabled == true`).
    pub fn get_enabled_plugins(&mut self) -> Result<BTreeSet<String>, RpcError> {
        let mut params = Map::new();
        params.insert(
            "prefix".to_owned(),
            Value::String(PLUGIN_ENABLED_CONFIG_PREFIX.to_owned()),
        );
        let raw = self.call_raw("config.get", params)?;
        Ok(extract_enabled_plugins(&raw))
    }

    /// Persists explicit opt-in (`true`) or opt-out (`false`) for a third-party plugin via
    /// `config.set` over `owod.sock` (`plugins.<id>.enabled`, zero `rusqlite`).
    pub fn set_plugin_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<Map<String, Value>, RpcError> {
        let key = plugin_enabled_key(plugin_id)?;
        let params = ConfigSetParams {
            entries: vec![ConfigSetEntry {
                key,
                value: Value::Bool(enabled),
                extra: Map::new(),
            }],
            client_id: self.client.client_id().map(str::to_owned),
            ..Default::default()
        };
        params.validate()?;
        let map = serialize_to_object(&params, "config.set")?;
        self.call_raw("config.set", map)
    }
}

/// Parses CLI arguments into a JSON object map for `owo <svc> <cmd>`.
///
/// Supports `--json '{"k":"v"}'`, `--key value`, `--key=value`, `key=value`, and boolean `--flag`.
pub fn parse_cli_arguments(args: &[String]) -> Result<Map<String, Value>, RpcError> {
    let mut out = Map::new();
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        if arg == "--json" {
            let Some(raw) = args.get(idx + 1) else {
                return Err(RpcError::InvalidArgument(
                    "--json requires a JSON object argument".to_owned(),
                ));
            };
            let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                RpcError::InvalidArgument(format!("invalid JSON passed to --json: {err}"))
            })?;
            let Value::Object(obj) = parsed else {
                return Err(RpcError::InvalidArgument(
                    "--json payload must be a JSON object".to_owned(),
                ));
            };
            for (k, v) in obj {
                out.insert(k, v);
            }
            idx += 2;
        } else if let Some(rest) = arg.strip_prefix("--") {
            if rest.is_empty() {
                return Err(RpcError::InvalidArgument(
                    "empty '--' flag is not supported".to_owned(),
                ));
            }
            if let Some((raw_key, raw_val)) = rest.split_once('=') {
                let key = normalize_arg_key(raw_key)?;
                out.insert(key, parse_scalar_or_json(raw_val));
                idx += 1;
            } else {
                let key = normalize_arg_key(rest)?;
                match args.get(idx + 1) {
                    Some(next) if !next.starts_with("--") => {
                        out.insert(key, parse_scalar_or_json(next));
                        idx += 2;
                    }
                    _ => {
                        out.insert(key, Value::Bool(true));
                        idx += 1;
                    }
                }
            }
        } else if let Some((raw_key, raw_val)) = arg.split_once('=') {
            let key = normalize_arg_key(raw_key)?;
            out.insert(key, parse_scalar_or_json(raw_val));
            idx += 1;
        } else {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected positional argument '{arg}' (use key=value, --key value, or --json '{{...}}')"
            )));
        }
    }

    Ok(out)
}

fn normalize_arg_key(raw: &str) -> Result<String, RpcError> {
    if raw.is_empty() || raw.len() > 64 {
        return Err(RpcError::InvalidArgument(format!(
            "invalid argument key '{raw}'"
        )));
    }
    let normalized = raw.replace('-', "_");
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(RpcError::InvalidArgument(format!(
            "invalid argument key '{raw}'"
        )));
    }
    Ok(normalized)
}

fn parse_scalar_or_json(raw: &str) -> Value {
    if raw == "true" {
        return Value::Bool(true);
    }
    if raw == "false" {
        return Value::Bool(false);
    }
    if raw == "null" {
        return Value::Null;
    }
    if let Ok(int_val) = raw.parse::<i64>() {
        return Value::from(int_val);
    }
    if (raw.starts_with('{') && raw.ends_with('}')) || (raw.starts_with('[') && raw.ends_with(']'))
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            return parsed;
        }
    }
    Value::String(raw.to_owned())
}

fn serialize_to_object<T: owo_ctl_serde_compat::SerializeCompat>(
    value: &T,
    label: &str,
) -> Result<Map<String, Value>, RpcError> {
    let json_val = value.to_json_value(label)?;
    match json_val {
        Value::Object(map) => Ok(map),
        _ => Err(RpcError::Protocol(format!(
            "{label} params did not serialize to a JSON object"
        ))),
    }
}

/// Thin internal adapter avoiding a direct `serde` crate dependency in `Cargo.toml`
/// (keeps `Cargo.lock` untouched while reusing `owo-ctl`'s serialized DTOs).
mod owo_ctl_serde_compat {
    use super::{AbilitiesGetParams, ConfigSetParams, RpcError, ServiceCallParams, Value};

    pub(crate) trait SerializeCompat {
        fn to_json_value(&self, label: &str) -> Result<Value, RpcError>;
    }

    impl SerializeCompat for AbilitiesGetParams {
        fn to_json_value(&self, label: &str) -> Result<Value, RpcError> {
            serde_json::to_value(self)
                .map_err(|err| RpcError::Protocol(format!("serialize {label}: {err}")))
        }
    }

    impl SerializeCompat for ServiceCallParams {
        fn to_json_value(&self, label: &str) -> Result<Value, RpcError> {
            serde_json::to_value(self)
                .map_err(|err| RpcError::Protocol(format!("serialize {label}: {err}")))
        }
    }

    impl SerializeCompat for ConfigSetParams {
        fn to_json_value(&self, label: &str) -> Result<Value, RpcError> {
            serde_json::to_value(self)
                .map_err(|err| RpcError::Protocol(format!("serialize {label}: {err}")))
        }
    }
}

fn parse_abilities_result(mut raw_map: Map<String, Value>) -> Result<AbilitiesGetResult, RpcError> {
    if !raw_map.contains_key("products") {
        if let Some(services) = raw_map.remove("services") {
            raw_map.insert("products".to_owned(), services);
        }
    }
    let result: AbilitiesGetResult = serde_json::from_value(Value::Object(raw_map))
        .map_err(|err| RpcError::Protocol(format!("invalid service.discover result: {err}")))?;
    result.validate()?;
    Ok(result)
}

fn extract_enabled_plugins(raw: &Map<String, Value>) -> BTreeSet<String> {
    let mut enabled = BTreeSet::new();

    // Shape 1: `{ "entries": { "plugins.<id>.enabled": true } }` or `{ "entries": [{ "key": ..., "value": ... }] }`
    if let Some(entries) = raw.get("entries") {
        collect_enabled_from_value(entries, &mut enabled);
    }
    // Shape 2: `{ "config": { "plugins.<id>.enabled": true } }` (legacy ConfigGetResult)
    if let Some(cfg) = raw.get("config") {
        collect_enabled_from_value(cfg, &mut enabled);
    }
    // Shape 3: `{ "values": { ... } }`
    if let Some(vals) = raw.get("values") {
        collect_enabled_from_value(vals, &mut enabled);
    }
    // Shape 4: flat key/value map directly on response object.
    collect_enabled_from_map(raw, &mut enabled);

    enabled
}

fn collect_enabled_from_value(val: &Value, out: &mut BTreeSet<String>) {
    match val {
        Value::Object(map) => collect_enabled_from_map(map, out),
        Value::Array(items) => {
            for item in items {
                if let (Some(key), Some(entry_val)) = (
                    item.get("key").and_then(Value::as_str),
                    item.get("value"),
                ) {
                    maybe_insert_enabled_plugin(key, entry_val, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_enabled_from_map(map: &Map<String, Value>, out: &mut BTreeSet<String>) {
    for (key, val) in map {
        maybe_insert_enabled_plugin(key, val, out);
    }
}

fn maybe_insert_enabled_plugin(key: &str, val: &Value, out: &mut BTreeSet<String>) {
    if val != &Value::Bool(true) {
        return;
    }
    let Some(rest) = key.strip_prefix(PLUGIN_ENABLED_CONFIG_PREFIX) else {
        return;
    };
    let Some(plugin_id) = rest.strip_suffix(PLUGIN_ENABLED_CONFIG_SUFFIX) else {
        return;
    };
    if validate_third_party_service_id(plugin_id).is_ok() {
        out.insert(plugin_id.to_owned());
    }
}
