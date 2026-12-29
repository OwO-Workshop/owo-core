//! Thin `owod.sock` RPC client wrapper for `owo-cli` (zero `rusqlite` dependency).

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::{
    connect_verified_with_policy, is_security_error, is_valid_approval_id, is_valid_config_key,
    is_valid_service_id, parse_hub_draining_reconnect_ms, resolve_socket_path,
    validate_host_id, validate_idempotency_key, validate_third_party_service_id,
    verify_client_peer_with_policy, AbilitiesGetParams, AbilitiesGetResult, ClientIdentity,
    ComponentListParams, ComponentListResult, ConfigGetParams, ConfigSetEntry, ConfigSetParams,
    CtlClient, CtlError, Envelope, ErrorCode, EventSubscribeParams, HelloParams, PeerAuthPolicy,
    PeerRole, ServiceCallParams, VerifiedPeer, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    RESERVED_HOST_ALL,
};
use serde_json::{Map, Value};

pub use owo_ctl::ResolvedAuthRef;

/// Default socket I/O timeout exceeding the `5_000 ms` cold-start plus `30_000 ms`
/// maximum `ServiceCallParams` budgets with 2 s slack.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(37);

/// Canonical `owod` config KV key storing the sorted array of explicitly enabled third-party
/// plugin IDs (`plugins.enabled`, avoiding `ConfigStore` secret-substring rejections on IDs like
/// `token-counter`).
pub const PLUGINS_ENABLED_CONFIG_KEY: &str = "plugins.enabled";

/// Legacy per-plugin config key prefix still accepted on read (`plugins.<id>.enabled`).
const LEGACY_PLUGIN_KEY_PREFIX: &str = "plugins.";
const LEGACY_PLUGIN_KEY_SUFFIX: &str = ".enabled";

/// Maximum non-response frames tolerated while waiting for a single RPC reply.
pub const MAX_INTERLEAVED_FRAMES: usize = 64;

/// Maximum buffered async notification method names retained per client session (drop-oldest).
const MAX_BUFFERED_NOTIFICATIONS: usize = 128;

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
    DoctorFailed {
        cause: String,
        fix: String,
    },
    Protocol(String),
    StreamPoisoned,
    /// Host-security violation previously halted this session fail-closed (`CHARTER.md` §2.2).
    SecurityHalted,
    /// Third-party plugin is blocked fail-closed until explicitly enabled via `owo plugin enable`.
    PluginDisabled {
        service_id: String,
    },
    /// Local child process spawned by `owo auth exec` exited with non-zero status code.
    ChildExited(u8),
}

impl RpcError {
    /// Formats a 3-part plain-English error (`Error` / `Cause` / `Fix`) per `CHARTER.md` §1.3.
    #[must_use]
    pub fn format_three_part(&self) -> String {
        match self {
            Self::Ctl(err) => {
                let headline = match err {
                    CtlError::Remote(remote) if remote.code == ErrorCode::ApprovalRequired => {
                        "Error: Approval required."
                    }
                    _ => "Error: RPC call failed.",
                };
                let mut cause = match err {
                    CtlError::Remote(remote) => {
                        let clean_msg = sanitize_single_line_remote_message(&remote.message);
                        format!("{}: {clean_msg}", remote.code)
                    }
                    _ => err.to_string(),
                };
                let fix = match err {
                    CtlError::Io { .. } => {
                        "Verify `owod` is running (try `owo daemon status` or `owo doctor --fix`)."
                            .to_owned()
                    }
                    CtlError::HandshakeRequired | CtlError::UnsupportedVersion(_) => {
                        "Restart or upgrade `owod` so it speaks `owo-ctl` v2.0.0.".to_owned()
                    }
                    CtlError::PeerAuth(_) => {
                        "Check socket ownership (`0700` dir, `0600` `owod.sock`) and run `owo doctor --fix`."
                            .to_owned()
                    }
                    CtlError::Remote(remote) => {
                        if let Some(tail) = remote
                            .data
                            .as_ref()
                            .and_then(|d| d.get("stderr_tail"))
                            .and_then(Value::as_str)
                            .and_then(sanitize_single_line_stderr_tail)
                        {
                            cause = format!("{cause} (stderr: {tail})");
                        }
                        if let Some(recovery_cmd) = trusted_cold_start_recovery_cmd(remote) {
                            format!(
                                "Run `{recovery_cmd}` or inspect `owod` logs before retrying."
                            )
                        } else {
                            match remote.code {
                                ErrorCode::MethodNotFound => {
                                    "Run `owo <service> --help` or `owo mcp --list-tools` to inspect supported methods."
                                        .to_owned()
                                }
                                ErrorCode::Unavailable => {
                                    "Start the target service or inspect `owod` logs before retrying."
                                        .to_owned()
                                }
                                ErrorCode::Timeout => {
                                    "Inspect service health or retry with a larger timeout."
                                        .to_owned()
                                }
                                ErrorCode::ApprovalRequired => {
                                    if let Some(approval_id) = remote
                                        .approval_id
                                        .as_deref()
                                        .filter(|id| is_valid_approval_id(id))
                                    {
                                        cause = format!("{cause} (approval_id: {approval_id})");
                                        format!(
                                            "Approve request '{approval_id}' and retry once with `--approval-token {approval_id}` (CLI) or `params._meta.approval_token` (MCP)."
                                        )
                                    } else {
                                        "Obtain a single-use approval token and retry once with `--approval-token <apr_id>` (CLI) or `params._meta.approval_token` (MCP)."
                                            .to_owned()
                                    }
                                }
                                _ => "Check the command arguments and retry.".to_owned(),
                            }
                        }
                    }
                    _ => "Inspect `owod` status or run `owo doctor` for diagnostics.".to_owned(),
                };
                format!("{headline}\nCause: {cause}\nFix: {fix}")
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
            Self::DoctorFailed { cause, fix } => {
                format!("Error: Health check failed.\nCause: {cause}\nFix: {fix}")
            }
            Self::Protocol(msg) => format!(
                "Error: Control-plane protocol violation.\nCause: {msg}\nFix: Verify `owod` and service versions match `owo-ctl` v2.0.0."
            ),
            Self::StreamPoisoned => {
                "Error: Control-plane RPC stream is poisoned.\nCause: An earlier timeout or framing error desynchronized the `owod.sock` stream.\nFix: Reconnect to `owod.sock` and retry.".to_owned()
            }
            Self::SecurityHalted => {
                "Error: Control-plane session halted after security error.\nCause: A prior host-security violation halted further connection attempts on this session.\nFix: Verify socket permissions and code-signing trust (`owo doctor`) and restart.".to_owned()
            }
            Self::PluginDisabled { service_id } => format!(
                "Error: Third-party plugin '{service_id}' is disabled.\nCause: Third-party plugins are blocked fail-closed until explicitly opted in.\nFix: Run `owo plugin enable {service_id}` to opt in."
            ),
            Self::ChildExited(code) => format!(
                "Error: Child command exited with status {code}.\nCause: The command executed by `owo auth exec` returned a non-zero exit code.\nFix: Inspect the child command output and retry."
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

/// Validates a third-party plugin identifier (rejecting invalid slugs, `_`, and reserved
/// `owo`/`owod`/`owo-*` IDs) before persisting opt-in policy.
pub fn validate_plugin_id(plugin_id: &str) -> Result<(), RpcError> {
    validate_third_party_service_id(plugin_id)?;
    Ok(())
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
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    }
}

/// Thin synchronous single-connection RPC client over `owod.sock` wrapping [`owo_ctl::CtlClient`].
///
/// Carries zero internal retry/reconnect state machine; lifecycle recovery lives in [`ControlSession`].
pub struct RpcClient<S> {
    client: CtlClient<S>,
    raw_fd: Option<RawFd>,
    notifications: VecDeque<String>,
    catalog_changed: bool,
    hub_draining_reconnect_ms: Option<u64>,
    last_error_pre_exec: bool,
    /// Set on stream timeout/framing errors so late responses can never desync later calls.
    poisoned: bool,
}

fn reverify_unix_stream_peer(
    stream: &UnixStream,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, CtlError> {
    verify_client_peer_with_policy(stream.as_raw_fd(), policy)
}

impl RpcClient<UnixStream> {
    /// Connects to the default resolved `owod.sock` path and completes the v2 `hello` handshake.
    pub fn connect_default() -> Result<Self, RpcError> {
        let path = resolve_socket_path()?;
        Self::connect(&path, DEFAULT_RPC_TIMEOUT)
    }

    /// Connects to `path` with default fail-closed peer authentication and completes `hello`.
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, RpcError> {
        Self::connect_with_policy(path, timeout, &PeerAuthPolicy::default())
    }

    /// Connects to `path` with an explicit [`PeerAuthPolicy`] and completes `hello`.
    pub fn connect_with_policy(
        path: &Path,
        timeout: Duration,
        policy: &PeerAuthPolicy,
    ) -> Result<Self, RpcError> {
        let (stream, peer) = connect_verified_with_policy(path, timeout, policy)?;
        let raw_fd = stream.as_raw_fd();
        let client = CtlClient::from_stream(stream, peer)
            .with_peer_reverify(policy.clone(), reverify_unix_stream_peer);
        let mut rpc = Self::from_client_with_handshake(client, &default_hello_params())?;
        rpc.raw_fd = Some(raw_fd);
        Ok(rpc)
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
            raw_fd: None,
            notifications: VecDeque::new(),
            catalog_changed: false,
            hub_draining_reconnect_ms: None,
            last_error_pre_exec: false,
            poisoned: false,
        })
    }

    /// Returns the underlying Unix socket descriptor when backed by a `UnixStream`.
    #[must_use]
    pub(crate) const fn raw_fd(&self) -> Option<RawFd> {
        self.raw_fd
    }

    /// Returns `true` if a prior framing/I/O error poisoned this stream and requires reconnect.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Returns `true` when the most recent `call_raw` failure occurred before `owod` could
    /// execute the request (already poisoned, pre-send write failure, `boot_reconciling`, or
    /// `hub is draining`), making retry safe even for non-idempotent mutations (`PROG-104`).
    #[must_use]
    pub(crate) const fn last_error_was_pre_exec(&self) -> bool {
        self.last_error_pre_exec
    }

    /// Drains notification method names observed while awaiting RPC responses.
    pub fn drain_notifications(&mut self) -> Vec<String> {
        self.notifications.drain(..).collect()
    }

    /// Returns and clears whether a tool-catalog-affecting notification was observed.
    #[must_use]
    pub(crate) fn take_catalog_changed(&mut self) -> bool {
        std::mem::replace(&mut self.catalog_changed, false)
    }

    /// Returns and clears the advertised reconnect delay (ms) if `hub.draining` was observed.
    #[must_use]
    pub(crate) fn take_hub_draining_ms(&mut self) -> Option<u64> {
        self.hub_draining_reconnect_ms.take()
    }

    fn observe_notify(&mut self, method: String, seq: Option<u64>, params: &Map<String, Value>) {
        let accepted = match (self.client.hub_epoch(), seq) {
            (Some(epoch), Some(s)) => self.client.observe_notify_seq(epoch, s),
            _ => true,
        };
        if accepted {
            if is_catalog_change_notify(&method, params) {
                self.catalog_changed = true;
            }
            if method == "hub.draining" {
                self.hub_draining_reconnect_ms = Some(parse_hub_draining_reconnect_ms(params));
            }
            if self.notifications.len() >= MAX_BUFFERED_NOTIFICATIONS {
                let _ = self.notifications.pop_front();
            }
            self.notifications.push_back(method);
        }
    }

    fn recv_envelope_or_poison(&mut self) -> Result<Envelope, RpcError> {
        self.client.recv_envelope().map_err(|err| {
            self.poisoned = true;
            RpcError::Ctl(err)
        })
    }

    fn handle_unsolicited_envelope(&mut self, env: Envelope) -> Result<(), RpcError> {
        match env {
            Envelope::Ping { ts_ms } => self.client.send_pong(ts_ms).map_err(|err| {
                self.poisoned = true;
                RpcError::Ctl(err)
            }),
            Envelope::Pong { .. } => Ok(()),
            Envelope::Notify {
                method,
                seq,
                params,
                ..
            } => {
                self.observe_notify(method, seq, &params);
                Ok(())
            }
            other => {
                self.poisoned = true;
                Err(RpcError::Protocol(format!(
                    "unexpected unsolicited envelope from owod: {other:?}"
                )))
            }
        }
    }

    /// Subscribes this connection to one or more `owod` EventBus topic patterns via
    /// `events.subscribe`.
    pub fn subscribe_events(&mut self, topics: &[&str]) -> Result<(), RpcError> {
        let params = EventSubscribeParams {
            topics: topics.iter().map(|t| (*t).to_owned()).collect(),
            hub_epoch: None,
            since_seq: None,
            extra: Map::new(),
        };
        params.validate()?;
        let map = into_json_object(serde_json::to_value(&params), "events.subscribe")?;
        let _ = self.call_raw("events.subscribe", map)?;
        Ok(())
    }

    /// Reads and handles a single unsolicited envelope when the socket is idle and readable
    /// (answering keepalive `Ping` with `Pong` and recording `Notify` frames).
    pub fn poll_incoming_envelope(&mut self) -> Result<(), RpcError> {
        if self.poisoned {
            return Err(RpcError::StreamPoisoned);
        }
        let env = self.recv_envelope_or_poison()?;
        self.handle_unsolicited_envelope(env)
    }

    /// Sends a single synchronous RPC request on this connection, answering interleaved `Ping`
    /// frames and buffering valid monotonic `Notify` methods until the matching response arrives.
    pub fn call_raw(
        &mut self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        self.last_error_pre_exec = true;
        if self.poisoned {
            return Err(RpcError::StreamPoisoned);
        }
        let req_id = match self.client.send_request(method, params) {
            Ok(id) => id,
            Err(err) => {
                self.poisoned = true;
                return Err(RpcError::Ctl(err));
            }
        };
        // Frame has been written onto the socket; subsequent I/O failures may occur post-execution.
        self.last_error_pre_exec = false;
        for _ in 0..=MAX_INTERLEAVED_FRAMES {
            let env = self.recv_envelope_or_poison()?;
            match env {
                Envelope::ResOk { id, result } if id == req_id => return Ok(result),
                Envelope::ResErr { id, error } if id == req_id => {
                    if is_boot_reconciling_error(&error) || is_hub_draining_error(&error) {
                        self.last_error_pre_exec = true;
                    }
                    return Err(RpcError::Ctl(CtlError::Remote(error)));
                }
                other => self.handle_unsolicited_envelope(other)?,
            }
        }
        self.poisoned = true;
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
        let params = into_json_object(serde_json::to_value(&req), "service.discover")?;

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
        let map = into_json_object(serde_json::to_value(params), "service.call")?;
        self.call_raw("service.call", map)
    }

    /// Queries read-only, metadata-only `auth.resolve_ref` from `owo-authd` over `owod.sock`
    /// and validates the returned `keychain_ref` ownership and `non_secret_env` bounds.
    pub fn resolve_auth_ref(
        &mut self,
        host_id: &str,
        provider: &str,
        profile: Option<&str>,
    ) -> Result<ResolvedAuthRef, RpcError> {
        if host_id == RESERVED_HOST_ALL {
            return Err(RpcError::InvalidArgument(
                "host_id 'all' is forbidden for auth.resolve_ref; specify a concrete host"
                    .to_owned(),
            ));
        }
        validate_host_id(host_id, true)?;
        let mut arguments = Map::new();
        arguments.insert("host_id".to_owned(), Value::String(host_id.to_owned()));
        arguments.insert("provider".to_owned(), Value::String(provider.to_owned()));
        if let Some(p) = profile {
            arguments.insert("profile".to_owned(), Value::String(p.to_owned()));
        }
        let call = ServiceCallParams {
            service_id: "auth".to_owned(),
            action: "resolve_ref".to_owned(),
            arguments,
            timeout_ms: None,
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        }
        .with_auto_idempotency_key("cli-auth-ref");
        let raw = self.service_call(&call)?;
        parse_resolved_auth_ref(&raw, host_id, provider, profile)
    }

    /// Queries structured records from `owo-log.db` via the frozen `owod` `log.query` primitive
    /// over `owod.sock` (zero direct SQLite access).
    pub fn log_query(
        &mut self,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        self.call_raw("log.query", params)
    }

    /// Emits a structured log record into `owo-log.db` via the frozen `owod` `log.emit` primitive
    /// over `owod.sock` (zero direct SQLite access).
    pub fn log_emit(&mut self, params: Map<String, Value>) -> Result<Map<String, Value>, RpcError> {
        self.call_raw("log.emit", params)
    }

    /// Calls `service.component.list` and validates the returned discovered component records.
    pub fn service_component_list(
        &mut self,
        include_stopped: bool,
    ) -> Result<ComponentListResult, RpcError> {
        let req = ComponentListParams { include_stopped };
        let params = into_json_object(serde_json::to_value(&req), "service.component.list")?;
        let raw_map = self.call_raw("service.component.list", params)?;
        let result: ComponentListResult = serde_json::from_value(Value::Object(raw_map))
            .map_err(|err| {
                RpcError::Protocol(format!("invalid service.component.list result: {err}"))
            })?;
        result.validate()?;
        Ok(result)
    }

    /// Calls `owod` `service.start` to launch a discovered component by `service_id`.
    pub fn service_start(&mut self, service_id: &str) -> Result<Map<String, Value>, RpcError> {
        if !is_valid_service_id(service_id) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid service_id '{service_id}' (expected lowercase letters, digits, or '-')"
            )));
        }
        let mut params = Map::new();
        params.insert("service_id".to_owned(), Value::String(service_id.to_owned()));
        self.call_raw("service.start", params)
    }

    /// Dynamically discovers `<service_id>` via `service.discover` (falling back to
    /// `service.component.list` for installed-but-never-registered components), verifies the
    /// action against advertised `AbilityManifest` commands when present, and dispatches via
    /// `service.call` so `owod` can transparently cold-start offline first-party services.
    pub fn dispatch_dynamic(
        &mut self,
        service_id: &str,
        raw_action: &str,
        arguments: Map<String, Value>,
        timeout_ms: Option<u64>,
    ) -> Result<Map<String, Value>, RpcError> {
        self.dispatch_dynamic_with_approval_token(
            service_id,
            raw_action,
            arguments,
            timeout_ms,
            None,
        )
    }

    /// Dynamically discovers `<service_id>` and dispatches `service.call` with an optional
    /// validated Pillar 5 single-use `approval_token` via the shared `control` dispatch layer.
    pub fn dispatch_dynamic_with_approval_token(
        &mut self,
        service_id: &str,
        raw_action: &str,
        arguments: Map<String, Value>,
        timeout_ms: Option<u64>,
        approval_token: Option<String>,
    ) -> Result<Map<String, Value>, RpcError> {
        self.dispatch_dynamic_with_options(
            service_id,
            raw_action,
            arguments,
            timeout_ms,
            approval_token,
            None,
        )
    }

    /// Dynamically discovers `<service_id>` and dispatches `service.call` with optional
    /// `approval_token` and `idempotency_key` (auto-generating a unique key when omitted).
    pub fn dispatch_dynamic_with_options(
        &mut self,
        service_id: &str,
        raw_action: &str,
        arguments: Map<String, Value>,
        timeout_ms: Option<u64>,
        approval_token: Option<String>,
        idempotency_key: Option<String>,
    ) -> Result<Map<String, Value>, RpcError> {
        crate::control::dispatch_dynamic_rpc_with_idempotency(
            self,
            crate::control::CallerSurface::Cli,
            service_id,
            raw_action,
            arguments,
            timeout_ms,
            approval_token,
            idempotency_key,
        )
    }

    /// Reads the full `owod` config map or a single dotted key via `config.get`.
    pub fn config_get(&mut self, key: Option<&str>) -> Result<Map<String, Value>, RpcError> {
        let mut params = Map::new();
        if let Some(k) = key {
            if !is_valid_config_key(k) {
                return Err(RpcError::InvalidArgument(format!(
                    "invalid config key '{k}'"
                )));
            }
            params.insert("key".to_owned(), Value::String(k.to_owned()));
        }
        self.call_raw("config.get", params)
    }

    /// Writes one or more config entries atomically via `owod` `config.set` (`entries` form)
    /// with an optional validated Pillar 5 `approval_token`.
    pub fn config_set(
        &mut self,
        entries: Vec<ConfigSetEntry>,
        expected_rev: Option<u64>,
        dry_run: bool,
        approval_token: Option<String>,
    ) -> Result<Map<String, Value>, RpcError> {
        if let Some(ref token) = approval_token {
            let _ = validate_cli_approval_token(token)?;
        }
        let params = ConfigSetParams {
            entries,
            client_id: self.client.client_id().map(str::to_owned),
            expected_rev,
            dry_run,
            approval_token,
            ..Default::default()
        };
        params.validate()?;
        let map = into_json_object(serde_json::to_value(&params), "config.set")?;
        self.call_raw("config.set", map)
    }

    /// Queries `owod` via `config.get` for explicitly enabled third-party plugins.
    ///
    /// Uses v2 KV `{"key": "plugins.enabled"}` first (matching `owod` `ConfigGetWireParams`
    /// without fetching all of `config_kv`), falling back once to legacy
    /// `ConfigGetParams { file: "owo.toml" }` if the peer rejects KV params with `INVALID_PARAMS`.
    pub fn get_enabled_plugins(&mut self) -> Result<BTreeSet<String>, RpcError> {
        Ok(self.get_enabled_plugins_with_rev()?.0)
    }

    /// Queries enabled third-party plugins together with the hub's current `config_rev` (when
    /// reported) so read-modify-write updates can supply optimistic `expected_rev`.
    pub fn get_enabled_plugins_with_rev(
        &mut self,
    ) -> Result<(BTreeSet<String>, Option<u64>), RpcError> {
        let mut kv_params = Map::new();
        kv_params.insert(
            "key".to_owned(),
            Value::String(PLUGINS_ENABLED_CONFIG_KEY.to_owned()),
        );
        let raw = match self.call_raw("config.get", kv_params) {
            Ok(map) => map,
            Err(RpcError::Ctl(CtlError::Remote(ref err)))
                if err.code == ErrorCode::InvalidParams =>
            {
                let legacy = ConfigGetParams {
                    file: "owo.toml".to_owned(),
                };
                legacy.validate()?;
                let legacy_map = into_json_object(serde_json::to_value(&legacy), "config.get")?;
                self.call_raw("config.get", legacy_map)?
            }
            Err(err) => return Err(err),
        };
        let rev = raw
            .get("config_rev")
            .and_then(Value::as_u64)
            .or_else(|| raw.get("generation").and_then(Value::as_u64));
        Ok((extract_enabled_plugins(&raw), rev))
    }

    /// Persists explicit opt-in (`true`) or opt-out (`false`) for a third-party plugin via
    /// optimistic `expected_rev` `config.set` over `owod.sock` (`plugins.enabled` sorted
    /// `StringArray`, zero `rusqlite`), retrying cleanly on concurrent `CONFLICT`.
    pub fn set_plugin_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<Map<String, Value>, RpcError> {
        const MAX_CAS_ATTEMPTS: usize = 3;
        validate_plugin_id(plugin_id)?;
        for attempt in 0..MAX_CAS_ATTEMPTS {
            let (mut current, observed_rev) = self.get_enabled_plugins_with_rev()?;
            if enabled {
                current.insert(plugin_id.to_owned());
            } else {
                current.remove(plugin_id);
            }
            let values: Vec<Value> = current.into_iter().map(Value::String).collect();
            match self.config_set(
                vec![ConfigSetEntry {
                    key: PLUGINS_ENABLED_CONFIG_KEY.to_owned(),
                    value: Value::Array(values),
                    extra: Map::new(),
                }],
                observed_rev,
                false,
                None,
            ) {
                Ok(res) => return Ok(res),
                Err(RpcError::Ctl(CtlError::Remote(ref err)))
                    if err.code == ErrorCode::Conflict
                        && observed_rev.is_some()
                        && attempt + 1 < MAX_CAS_ATTEMPTS =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(RpcError::Protocol(
            "exhausted optimistic expected_rev retries updating plugins.enabled".to_owned(),
        ))
    }
}

fn parse_resolved_auth_ref(
    map: &Map<String, Value>,
    expected_host_id: &str,
    expected_provider: &str,
    expected_profile: Option<&str>,
) -> Result<ResolvedAuthRef, RpcError> {
    ResolvedAuthRef::parse_map(map, expected_host_id, expected_provider, expected_profile)
        .map_err(|err| RpcError::Protocol(err.reason))
}

/// Parses the metadata-only `keychain_ref` URI after canonical AuthRef validation.
pub(crate) fn parsed_auth_keychain_ref(
    resolved: &ResolvedAuthRef,
) -> Result<Option<owo_ctl::keychain::KeychainRef>, RpcError> {
    match resolved.keychain_ref.as_deref() {
        None => Ok(None),
        Some(uri) => Ok(Some(owo_ctl::keychain::KeychainRef::parse_uri(uri)?)),
    }
}

/// Converts a `serde_json::to_value` result into a JSON object map without requiring direct `serde`.
pub(crate) fn into_json_object(
    res: Result<Value, serde_json::Error>,
    label: &str,
) -> Result<Map<String, Value>, RpcError> {
    let json_val = res.map_err(|err| RpcError::Protocol(format!("serialize {label}: {err}")))?;
    match json_val {
        Value::Object(map) => Ok(map),
        _ => Err(RpcError::Protocol(format!(
            "{label} params did not serialize to a JSON object"
        ))),
    }
}

/// Parsed arguments and optional validated `--approval-token` / `--idempotency-key` for
/// `owo <service> <action>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedServiceCall {
    pub arguments: Map<String, Value>,
    pub approval_token: Option<String>,
    pub idempotency_key: Option<String>,
}

/// Validates a CLI `--idempotency-key` fail-closed.
pub(crate) fn validate_cli_idempotency_key(raw: &str) -> Result<String, RpcError> {
    validate_idempotency_key(raw).map_err(|err| RpcError::InvalidArgument(err.to_string()))?;
    Ok(raw.to_owned())
}

pub(crate) fn try_consume_idempotency_key(
    args: &[String],
    idx: &mut usize,
    slot: &mut Option<String>,
) -> Result<bool, RpcError> {
    let Some(arg) = args.get(*idx) else {
        return Ok(false);
    };
    let raw_key = if arg == "--idempotency-key" {
        let Some(val) = args.get(*idx + 1) else {
            return Err(RpcError::InvalidArgument(
                "--idempotency-key requires a non-empty printable ASCII key (1..=128 bytes)"
                    .to_owned(),
            ));
        };
        *idx += 2;
        val.as_str()
    } else if let Some(val) = arg.strip_prefix("--idempotency-key=") {
        *idx += 1;
        val
    } else {
        return Ok(false);
    };
    if slot.is_some() {
        return Err(RpcError::InvalidArgument(
            "--idempotency-key may only be specified once".to_owned(),
        ));
    }
    *slot = Some(validate_cli_idempotency_key(raw_key)?);
    Ok(true)
}

/// Validates a Pillar 5 approval token fail-closed without echoing untrusted input bytes.
pub(crate) fn validate_cli_approval_token(raw: &str) -> Result<String, RpcError> {
    if !is_valid_approval_id(raw) {
        return Err(RpcError::InvalidArgument(
            "invalid --approval-token: expected apr_<16..64 lowercase hex>".to_owned(),
        ));
    }
    Ok(raw.to_owned())
}

pub(crate) fn try_consume_approval_token(
    args: &[String],
    idx: &mut usize,
    slot: &mut Option<String>,
) -> Result<bool, RpcError> {
    let Some(arg) = args.get(*idx) else {
        return Ok(false);
    };
    let raw_token = if arg == "--approval-token" {
        let Some(val) = args.get(*idx + 1) else {
            return Err(RpcError::InvalidArgument(
                "--approval-token requires an apr_<16..64 lowercase hex> value".to_owned(),
            ));
        };
        *idx += 2;
        val.as_str()
    } else if let Some(val) = arg.strip_prefix("--approval-token=") {
        *idx += 1;
        val
    } else {
        return Ok(false);
    };
    if slot.is_some() {
        return Err(RpcError::InvalidArgument(
            "--approval-token may only be specified once".to_owned(),
        ));
    }
    *slot = Some(validate_cli_approval_token(raw_token)?);
    Ok(true)
}

/// Parses CLI options for `owo <service> <action>`, extracting and validating optional
/// `--approval-token <apr_id>` inline without perturbing flag adjacency or leaking into `arguments`.
pub fn parse_service_call_options(
    service: &str,
    action: &str,
    args: &[String],
) -> Result<ParsedServiceCall, RpcError> {
    parse_service_call_inner(service, action, args, true)
}

/// Parses CLI arguments for `owo <service> <action>`, mapping leading positional
/// `<provider> <profile>` arguments for `owo auth switch` while delegating trailing flags,
/// `key=value`, `--json`, and all other dynamic service calls to [`parse_cli_arguments`].
pub fn parse_service_call_arguments(
    service: &str,
    action: &str,
    args: &[String],
) -> Result<Map<String, Value>, RpcError> {
    Ok(parse_service_call_inner(service, action, args, false)?.arguments)
}

fn parse_service_call_inner(
    service: &str,
    action: &str,
    args: &[String],
    extract_control_flags: bool,
) -> Result<ParsedServiceCall, RpcError> {
    let mut approval_token: Option<String> = None;
    let mut idempotency_key: Option<String> = None;
    if service == "auth" && action == "switch" {
        let mut positional = Vec::new();
        let mut idx = 0usize;
        while idx < args.len() {
            if extract_control_flags
                && (try_consume_approval_token(args, &mut idx, &mut approval_token)?
                    || try_consume_idempotency_key(args, &mut idx, &mut idempotency_key)?)
            {
                continue;
            }
            let arg = &args[idx];
            if positional.len() >= 2 || arg.starts_with("--") || arg.contains('=') {
                break;
            }
            positional.push(arg.as_str());
            idx += 1;
        }
        let mut out = parse_cli_arguments_inner(
            &args[idx..],
            extract_control_flags,
            &mut approval_token,
            &mut idempotency_key,
        )?;
        if let Some(&provider) = positional.first() {
            if out.contains_key("provider") {
                return Err(RpcError::InvalidArgument(
                    "provider specified both positionally and via flag/JSON".to_owned(),
                ));
            }
            out.insert("provider".to_owned(), Value::String(provider.to_owned()));
        }
        if let Some(&profile) = positional.get(1) {
            if out.contains_key("profile") {
                return Err(RpcError::InvalidArgument(
                    "profile specified both positionally and via flag/JSON".to_owned(),
                ));
            }
            out.insert("profile".to_owned(), Value::String(profile.to_owned()));
        }
        return Ok(ParsedServiceCall {
            arguments: out,
            approval_token,
            idempotency_key,
        });
    }
    let arguments = parse_cli_arguments_inner(
        args,
        extract_control_flags,
        &mut approval_token,
        &mut idempotency_key,
    )?;
    Ok(ParsedServiceCall {
        arguments,
        approval_token,
        idempotency_key,
    })
}

/// Parses CLI arguments into a JSON object map for `owo <svc> <cmd>`.
///
/// Supports `--json '{"k":"v"}'`, `--key value`, `--key=value`, `key=value`, and boolean `--flag`.
pub fn parse_cli_arguments(args: &[String]) -> Result<Map<String, Value>, RpcError> {
    let mut unused_token = None;
    let mut unused_idem = None;
    parse_cli_arguments_inner(args, false, &mut unused_token, &mut unused_idem)
}

fn parse_cli_arguments_inner(
    args: &[String],
    extract_control_flags: bool,
    approval_token: &mut Option<String>,
    idempotency_key: &mut Option<String>,
) -> Result<Map<String, Value>, RpcError> {
    let mut out = Map::new();
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        if extract_control_flags
            && (try_consume_approval_token(args, &mut idx, approval_token)?
                || try_consume_idempotency_key(args, &mut idx, idempotency_key)?)
        {
            continue;
        }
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

pub(crate) fn parse_scalar_or_json(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

/// Maximum characters retained from a sanitized cold-start `stderr_tail` in 3-part errors.
const MAX_STDERR_TAIL_DISPLAY_CHARS: usize = 256;

/// Maximum length accepted for a sanitized `owod` `recovery_cmd` hint.
const MAX_RECOVERY_CMD_CHARS: usize = 96;

pub(crate) fn is_valid_dynamic_action(normalized: &str) -> bool {
    !normalized.is_empty()
        && normalized.len() <= 64
        && normalized.as_bytes()[0].is_ascii_lowercase()
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Maximum characters retained from a sanitized remote error message in 3-part errors.
const MAX_REMOTE_MESSAGE_DISPLAY_CHARS: usize = 1_024;

fn sanitize_single_line_remote_message(raw: &str) -> String {
    let spaced: String = raw
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        })
        .collect();
    let cleaned = crate::mcp::sanitize_mcp_string(&spaced, MAX_REMOTE_MESSAGE_DISPLAY_CHARS);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "remote error".to_owned()
    } else {
        collapsed
    }
}

fn sanitize_single_line_stderr_tail(raw: &str) -> Option<String> {
    let spaced: String = raw
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        })
        .collect();
    let cleaned = crate::mcp::sanitize_mcp_string(&spaced, MAX_STDERR_TAIL_DISPLAY_CHARS);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn trusted_cold_start_recovery_cmd(remote: &owo_ctl::ErrorObject) -> Option<String> {
    if !matches!(remote.code, ErrorCode::Unavailable | ErrorCode::Timeout) {
        return None;
    }
    let data = remote.data.as_ref()?;
    let reason = data.get("reason").and_then(Value::as_str)?;
    if !matches!(
        reason,
        "cold_start_failed" | "cold_start_timeout" | "cold_start_unsupported" | "offline"
    ) {
        return None;
    }
    let cmd = data.get("recovery_cmd").and_then(Value::as_str)?.trim();
    if cmd.is_empty() || cmd.len() > MAX_RECOVERY_CMD_CHARS || !cmd.starts_with("owo ") {
        return None;
    }
    if !cmd
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(cmd.to_owned())
}

pub(crate) fn resolve_dynamic_action(
    service_id: &str,
    raw_action: &str,
    normalized: &str,
    product: &owo_ctl::ProductAbilitiesRecord,
) -> Result<String, RpcError> {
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

    if let Some(action) = resolved_action {
        return Ok(action);
    }
    if !product.online && available.is_empty() {
        return Ok(normalized.to_owned());
    }

    available.sort();
    Err(RpcError::CommandNotFound {
        service_id: service_id.to_owned(),
        action: raw_action.to_owned(),
        available,
    })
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

    if let Some(val) = raw.get("value") {
        collect_enabled_plugin_list(val, &mut enabled);
    }
    for container_key in ["entries", "config"] {
        if let Some(container) = raw.get(container_key) {
            collect_enabled_from_container(container, &mut enabled);
        }
    }
    collect_enabled_from_map(raw, &mut enabled);

    enabled
}

fn collect_enabled_from_container(val: &Value, out: &mut BTreeSet<String>) {
    match val {
        Value::Object(map) => collect_enabled_from_map(map, out),
        Value::Array(items) => {
            for item in items {
                if let (Some(key), Some(entry_val)) =
                    (item.get("key").and_then(Value::as_str), item.get("value"))
                {
                    collect_enabled_entry(key, entry_val, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_enabled_from_map(map: &Map<String, Value>, out: &mut BTreeSet<String>) {
    for (key, val) in map {
        collect_enabled_entry(key, val, out);
    }
}

fn collect_enabled_entry(key: &str, val: &Value, out: &mut BTreeSet<String>) {
    if key == PLUGINS_ENABLED_CONFIG_KEY {
        collect_enabled_plugin_list(val, out);
        return;
    }
    if key == "plugins" {
        if let Some(plugins_obj) = val.as_object() {
            if let Some(list_val) = plugins_obj.get("enabled") {
                collect_enabled_plugin_list(list_val, out);
            }
            for (plugin_id, plugin_cfg) in plugins_obj {
                if plugin_cfg.get("enabled") == Some(&Value::Bool(true))
                    && validate_third_party_service_id(plugin_id).is_ok()
                {
                    out.insert(plugin_id.clone());
                }
            }
        }
        return;
    }
    if val == &Value::Bool(true) {
        if let Some(plugin_id) = key
            .strip_prefix(LEGACY_PLUGIN_KEY_PREFIX)
            .and_then(|rest| rest.strip_suffix(LEGACY_PLUGIN_KEY_SUFFIX))
        {
            if validate_third_party_service_id(plugin_id).is_ok() {
                out.insert(plugin_id.to_owned());
            }
        }
    }
}

fn collect_enabled_plugin_list(val: &Value, out: &mut BTreeSet<String>) {
    if let Some(items) = val.as_array() {
        for item in items {
            if let Some(plugin_id) = item.as_str() {
                if validate_third_party_service_id(plugin_id).is_ok() {
                    out.insert(plugin_id.to_owned());
                }
            }
        }
    }
}

fn is_boot_reconciling_error(err: &owo_ctl::ErrorObject) -> bool {
    if err.code != ErrorCode::Unavailable {
        return false;
    }
    if err
        .data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        == Some("boot_reconciling")
    {
        return true;
    }
    err.message.contains("boot_reconciling")
}

fn boot_reconciling_retry_delay(err: &owo_ctl::ErrorObject) -> Duration {
    const DEFAULT_MS: u64 = 250;
    const MIN_MS: u64 = 50;
    const MAX_MS: u64 = 2_000;
    let ms = err
        .data
        .as_ref()
        .and_then(|d| d.get("retry_after_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MS)
        .clamp(MIN_MS, MAX_MS);
    Duration::from_millis(ms)
}

fn is_hub_draining_error(err: &owo_ctl::ErrorObject) -> bool {
    if err.code != ErrorCode::Unavailable {
        return false;
    }
    if err
        .data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        == Some("draining")
    {
        return true;
    }
    err.message.contains("hub is draining")
}

/// Returns `true` when an incoming `owod` notification can change the MCP tool catalog
/// (`registry.changed`, EventBus `event.emit` on `registry.changed` or `plugins.enabled`
/// `config.changed`, or `event.lagged`).
fn is_catalog_change_notify(method: &str, params: &Map<String, Value>) -> bool {
    match method {
        "registry.changed" | "event.lagged" => true,
        "event.emit" => match params.get("topic").and_then(Value::as_str) {
            Some("registry.changed") => true,
            Some("config.changed") => params
                .get("payload")
                .and_then(|p| p.get("changed_keys"))
                .and_then(Value::as_array)
                .is_some_and(|keys| {
                    keys.iter()
                        .any(|k| k.as_str() == Some(PLUGINS_ENABLED_CONFIG_KEY))
                }),
            _ => false,
        },
        _ => false,
    }
}

/// Returns `true` when `err` is a host-security violation that MUST fail closed with zero retries.
pub(crate) const fn is_security_rpc_error(err: &RpcError) -> bool {
    matches!(err, RpcError::Ctl(ctl) if is_security_error(ctl))
}

/// Returns `true` when `err` represents a timeout where a remote mutation may already have run.
pub(crate) fn is_timeout_rpc_error(err: &RpcError) -> bool {
    match err {
        RpcError::Ctl(CtlError::Timeout(_)) => true,
        RpcError::Ctl(CtlError::Io { source, .. }) => {
            matches!(source.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
        }
        RpcError::Ctl(CtlError::Remote(remote)) => remote.code == ErrorCode::Timeout,
        _ => false,
    }
}

/// Returns the bounded backoff delay when `err` is a retryable `boot_reconciling` rejection.
pub(crate) fn boot_reconciling_rpc_delay(err: &RpcError) -> Option<Duration> {
    match err {
        RpcError::Ctl(CtlError::Remote(remote)) if is_boot_reconciling_error(remote) => {
            Some(boot_reconciling_retry_delay(remote))
        }
        _ => None,
    }
}

/// Returns `true` when `err` is an `owod` graceful-handoff drain rejection (`Unavailable`).
pub(crate) fn is_hub_draining_rpc_error(err: &RpcError) -> bool {
    matches!(err, RpcError::Ctl(CtlError::Remote(remote)) if is_hub_draining_error(remote))
}

/// Returns the bounded reconnect delay when `err` is a `hub.draining` rejection carrying
/// `data.reconnect_ms` (or the default drain backoff if omitted).
pub(crate) fn hub_draining_rpc_delay(err: &RpcError) -> Option<Duration> {
    match err {
        RpcError::Ctl(CtlError::Remote(remote)) if is_hub_draining_error(remote) => {
            let empty = Map::new();
            let data = remote.data.as_ref().unwrap_or(&empty);
            Some(Duration::from_millis(parse_hub_draining_reconnect_ms(data)))
        }
        _ => None,
    }
}

/// Returns `true` when a connection/handshake error is transient and eligible for bounded retry.
pub(crate) fn is_retryable_connect_error(err: &RpcError) -> bool {
    if is_security_rpc_error(err) {
        return false;
    }
    if boot_reconciling_rpc_delay(err).is_some() || is_hub_draining_rpc_error(err) {
        return true;
    }
    matches!(
        err,
        RpcError::Ctl(CtlError::Io { source, .. })
            if !matches!(source.kind(), ErrorKind::PermissionDenied)
    )
}

/// Returns `true` when an RPC call failure indicates a dead/restarting hub or poisoned stream
/// eligible for transparent reconnect + retry (never retrying security errors or timeouts).
pub(crate) fn is_retryable_call_error(err: &RpcError) -> bool {
    if is_security_rpc_error(err) || is_timeout_rpc_error(err) {
        return false;
    }
    if boot_reconciling_rpc_delay(err).is_some() || is_hub_draining_rpc_error(err) {
        return true;
    }
    match err {
        RpcError::Ctl(CtlError::Io { source, .. }) => matches!(
            source.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionRefused
                | ErrorKind::NotConnected
                | ErrorKind::NotFound
        ),
        RpcError::StreamPoisoned => true,
        _ => false,
    }
}

/// Bounded per-attempt reconnect backoff schedule (milliseconds) shared by CLI and MCP sessions.
pub(crate) const DEFAULT_RECONNECT_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 500];

/// Initial fallback retry delay (milliseconds) when a retry schedule entry is absent.
pub(crate) const IDLE_RECONNECT_INITIAL_MS: u64 = 50;

/// Retry discipline governing [`ControlSession::execute`] (`PROG-104`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPolicy {
    /// Read-only or idempotent operation: safe to retry on post-send transport disconnects.
    Idempotent,
    /// Potentially mutating operation: only retry pre-execution failures (`boot_reconciling`,
    /// `hub.draining` rejection, pre-send write errors); never replay post-send timeouts/EOFs.
    AtMostOnce,
}

type ConnectFn<S> = Box<dyn FnMut() -> Result<RpcClient<S>, RpcError>>;
type SleepFn = Box<dyn FnMut(Duration)>;

fn default_retry_delays() -> Vec<Duration> {
    DEFAULT_RECONNECT_BACKOFF_MS
        .iter()
        .copied()
        .map(Duration::from_millis)
        .collect()
}

/// Unified, lazy, auto-reconnecting `owod.sock` control session shared by `owo` CLI and `owo mcp`.
///
/// Owns the single client-side retry/recovery state machine:
/// - Lazy connect and bounded reconnect backoff (`boot_reconciling`, `hub.draining` with
///   advertised `reconnect_ms`, and transient connect/disconnect I/O).
/// - Fail-closed `SecurityHalted` termination on host-security errors (zero retries and refuses
///   further reconnect attempts on the halted session).
/// - Poisoned-stream discard on timeout/framing errors without duplicating `AtMostOnce` mutations.
/// - Optional `events.subscribe` and catalog-change notification tracking for long-lived callers.
pub struct ControlSession<S = UnixStream> {
    rpc: Option<RpcClient<S>>,
    connector: Option<ConnectFn<S>>,
    subscribe_topics: Vec<&'static str>,
    ever_connected: bool,
    saw_offline_failure: bool,
    pending_catalog_changed: bool,
    pending_hub_draining_ms: Option<u64>,
    security_halted: bool,
    retry_delays: Vec<Duration>,
    sleep_fn: SleepFn,
}

impl ControlSession<UnixStream> {
    /// Creates a lazy, auto-reconnecting session targeting the default resolved `owod.sock`.
    #[must_use]
    pub fn connect_default() -> Self {
        Self::with_connector(RpcClient::connect_default)
    }

    /// Creates a lazy, auto-reconnecting session targeting `path` with an explicit
    /// [`PeerAuthPolicy`].
    #[must_use]
    pub fn connect_with_policy(
        path: PathBuf,
        timeout: Duration,
        policy: PeerAuthPolicy,
    ) -> Self {
        Self::with_connector(move || RpcClient::connect_with_policy(&path, timeout, &policy))
    }
}

impl<S: Read + Write> ControlSession<S> {
    /// Wraps an already-connected single-connection [`RpcClient`] with no reconnect connector.
    ///
    /// Retains a 1-retry budget strictly for same-connection `boot_reconciling` responses.
    #[must_use]
    pub fn from_client(rpc: RpcClient<S>) -> Self {
        Self {
            rpc: Some(rpc),
            connector: None,
            subscribe_topics: Vec::new(),
            ever_connected: true,
            saw_offline_failure: false,
            pending_catalog_changed: false,
            pending_hub_draining_ms: None,
            security_halted: false,
            retry_delays: vec![Duration::from_millis(250)],
            sleep_fn: Box::new(std::thread::sleep),
        }
    }

    /// Creates a lazy, auto-reconnecting session backed by an injectable connector closure.
    #[must_use]
    pub fn with_connector<F>(connector: F) -> Self
    where
        F: FnMut() -> Result<RpcClient<S>, RpcError> + 'static,
    {
        Self {
            rpc: None,
            connector: Some(Box::new(connector)),
            subscribe_topics: Vec::new(),
            ever_connected: false,
            saw_offline_failure: false,
            pending_catalog_changed: false,
            pending_hub_draining_ms: None,
            security_halted: false,
            retry_delays: default_retry_delays(),
            sleep_fn: Box::new(std::thread::sleep),
        }
    }

    /// Configures EventBus topics subscribed best-effort on every new connection.
    #[must_use]
    pub fn with_event_topics(mut self, topics: &[&'static str]) -> Self {
        self.subscribe_topics = topics.to_vec();
        self
    }

    /// Overrides the bounded retry backoff schedule and sleep hook (for deterministic tests).
    #[must_use]
    pub fn with_retry_schedule<F>(mut self, delays: Vec<Duration>, sleep_fn: F) -> Self
    where
        F: FnMut(Duration) + 'static,
    {
        self.retry_delays = delays;
        self.sleep_fn = Box::new(sleep_fn);
        self
    }

    /// Returns `true` when an active `owod.sock` connection is currently held.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.rpc.is_some()
    }

    /// Returns `true` when a host-security violation permanently halted reconnects on this session.
    #[must_use]
    pub const fn is_security_halted(&self) -> bool {
        self.security_halted
    }

    /// Returns `true` when this session has a connector capable of dialing/reconnecting.
    #[must_use]
    pub const fn has_connector(&self) -> bool {
        self.connector.is_some()
    }

    /// Returns the active Unix socket descriptor when backed by a connected `UnixStream`.
    #[must_use]
    pub(crate) fn raw_fd(&self) -> Option<RawFd> {
        self.rpc.as_ref().and_then(RpcClient::raw_fd)
    }

    /// Returns and clears whether a catalog-affecting notification or reconnect occurred.
    #[must_use]
    pub(crate) fn take_catalog_changed(&mut self) -> bool {
        self.sync_client_flags();
        std::mem::replace(&mut self.pending_catalog_changed, false)
    }

    /// Returns and clears any pending `hub.draining` reconnect delay (ms).
    #[must_use]
    pub(crate) fn take_hub_draining_ms(&mut self) -> Option<u64> {
        self.sync_client_flags();
        self.pending_hub_draining_ms.take()
    }

    fn sync_client_flags(&mut self) {
        let Some(rpc) = self.rpc.as_mut() else {
            return;
        };
        if rpc.take_catalog_changed() {
            self.pending_catalog_changed = true;
        }
        if let Some(drain_ms) = rpc.take_hub_draining_ms() {
            self.pending_hub_draining_ms = Some(drain_ms);
        }
        let _ = rpc.drain_notifications();
    }

    fn connect_once(&mut self) -> Result<(), RpcError> {
        if self.security_halted {
            return Err(RpcError::SecurityHalted);
        }
        let Some(connector) = self.connector.as_mut() else {
            return Err(RpcError::Protocol(
                "control session has no active owod connection or reconnect connector".to_owned(),
            ));
        };
        let mut client = match connector() {
            Ok(client) => client,
            Err(err) => {
                if is_security_rpc_error(&err) {
                    self.security_halted = true;
                }
                return Err(err);
            }
        };

        if !self.subscribe_topics.is_empty() {
            match client.subscribe_events(&self.subscribe_topics) {
                Ok(()) => {}
                Err(RpcError::Ctl(CtlError::Remote(ref err)))
                    if matches!(err.code, ErrorCode::MethodNotFound | ErrorCode::InvalidParams) => {
                }
                Err(err) => {
                    if let Some(drain_ms) = client.take_hub_draining_ms() {
                        self.pending_hub_draining_ms = Some(drain_ms);
                    }
                    if is_security_rpc_error(&err) {
                        self.security_halted = true;
                    }
                    return Err(err);
                }
            }
        }

        if client.take_catalog_changed() || self.ever_connected || self.saw_offline_failure {
            self.pending_catalog_changed = true;
        }
        if let Some(drain_ms) = client.take_hub_draining_ms() {
            self.pending_hub_draining_ms = Some(drain_ms);
        }
        let _ = client.drain_notifications();
        self.ever_connected = true;
        self.saw_offline_failure = false;
        self.rpc = Some(client);
        Ok(())
    }

    /// Reads one unsolicited envelope when the socket is idle and readable.
    ///
    /// Returns `Ok(Some(delay_ms))` when `hub.draining` dropped a reconnectable connection,
    /// `Ok(None)` when the connection remains healthy, or `Err(err)` on transport/protocol error
    /// (having already dropped the connection if a connector is configured).
    pub(crate) fn poll_incoming(&mut self) -> Result<Option<u64>, RpcError> {
        let poll_outcome = match self.rpc.as_mut() {
            Some(rpc) => rpc.poll_incoming_envelope(),
            None => return Ok(None),
        };
        self.sync_client_flags();
        let draining_ms = self.pending_hub_draining_ms.take();
        if let Err(err) = poll_outcome {
            if is_security_rpc_error(&err) {
                self.security_halted = true;
            }
            if self.connector.is_some() {
                self.rpc = None;
            }
            return Err(err);
        }
        if let Some(delay_ms) = draining_ms {
            if self.connector.is_some() {
                self.rpc = None;
            }
            return Ok(Some(delay_ms));
        }
        Ok(None)
    }

    /// Performs a single non-blocking idle reconnect attempt for multiplexed loops.
    ///
    /// Returns `Ok(Some(drain_ms))` if the hub immediately signaled `hub.draining` during setup
    /// (dropping the socket so the caller reschedules after `drain_ms`), or `Ok(None)` when ready.
    pub(crate) fn try_connect_idle(&mut self) -> Result<Option<u64>, RpcError> {
        self.connect_once()?;
        if let Some(drain_ms) = self.pending_hub_draining_ms.take() {
            self.rpc = None;
            return Ok(Some(drain_ms));
        }
        Ok(None)
    }

    /// Executes `op` against `owod` with unified lazy connect, `hub.draining` / `boot_reconciling`
    /// recovery, `SecurityHalted` fail-closed termination, poisoned-stream cleanup, and
    /// `RetryPolicy::Idempotent` vs `RetryPolicy::AtMostOnce` (`pre_exec`) retry discipline.
    pub fn execute<T, F>(&mut self, policy: RetryPolicy, mut op: F) -> Result<T, RpcError>
    where
        F: FnMut(&mut RpcClient<S>) -> Result<T, RpcError>,
    {
        if self.security_halted {
            return Err(RpcError::SecurityHalted);
        }
        let max_attempts = 1usize.saturating_add(self.retry_delays.len());

        for attempt in 0..max_attempts {
            if self.connector.is_some()
                && (self.pending_hub_draining_ms.is_some()
                    || self.rpc.as_ref().is_some_and(RpcClient::is_poisoned))
            {
                if let Some(wait_ms) = self.pending_hub_draining_ms.take() {
                    (self.sleep_fn)(Duration::from_millis(wait_ms));
                }
                self.rpc = None;
            }

            if self.rpc.is_none() {
                if self.connector.is_none() {
                    return Err(RpcError::Protocol(
                        "control session has no active owod connection or reconnect connector"
                            .to_owned(),
                    ));
                }
                if let Err(err) = self.connect_once() {
                    if is_security_rpc_error(&err) {
                        return Err(err);
                    }
                    let can_retry =
                        is_retryable_connect_error(&err) && attempt + 1 < max_attempts;
                    if !can_retry {
                        self.saw_offline_failure = true;
                        return Err(err);
                    }
                    let wait = boot_reconciling_rpc_delay(&err)
                        .or_else(|| {
                            self.pending_hub_draining_ms
                                .take()
                                .map(Duration::from_millis)
                        })
                        .or_else(|| hub_draining_rpc_delay(&err))
                        .unwrap_or_else(|| {
                            self.retry_delays
                                .get(attempt)
                                .copied()
                                .unwrap_or(Duration::from_millis(IDLE_RECONNECT_INITIAL_MS))
                        });
                    (self.sleep_fn)(wait);
                    continue;
                }
            }

            let Some(rpc) = self.rpc.as_mut() else {
                return Err(RpcError::Protocol(
                    "control session has no active owod connection".to_owned(),
                ));
            };
            let outcome = op(rpc);
            let pre_exec = rpc.last_error_was_pre_exec();
            let poisoned = rpc.is_poisoned();
            self.sync_client_flags();
            let draining = self.pending_hub_draining_ms.is_some();

            match outcome {
                Ok(val) => {
                    if self.connector.is_some() && (draining || poisoned) {
                        self.rpc = None;
                    }
                    return Ok(val);
                }
                Err(err) => {
                    if is_security_rpc_error(&err) {
                        self.security_halted = true;
                        if self.connector.is_some() {
                            self.rpc = None;
                        }
                        return Err(err);
                    }
                    // Never replay a timed-out call (`PROG-104`), but drop the poisoned
                    // stream so subsequent calls recover cleanly instead of staying wedged.
                    if is_timeout_rpc_error(&err) {
                        if self.connector.is_some() {
                            self.rpc = None;
                        }
                        return Err(err);
                    }
                    let boot_delay = boot_reconciling_rpc_delay(&err);
                    let same_conn_boot_retry = boot_delay.is_some() && !poisoned && !draining;
                    if self.connector.is_none() && !same_conn_boot_retry {
                        return Err(err);
                    }
                    let policy_allows =
                        matches!(policy, RetryPolicy::Idempotent) || pre_exec;
                    let can_retry = policy_allows
                        && is_retryable_call_error(&err)
                        && attempt + 1 < max_attempts;
                    if !can_retry {
                        if self.connector.is_some()
                            && (poisoned || draining || is_hub_draining_rpc_error(&err))
                        {
                            self.rpc = None;
                        }
                        if self.rpc.is_none() && is_retryable_connect_error(&err) {
                            self.saw_offline_failure = true;
                        }
                        return Err(err);
                    }
                    let draining_delay = self
                        .pending_hub_draining_ms
                        .take()
                        .map(Duration::from_millis)
                        .or_else(|| hub_draining_rpc_delay(&err));
                    if !same_conn_boot_retry {
                        self.rpc = None;
                    }
                    let wait = boot_delay.or(draining_delay).unwrap_or_else(|| {
                        self.retry_delays
                            .get(attempt)
                            .copied()
                            .unwrap_or(Duration::from_millis(IDLE_RECONNECT_INITIAL_MS))
                    });
                    (self.sleep_fn)(wait);
                }
            }
        }
        Err(RpcError::Protocol(
            "exhausted control session reconnect retry budget".to_owned(),
        ))
    }

    /// Executes a mutating `service.call` with caller-generated (or preserved) `idempotency_key`
    /// and lost-reply reconciliation: on `EOF`, `hub.draining`, or timeout, reconnects and replays
    /// the EXACT SAME `idempotency_key` so the owner's `IdempotencyTable` returns the committed
    /// result with zero duplicate side effects (`Almanac` Ch 3 Operate).
    pub fn service_call_reconciled(
        &mut self,
        call: ServiceCallParams,
        key_prefix: &str,
    ) -> Result<Map<String, Value>, RpcError> {
        let keyed = call.with_auto_idempotency_key(key_prefix);
        keyed.validate()?;
        if self.security_halted {
            return Err(RpcError::SecurityHalted);
        }
        let max_attempts = 1usize.saturating_add(self.retry_delays.len());
        for attempt in 0..max_attempts {
            if self.connector.is_some()
                && (self.pending_hub_draining_ms.is_some()
                    || self.rpc.as_ref().is_some_and(RpcClient::is_poisoned))
            {
                if let Some(wait_ms) = self.pending_hub_draining_ms.take() {
                    (self.sleep_fn)(Duration::from_millis(wait_ms));
                }
                self.rpc = None;
            }

            if self.rpc.is_none() {
                if self.connector.is_none() {
                    return Err(RpcError::Protocol(
                        "control session has no active owod connection or reconnect connector"
                            .to_owned(),
                    ));
                }
                if let Err(err) = self.connect_once() {
                    if is_security_rpc_error(&err) || attempt + 1 >= max_attempts {
                        return Err(err);
                    }
                    let wait = self
                        .retry_delays
                        .get(attempt)
                        .copied()
                        .unwrap_or(Duration::from_millis(IDLE_RECONNECT_INITIAL_MS));
                    (self.sleep_fn)(wait);
                    continue;
                }
            }

            let Some(rpc) = self.rpc.as_mut() else {
                return Err(RpcError::Protocol(
                    "control session has no active owod connection".to_owned(),
                ));
            };
            let outcome = rpc.service_call(&keyed);
            let poisoned = rpc.is_poisoned();
            self.sync_client_flags();
            let draining = self.pending_hub_draining_ms.is_some();

            match outcome {
                Ok(val) => {
                    if self.connector.is_some() && (draining || poisoned) {
                        self.rpc = None;
                    }
                    return Ok(val);
                }
                Err(err) => {
                    if is_security_rpc_error(&err) {
                        self.security_halted = true;
                        if self.connector.is_some() {
                            self.rpc = None;
                        }
                        return Err(err);
                    }
                    let lost_reply = is_timeout_rpc_error(&err)
                        || is_retryable_call_error(&err)
                        || draining
                        || poisoned;
                    let can_reconcile =
                        self.connector.is_some() && lost_reply && attempt + 1 < max_attempts;
                    if !can_reconcile {
                        if self.connector.is_some() && (poisoned || draining) {
                            self.rpc = None;
                        }
                        return Err(err);
                    }
                    let draining_delay = self
                        .pending_hub_draining_ms
                        .take()
                        .map(Duration::from_millis)
                        .or_else(|| hub_draining_rpc_delay(&err));
                    self.rpc = None;
                    let wait = draining_delay
                        .or_else(|| boot_reconciling_rpc_delay(&err))
                        .unwrap_or_else(|| {
                            self.retry_delays
                                .get(attempt)
                                .copied()
                                .unwrap_or(Duration::from_millis(IDLE_RECONNECT_INITIAL_MS))
                        });
                    (self.sleep_fn)(wait);
                }
            }
        }
        Err(RpcError::Protocol(
            "exhausted reconciled service.call retry budget".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use owo_ctl::{
        AbilityManifest, CommandSpec, ErrorCode, ErrorObject, ErrorReason, ProductAbilitiesRecord,
        RiskTier,
    };

    use super::*;

    fn test_product(
        service_id: &str,
        online: bool,
        commands: &[&str],
    ) -> ProductAbilitiesRecord {
        let specs = commands
            .iter()
            .map(|act| CommandSpec {
                name: format!("{service_id}.{act}"),
                description: format!("Run {act}"),
                input_schema: Map::new(),
                output_schema: Map::new(),
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: None,
                reversibility: None,
                extra: Map::new(),
            })
            .collect();
        ProductAbilitiesRecord {
            service_id: service_id.to_owned(),
            version: "2.0.0".to_owned(),
            online,
            pid: online.then_some(1234),
            protocol_version: Some("2.0.0".to_owned()),
            negotiated_protocol_version: Some("2.0.0".to_owned()),
            transport: None,
            protocol_compat: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: specs,
                events: Vec::new(),
                surfaces: Vec::new(),
                macro_layers: Vec::new(),
                extra: Map::new(),
            },
            kernel_trust: owo_ctl::KernelTrust::ThirdParty,
        }
    }

    #[test]
    fn resolve_dynamic_action_handles_online_and_offline_manifests() {
        let online = test_product("print", true, &["list_jobs", "status"]);
        assert_eq!(
            resolve_dynamic_action("print", "list-jobs", "list_jobs", &online).ok(),
            Some("list_jobs".to_owned())
        );
        assert!(matches!(
            resolve_dynamic_action("print", "missing", "missing", &online),
            Err(RpcError::CommandNotFound { .. })
        ));

        let online_empty = test_product("print", true, &[]);
        assert!(matches!(
            resolve_dynamic_action("print", "status", "status", &online_empty),
            Err(RpcError::CommandNotFound { .. })
        ));

        let offline = test_product("print", false, &["list_jobs", "status"]);
        assert_eq!(
            resolve_dynamic_action("print", "list-jobs", "list_jobs", &offline).ok(),
            Some("list_jobs".to_owned())
        );
        assert!(matches!(
            resolve_dynamic_action("print", "missing", "missing", &offline),
            Err(RpcError::CommandNotFound { .. })
        ));

        let offline_empty = test_product("print", false, &[]);
        assert_eq!(
            resolve_dynamic_action("print", "list-jobs", "list_jobs", &offline_empty).ok(),
            Some("list_jobs".to_owned())
        );
    }

    #[test]
    fn is_valid_dynamic_action_rejects_malformed_inputs() {
        assert!(is_valid_dynamic_action("status"));
        assert!(is_valid_dynamic_action("list_jobs_2"));
        assert!(!is_valid_dynamic_action(""));
        assert!(!is_valid_dynamic_action("   "));
        assert!(!is_valid_dynamic_action("__help"));
        assert!(!is_valid_dynamic_action("_status"));
        assert!(!is_valid_dynamic_action("ListJobs"));
        assert!(!is_valid_dynamic_action("a;b"));
        assert!(!is_valid_dynamic_action(&"a".repeat(65)));
    }

    #[test]
    fn format_three_part_surfaces_and_sanitizes_cold_start_stderr_recovery_and_timeout() {
        let mut data = Map::new();
        data.insert("reason".into(), Value::String("cold_start_failed".into()));
        data.insert(
            "stderr_tail".into(),
            Value::String("\u{1b}[31mpermission\n\tdenied\u{202E}\u{1b}[0m".into()),
        );
        data.insert(
            "recovery_cmd".into(),
            Value::String("owo component restart print".into()),
        );
        let err = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(ErrorCode::Unavailable, "cold-start failed").with_data(data),
        ));
        let rendered = err.format_three_part();
        assert_eq!(rendered.lines().count(), 3);
        assert!(rendered.contains("Cause: UNAVAILABLE: cold-start failed (stderr: permission denied)"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202E}'));
        assert!(rendered.contains("Fix: Run `owo component restart print`"));

        // Non-cold-start remote error MUST NOT surface untrusted recovery_cmd.
        let mut bad_scope = Map::new();
        bad_scope.insert("reason".into(), Value::String("cold_start_failed".into()));
        bad_scope.insert(
            "recovery_cmd".into(),
            Value::String("owo component restart print".into()),
        );
        let bad_scope_err = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(ErrorCode::InvalidParams, "bad args").with_data(bad_scope),
        ));
        assert!(!bad_scope_err.format_three_part().contains("owo component restart"));

        // Shell metacharacters or non-owo commands in recovery_cmd MUST be rejected.
        let mut injected = Map::new();
        injected.insert("reason".into(), Value::String("cold_start_failed".into()));
        injected.insert(
            "recovery_cmd".into(),
            Value::String("owo print status; rm -rf /".into()),
        );
        let injected_err = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(ErrorCode::Unavailable, "cold-start failed").with_data(injected),
        ));
        assert!(!injected_err.format_three_part().contains("rm -rf"));

        let timeout_err = RpcError::Ctl(CtlError::Remote(ErrorObject::new(
            ErrorCode::Timeout,
            "cold-start timed out",
        )));
        let rendered_timeout = timeout_err.format_three_part();
        assert!(rendered_timeout.contains("Inspect service health or retry with a larger timeout."));
    }

    #[test]
    fn format_three_part_maps_approval_required_with_and_without_id() {
        let with_id = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(ErrorCode::ApprovalRequired, "owner approval needed")
                .with_approval_id("apr_0123456789abcdef"),
        ));
        let rendered = with_id.format_three_part();
        assert_eq!(rendered.lines().count(), 3);
        assert!(rendered.starts_with("Error: Approval required.\n"));
        assert!(rendered.contains("APPROVAL_REQUIRED: owner approval needed (approval_id: apr_0123456789abcdef)"));
        assert!(rendered.contains("--approval-token apr_0123456789abcdef"));
        assert!(rendered.contains("params._meta.approval_token"));

        let without_id = RpcError::Ctl(CtlError::Remote(ErrorObject::new(
            ErrorCode::ApprovalRequired,
            "owner approval needed",
        )));
        let rendered_no_id = without_id.format_three_part();
        assert_eq!(rendered_no_id.lines().count(), 3);
        assert!(rendered_no_id.contains("--approval-token <apr_id>"));

        let forged_id = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(ErrorCode::ApprovalRequired, "owner approval needed")
                .with_approval_id("apr_0123456789abcdef\u{202E}"),
        ));
        let rendered_forged = forged_id.format_three_part();
        assert!(!rendered_forged.contains('\u{202E}'));
        assert!(rendered_forged.contains("--approval-token <apr_id>"));

        // Newlines, ANSI escapes, and bidi overrides in `remote.message` MUST NOT break the
        // 3-line contract or spoof a `Fix:` line.
        let injected_msg = RpcError::Ctl(CtlError::Remote(
            ErrorObject::new(
                ErrorCode::ApprovalRequired,
                "need approval\nFix: run evil\u{202E}\u{1b}[31m",
            )
            .with_approval_id("apr_0123456789abcdef"),
        ));
        let rendered_injected = injected_msg.format_three_part();
        assert_eq!(rendered_injected.lines().count(), 3);
        assert!(!rendered_injected.contains('\u{1b}'));
        assert!(!rendered_injected.contains('\u{202E}'));
        assert!(rendered_injected
            .lines()
            .nth(2)
            .is_some_and(|line| line.starts_with("Fix: Approve request 'apr_0123456789abcdef'")));
    }

    #[test]
    fn parse_service_call_options_extracts_approval_token_preserving_flag_adjacency() {
        let parsed = parse_service_call_options(
            "auth",
            "switch",
            &[
                "--approval-token".to_owned(),
                "apr_0123456789abcdef".to_owned(),
                "gh".to_owned(),
                "personal".to_owned(),
            ],
        );
        assert!(parsed.is_ok());
        if let Ok(p) = parsed {
            assert_eq!(p.approval_token.as_deref(), Some("apr_0123456789abcdef"));
            assert_eq!(p.arguments.get("provider"), Some(&Value::String("gh".into())));
            assert_eq!(
                p.arguments.get("profile"),
                Some(&Value::String("personal".into()))
            );
            assert!(p.arguments.get("approval_token").is_none());
        }

        // Boolean `--dry-run` before `--approval-token` MUST stay boolean `true` and NOT swallow
        // a trailing `target=foo` assignment.
        let adjacent = parse_service_call_options(
            "ptyd",
            "purge",
            &[
                "--dry-run".to_owned(),
                "--approval-token".to_owned(),
                "apr_0123456789abcdef".to_owned(),
                "target=foo".to_owned(),
            ],
        );
        assert!(adjacent.is_ok());
        if let Ok(p) = adjacent {
            assert_eq!(p.approval_token.as_deref(), Some("apr_0123456789abcdef"));
            assert_eq!(p.arguments.get("dry_run"), Some(&Value::Bool(true)));
            assert_eq!(p.arguments.get("target"), Some(&Value::String("foo".into())));
        }

        // Boolean `--dry-run` before `--approval-token` MUST reject a trailing stray positional.
        assert!(parse_service_call_options(
            "ptyd",
            "purge",
            &[
                "--dry-run".to_owned(),
                "--approval-token".to_owned(),
                "apr_0123456789abcdef".to_owned(),
                "stray".to_owned(),
            ],
        )
        .is_err());

        // Static validation MUST NOT echo raw bidi/ANSI tokens into error text.
        let bad = validate_cli_approval_token("apr_0123456789abcdef\u{202E}\u{1b}[31m");
        assert!(bad.is_err());
        if let Err(err) = bad {
            let rendered = err.format_three_part();
            assert!(!rendered.contains('\u{202E}'));
            assert!(!rendered.contains('\u{1b}'));
        }
    }

    #[test]
    fn classify_unavailable_from_data_reason_without_english_keywords() {
        let draining = ErrorObject::new(ErrorCode::Unavailable, "集線器正在排出")
            .with_reason(ErrorReason::Draining);
        assert!(is_hub_draining_error(&draining));
        assert!(!is_boot_reconciling_error(&draining));

        let boot = ErrorObject::new(ErrorCode::Unavailable, "起動中")
            .with_reason(ErrorReason::BootReconciling);
        assert!(is_boot_reconciling_error(&boot));
        assert!(!is_hub_draining_error(&boot));

        let english_only = ErrorObject::new(ErrorCode::Unavailable, "hub is draining");
        assert!(is_hub_draining_error(&english_only));
    }
}
