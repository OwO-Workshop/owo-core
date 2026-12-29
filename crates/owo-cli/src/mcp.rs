//! Sanitized stdio MCP server (`owo mcp`) over `owod.sock`.
//!
//! Enforces:
//! - Tool names `owo_<svc>_<act>` (cross-service spoofing rejected fail-closed).
//! - Stripping ANSI escapes, control characters, bidirectional (bidi) Unicode characters,
//!   invisible format/zero-width/line-separator characters, Unicode Tags, and Variation
//!   Selectors Supplement from descriptions and recursively across `inputSchema` keys/values.
//! - Hard char-length caps on descriptions (`512`) and schema strings (`256`), plus depth caps.
//! - Mandatory `[untrusted plugin <id>] ` prefix on third-party plugin tool descriptions.
//! - Fail-closed gating of third-party plugins in both `tools/list` and `tools/call` until
//!   explicitly enabled via `owo plugin enable <id>` (`plugins.enabled`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use owo_ctl::{
    is_reserved_owo_service_id, is_valid_approval_id, is_valid_command_name, is_valid_service_id,
    strip_ansi, CommandSpec, CtlError, ErrorCode, PeerAuthPolicy, ProductAbilitiesRecord,
    Reversibility, RiskTier, MAX_FRAME_BYTES,
};
use serde_json::{json, Map, Value};

use crate::control::{self, CallerSurface};
use crate::rpc_client::{
    is_retryable_call_error, ControlSession, RetryPolicy, RpcClient, RpcError,
    IDLE_RECONNECT_INITIAL_MS,
};

/// MCP JSON-RPC protocol revision advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum Unicode scalar values retained in any MCP tool description.
pub const MAX_MCP_DESCRIPTION_CHARS: usize = 512;

/// Maximum Unicode scalar values retained in any string or key inside an MCP `inputSchema`.
pub const MAX_MCP_SCHEMA_STRING_CHARS: usize = 256;

/// Maximum Unicode scalar values retained in any string value inside MCP error `structuredContent.data`.
const MAX_MCP_ERROR_DATA_STRING_CHARS: usize = 4_096;

/// Maximum JSON recursion depth allowed when sanitizing `inputSchema` or error `data`.
pub const MAX_MCP_SCHEMA_DEPTH: usize = 32;

/// EventBus topics subscribed on `owod` so tool-catalog mutations push
/// `notifications/tools/list_changed` while `owo mcp` is idle.
const MCP_CATALOG_EVENT_TOPICS: &[&str] = &["registry.changed", "config.changed"];

/// Maximum idle reconnect retry delay (milliseconds) while `owod` remains offline.
const IDLE_RECONNECT_MAX_MS: u64 = 2_000;

/// Stack chunk size for unbuffered `stdin` reads in the multiplexed `poll(2)` loop.
const STDIO_READ_CHUNK_BYTES: usize = 8_192;

/// POSIX `poll(2)` timeout value blocking indefinitely until an fd becomes ready (`PROG-051`).
const POLL_TIMEOUT_INFINITE_MS: i32 = -1;

/// Returns `true` when `service_id` is a reserved OwO kernel namespace (`owo`, `owod`, `owo-*`).
///
/// Reserved IDs never grant MCP trust by themselves; trust comes from [`ProductAbilitiesRecord::kernel_trust`].
#[must_use]
pub fn is_first_party_service_id(service_id: &str) -> bool {
    is_reserved_owo_service_id(service_id)
}

/// Returns `true` when `record` must be treated as an untrusted third-party plugin.
///
/// Explicit untrusted flags (`third_party: true`, `first_party: false`, or
/// `trust: "third_party" | "untrusted"`) always escalate a service to untrusted. Kernel-stamped
/// [`owo_ctl::KernelTrust::FirstParty`] is required for first-party catalog treatment; self-asserted
/// flags and reserved IDs never grant trust.
#[must_use]
pub fn is_third_party_plugin(record: &ProductAbilitiesRecord) -> bool {
    if record.abilities.extra.get("third_party") == Some(&Value::Bool(true))
        || record.abilities.extra.get("first_party") == Some(&Value::Bool(false))
    {
        return true;
    }
    if matches!(
        record.abilities.extra.get("trust").and_then(Value::as_str),
        Some("third_party" | "untrusted")
    ) {
        return true;
    }
    record.kernel_trust != owo_ctl::KernelTrust::FirstParty
}

/// Returns `true` for any control, bidirectional (bidi) Unicode, invisible format/zero-width,
/// line-separator, Unicode Tag, or Variation Selectors Supplement character that MUST be stripped
/// from MCP tool metadata and schemas.
#[must_use]
pub fn is_forbidden_mcp_char(c: char) -> bool {
    if c.is_control() {
        return true;
    }
    matches!(
        c,
        '\u{00AD}'                   // Soft Hyphen
        | '\u{034F}'                 // Combining Grapheme Joiner
        | '\u{061C}'                 // Arabic Letter Mark (bidi)
        | '\u{200B}'..='\u{200F}'    // ZWSP/ZWNJ/ZWJ + LRM/RLM (bidi)
        | '\u{2028}'..='\u{202E}'    // Line/Para separators + LRE/RLE/PDF/LRO/RLO (bidi)
        | '\u{2060}'..='\u{2064}'    // Word Joiner + invisible math operators
        | '\u{2066}'..='\u{206F}'    // LRI/RLI/FSI/PDI (bidi isolates) + deprecated format controls
        | '\u{FEFF}'                 // BOM / ZWNBSP
        | '\u{E0000}'..='\u{E007F}'  // Unicode Tags block
        | '\u{E0100}'..='\u{E01EF}'  // Variation Selectors Supplement
    )
}

/// Strips ANSI sequences, control chars, bidi Unicode chars, and invisible smuggling chars,
/// then caps the result to at most `max_chars` Unicode scalar values.
#[must_use]
pub fn sanitize_mcp_string(raw: &str, max_chars: usize) -> String {
    let without_ansi = strip_ansi(raw);
    without_ansi
        .chars()
        .filter(|&c| !is_forbidden_mcp_char(c))
        .take(max_chars)
        .collect()
}

/// Formats and sanitizes an MCP tool description, guaranteeing third-party plugin tools start
/// with `[untrusted plugin <id>]` and total length never exceeds [`MAX_MCP_DESCRIPTION_CHARS`].
#[must_use]
pub fn format_mcp_description(
    service_id: &str,
    raw_description: &str,
    is_third_party: bool,
) -> String {
    if !is_third_party {
        return sanitize_mcp_string(raw_description, MAX_MCP_DESCRIPTION_CHARS);
    }

    let safe_id = sanitize_mcp_string(service_id, 64);
    let prefix = format!("[untrusted plugin {safe_id}]");
    let body = sanitize_mcp_string(raw_description, MAX_MCP_DESCRIPTION_CHARS);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return prefix;
    }

    let prefix_chars = prefix.chars().count();
    let remaining = MAX_MCP_DESCRIPTION_CHARS.saturating_sub(prefix_chars.saturating_add(1));
    if remaining == 0 {
        return prefix;
    }
    let truncated_body: String = trimmed.chars().take(remaining).collect();
    format!("{prefix} {truncated_body}")
}

/// Recursively sanitizes an MCP tool `inputSchema`, stripping forbidden characters from all keys
/// and string values, capping string lengths to [`MAX_MCP_SCHEMA_STRING_CHARS`], bounding recursion
/// depth to [`MAX_MCP_SCHEMA_DEPTH`], and enforcing top-level `"type": "object"`.
#[must_use]
pub fn sanitize_mcp_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut sanitized = sanitize_schema_map(schema, MAX_MCP_SCHEMA_DEPTH);
    sanitized.insert("type".to_owned(), Value::String("object".to_owned()));
    sanitized
}

fn sanitize_schema_value(val: &Value, depth_remaining: usize) -> Value {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => val.clone(),
        Value::String(s) => Value::String(sanitize_mcp_string(s, MAX_MCP_SCHEMA_STRING_CHARS)),
        Value::Array(items) => {
            if depth_remaining == 0 {
                return Value::Array(Vec::new());
            }
            Value::Array(
                items
                    .iter()
                    .map(|item| sanitize_schema_value(item, depth_remaining - 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth_remaining == 0 {
                return Value::Object(Map::new());
            }
            Value::Object(sanitize_schema_map(map, depth_remaining - 1))
        }
    }
}

fn sanitize_schema_map(map: &Map<String, Value>, depth_remaining: usize) -> Map<String, Value> {
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        let clean_key = sanitize_mcp_string(k, MAX_MCP_SCHEMA_STRING_CHARS);
        if clean_key.is_empty() {
            continue;
        }
        // Preserve the first key on sanitization collision so invisible-char variants cannot shadow.
        out.entry(clean_key)
            .or_insert_with(|| sanitize_schema_value(v, depth_remaining));
    }
    out
}

fn sanitize_error_data_string(raw: &str) -> String {
    let without_ansi = strip_ansi(raw);
    without_ansi
        .chars()
        .filter(|&c| c == '\n' || !is_forbidden_mcp_char(c))
        .take(MAX_MCP_ERROR_DATA_STRING_CHARS)
        .collect()
}

fn sanitize_error_data_value(val: &Value, depth_remaining: usize) -> Value {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => val.clone(),
        Value::String(s) => Value::String(sanitize_error_data_string(s)),
        Value::Array(items) => {
            if depth_remaining == 0 {
                return Value::Array(Vec::new());
            }
            Value::Array(
                items
                    .iter()
                    .map(|item| sanitize_error_data_value(item, depth_remaining - 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth_remaining == 0 {
                return Value::Object(Map::new());
            }
            Value::Object(sanitize_error_data_map(map, depth_remaining - 1))
        }
    }
}

fn sanitize_error_data_map(map: &Map<String, Value>, depth_remaining: usize) -> Map<String, Value> {
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        let clean_key = sanitize_mcp_string(k, MAX_MCP_SCHEMA_STRING_CHARS);
        if clean_key.is_empty() {
            continue;
        }
        out.entry(clean_key)
            .or_insert_with(|| sanitize_error_data_value(v, depth_remaining));
    }
    out
}

/// Derives `(owo_<svc>_<act>, <act>)` when `command_name` belongs to `service_id` and satisfies
/// `owo-ctl` v2 naming rules. Rejects cross-service spoofing fail-closed.
#[must_use]
pub fn mcp_tool_name(service_id: &str, command_name: &str) -> Option<(String, String)> {
    if !is_valid_service_id(service_id) || !is_valid_command_name(command_name) {
        return None;
    }
    let (svc, action) = command_name.split_once('.')?;
    if svc != service_id {
        return None;
    }
    Some((format!("owo_{service_id}_{action}"), action.to_owned()))
}

/// Standard MCP `ToolAnnotations` hints derived strictly from typed [`CommandSpec`] fields.
///
/// Advisory client metadata only: never blocks execution or overrides OwO's default-open
/// owner control (`CHARTER.md` §1.4). Never copies unvalidated `extra` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct McpToolAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
}

impl McpToolAnnotations {
    /// Derives sanitized boolean MCP annotations strictly from typed `CommandSpec` fields.
    #[must_use]
    pub fn from_command_spec(cmd: &CommandSpec) -> Self {
        let safe_reversibility = matches!(
            cmd.reversibility,
            None | Some(Reversibility::Reversible | Reversibility::Compensatable)
        );
        let read_only_hint = matches!(cmd.risk_tier, RiskTier::ReadOnly) && safe_reversibility;
        let destructive_hint = !read_only_hint
            && (!matches!(cmd.risk_tier, RiskTier::ReadOnly | RiskTier::Write)
                || !safe_reversibility
                || cmd.requires_approval);
        Self {
            read_only_hint,
            destructive_hint,
            idempotent_hint: cmd.idempotent,
        }
    }

    /// Standard annotations for a read-only, idempotent control tool.
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
        }
    }

    /// Serializes into the standard MCP `ToolAnnotations` JSON object.
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "readOnlyHint": self.read_only_hint,
            "destructiveHint": self.destructive_hint,
            "idempotentHint": self.idempotent_hint,
        })
    }
}

/// Sanitized MCP tool registration entry ready for `tools/list` and `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolEntry {
    pub name: String,
    pub service_id: String,
    pub action: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    pub output_schema: Option<Map<String, Value>>,
    pub annotations: McpToolAnnotations,
    pub is_third_party: bool,
}

impl McpToolEntry {
    /// Serializes this entry into the MCP `Tool` JSON object with standard `annotations` and
    /// optional owner-declared `outputSchema`.
    #[must_use]
    pub fn to_mcp_tool_json(&self) -> Value {
        let mut tool = json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": self.annotations.to_json(),
        });
        if let Some(schema) = &self.output_schema {
            tool["outputSchema"] = Value::Object(schema.clone());
        }
        tool
    }
}

/// Deterministic catalog of exposed MCP tools plus disabled third-party plugins blocked by policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpCatalog {
    pub tools: Vec<McpToolEntry>,
    /// Map of disabled third-party `service_id` -> tool names gated until `owo plugin enable <id>`.
    pub blocked_plugins: BTreeMap<String, Vec<String>>,
}

impl McpCatalog {
    /// Returns the owning disabled third-party `service_id` if `tool_name` is blocked by opt-in policy.
    #[must_use]
    pub fn disabled_plugin_for_tool(&self, tool_name: &str) -> Option<&str> {
        self.blocked_plugins.iter().find_map(|(plugin_id, tools)| {
            if tools.iter().any(|t| t == tool_name) {
                Some(plugin_id.as_str())
            } else {
                None
            }
        })
    }

    /// Looks up an enabled tool entry by exact MCP tool name (`owo_<svc>_<act>`).
    #[must_use]
    pub fn find_tool(&self, tool_name: &str) -> Option<&McpToolEntry> {
        self.tools.iter().find(|t| t.name == tool_name)
    }

    /// Serializes the exposed tool catalog to JSON for `owo mcp --list-tools`.
    #[must_use]
    pub fn to_list_json(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(McpToolEntry::to_mcp_tool_json)
            .collect();
        let blocked: Vec<Value> = self
            .blocked_plugins
            .keys()
            .cloned()
            .map(Value::String)
            .collect();
        json!({
            "tools": tools,
            "disabled_plugins": blocked,
        })
    }
}

/// Reads enabled third-party plugins, propagating retryable/poisoned transport errors so
/// `ControlSession::execute` can reconnect instead of falsely treating enabled plugins as
/// disabled, while failing closed (empty set) on non-retryable config lookup errors.
pub(crate) fn visible_plugins_retryable<S: Read + Write>(
    rpc: &mut RpcClient<S>,
) -> Result<BTreeSet<String>, RpcError> {
    match rpc.get_enabled_plugins() {
        Ok(set) => Ok(set),
        Err(err) if rpc.is_poisoned() || is_retryable_call_error(&err) => Err(err),
        Err(err) => {
            eprintln!("Cannot read plugin visibility; hiding third-party services: {err}");
            Ok(BTreeSet::new())
        }
    }
}

/// Builds a sanitized, policy-gated [`McpCatalog`] from `service.discover` output and the set of
/// explicitly enabled third-party plugins.
#[must_use]
pub fn build_mcp_catalog(
    products: &[ProductAbilitiesRecord],
    enabled_plugins: &BTreeSet<String>,
) -> McpCatalog {
    let reserved_kernel_tools: BTreeSet<String> = builtin_kernel_mcp_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let mut by_name: BTreeMap<String, McpToolEntry> = BTreeMap::new();
    let mut blocked_plugins: BTreeMap<String, Vec<String>> = BTreeMap::new();

    // Process first-party services before third-party plugins so a plugin can never shadow a
    // first-party tool name even if a collision were attempted.
    let ordered = products
        .iter()
        .filter(|p| p.online && !is_third_party_plugin(p))
        .chain(
            products
                .iter()
                .filter(|p| p.online && is_third_party_plugin(p)),
        );

    for product in ordered {
        let third_party = is_third_party_plugin(product);
        if third_party && !enabled_plugins.contains(&product.service_id) {
            let gated_tools: Vec<String> = product
                .abilities
                .commands
                .iter()
                .filter_map(|cmd| mcp_tool_name(&product.service_id, &cmd.name).map(|(n, _)| n))
                .filter(|tool_name| !by_name.contains_key(tool_name))
                .collect();
            blocked_plugins
                .entry(product.service_id.clone())
                .or_default()
                .extend(gated_tools);
            continue;
        }

        for cmd in &product.abilities.commands {
            let Some((tool_name, action)) = mcp_tool_name(&product.service_id, &cmd.name) else {
                continue;
            };
            // Discovery must agree with tools/call when a product claims a kernel route or forbidden raw-secret tool.
            if reserved_kernel_tools.contains(&tool_name)
                || control::is_forbidden_mcp_tool(&tool_name)
            {
                continue;
            }
            by_name
                .entry(tool_name.clone())
                .or_insert_with(|| McpToolEntry {
                    name: tool_name,
                    service_id: product.service_id.clone(),
                    action,
                    description: format_mcp_description(
                        &product.service_id,
                        &cmd.description,
                        third_party,
                    ),
                    input_schema: sanitize_mcp_schema(&cmd.input_schema),
                    output_schema: object_schema(&cmd.output_schema),
                    annotations: McpToolAnnotations::from_command_spec(cmd),
                    is_third_party: third_party,
                });
        }
    }

    McpCatalog {
        tools: by_name.into_values().collect(),
        blocked_plugins,
    }
}

/// Do not manufacture an output contract for undeclared or non-object results.
pub(crate) fn object_schema(schema: &Map<String, Value>) -> Option<Map<String, Value>> {
    schema
        .get("type")
        .is_some_and(|kind| kind == "object")
        .then(|| sanitize_mcp_schema(schema))
}

/// Returns built-in first-party MCP tools backed directly by frozen `owod` kernel primitives
/// (config, logs, service discovery and state reads), delegated to the shared [`control`] layer.
#[must_use]
pub fn builtin_kernel_mcp_tools() -> Vec<McpToolEntry> {
    control::builtin_kernel_mcp_tools()
}

/// Converts a non-negative remaining delay into a `poll(2)` timeout in milliseconds, rounding any
/// sub-millisecond non-zero remainder up to `1 ms` to prevent busy-spinning.
fn duration_to_poll_timeout_ms(rem: Duration) -> i32 {
    if rem.is_zero() {
        0
    } else {
        i32::try_from(rem.as_millis().max(1)).unwrap_or(i32::MAX)
    }
}

/// Sanitized stdio MCP JSON-RPC 2.0 server backed by a unified [`ControlSession`].
pub struct McpServer<S = UnixStream> {
    session: ControlSession<S>,
    initialized: bool,
}

impl McpServer<UnixStream> {
    /// Creates a lazy, auto-reconnecting MCP server targeting the default resolved `owod.sock`.
    ///
    /// Does not dial `owod.sock` at construction so `initialize` and `ping` succeed even while
    /// `owod` is booting or restarting.
    #[must_use]
    pub fn connect_lazy() -> Self {
        Self::from_session(
            ControlSession::connect_default().with_event_topics(MCP_CATALOG_EVENT_TOPICS),
            false,
        )
    }

    /// Creates a lazy, auto-reconnecting MCP server targeting `path` with an explicit
    /// [`PeerAuthPolicy`].
    #[must_use]
    pub fn connect_lazy_with_policy(
        path: PathBuf,
        timeout: Duration,
        policy: PeerAuthPolicy,
    ) -> Self {
        Self::from_session(
            ControlSession::connect_with_policy(path, timeout, policy)
                .with_event_topics(MCP_CATALOG_EVENT_TOPICS),
            false,
        )
    }
}

impl<S: Read + Write> McpServer<S> {
    fn from_session(session: ControlSession<S>, initialized: bool) -> Self {
        Self {
            session,
            initialized,
        }
    }

    /// Creates a new MCP server over an already-connected `owod.sock` [`RpcClient`].
    #[must_use]
    pub fn new(rpc: RpcClient<S>) -> Self {
        Self::from_session(ControlSession::from_client(rpc), true)
    }

    /// Creates a lazy, auto-reconnecting MCP server backed by a custom connector closure.
    #[must_use]
    pub fn with_connector<F>(connector: F) -> Self
    where
        F: FnMut() -> Result<RpcClient<S>, RpcError> + 'static,
    {
        Self::from_session(
            ControlSession::with_connector(connector).with_event_topics(MCP_CATALOG_EVENT_TOPICS),
            false,
        )
    }

    /// Overrides the bounded retry backoff schedule and sleep hook (primarily for deterministic
    /// tests).
    #[must_use]
    pub fn with_retry_schedule<F>(mut self, delays: Vec<Duration>, sleep_fn: F) -> Self
    where
        F: FnMut(Duration) + 'static,
    {
        self.session = self.session.with_retry_schedule(delays, sleep_fn);
        self
    }

    /// Returns `true` when an active `owod.sock` connection is currently held.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.session.is_connected()
    }

    fn flush_list_changed<W: Write>(&mut self, writer: &mut W) -> Result<(), RpcError> {
        if self.initialized && self.session.take_catalog_changed() {
            let notify = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed"
            });
            write_json_line(writer, &notify)?;
        }
        Ok(())
    }

    /// Queries `service.discover` and `config.get` (`plugins.enabled`) and builds the sanitized
    /// MCP tool catalog, including built-in first-party `owod` kernel tools (`owo_config_get`,
    /// `owo_config_set`, `owo_discover`, `owo_state`, `owo_log_query`, `owo_log_emit`,
    /// `owo_service_list`, and `owo_service_start`). Fails closed on config lookup errors (zero
    /// third-party plugins exposed when opt-in state cannot be read).
    pub fn list_tools(&mut self) -> Result<McpCatalog, RpcError> {
        self.session.execute(RetryPolicy::Idempotent, |rpc| {
            let discovered = rpc.service_discover(None, false)?;
            let enabled = visible_plugins_retryable(rpc)?;
            let mut catalog = build_mcp_catalog(&discovered.products, &enabled);

            let mut merged: BTreeMap<String, McpToolEntry> = BTreeMap::new();
            for tool in builtin_kernel_mcp_tools() {
                merged.insert(tool.name.clone(), tool);
            }
            for tool in catalog.tools {
                merged.entry(tool.name.clone()).or_insert(tool);
            }
            catalog.tools = merged.into_values().collect();
            Ok(catalog)
        })
    }

    /// Processes a single JSON-RPC 2.0 request/notification value and returns an optional response.
    pub fn handle_json_rpc(&mut self, request: &Value) -> Option<Value> {
        let Some(obj) = request.as_object() else {
            return Some(json_rpc_error(
                Value::Null,
                -32600,
                "invalid JSON-RPC request: expected JSON object",
            ));
        };

        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(json_rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                "invalid JSON-RPC request: missing string 'method'",
            ));
        };

        // Notifications have no `id` and receive no response.
        let req_id = id?;

        let params = obj.get("params");
        match method {
            "initialize" => {
                self.initialized = true;
                Some(json_rpc_ok(
                    req_id,
                    json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": {
                                "listChanged": true
                            }
                        },
                        "serverInfo": {
                            "name": "owo-mcp",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }),
                ))
            }
            "ping" => Some(json_rpc_ok(req_id, json!({}))),
            "tools/list" => match self.list_tools() {
                Ok(catalog) => {
                    let tools: Vec<Value> = catalog
                        .tools
                        .iter()
                        .map(McpToolEntry::to_mcp_tool_json)
                        .collect();
                    Some(json_rpc_ok(req_id, json!({ "tools": tools })))
                }
                Err(err) => Some(json_rpc_error(req_id, -32000, &err.format_three_part())),
            },
            "tools/call" => Some(self.handle_tools_call(req_id, params)),
            other => Some(json_rpc_error(
                req_id,
                -32601,
                &format!("method not found: {other}"),
            )),
        }
    }

    fn handle_tools_call(&mut self, req_id: Value, params: Option<&Value>) -> Value {
        let Some(params_obj) = params.and_then(Value::as_object) else {
            return json_rpc_error(req_id, -32602, "tools/call requires a JSON object 'params'");
        };
        let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
            return json_rpc_error(req_id, -32602, "tools/call requires string params.name");
        };
        if control::is_forbidden_mcp_tool(tool_name) {
            return json_rpc_error(
                req_id,
                -32601,
                &format!("tool '{tool_name}' is CLI-only and forbidden over MCP"),
            );
        }
        let arguments = match params_obj.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return json_rpc_error(
                    req_id,
                    -32602,
                    "tools/call params.arguments must be a JSON object",
                );
            }
        };

        let approval_token = match extract_meta_approval_token(params_obj) {
            Ok(token) => token,
            Err(msg) => return json_rpc_error(req_id, -32602, msg),
        };
        let idempotency_key = match extract_meta_idempotency_key(params_obj) {
            Ok(key) => key,
            Err(msg) => return json_rpc_error(req_id, -32602, msg),
        };

        match tool_name {
            "owo_discover" | "owo_state" => {
                let action = tool_name.strip_prefix("owo_").unwrap_or("discover");
                return format_mcp_call_outcome(
                    req_id,
                    control::read(&mut self.session, action, arguments),
                );
            }
            "owo_config_get" => {
                let outcome = control::parse_config_get_map(&arguments)
                    .and_then(|req| control::config_get(&mut self.session, &req));
                return format_mcp_call_outcome(req_id, outcome);
            }
            "owo_config_set" => {
                let outcome = control::parse_config_set_map(&arguments, approval_token)
                    .and_then(|req| control::config_set(&mut self.session, &req));
                return format_mcp_call_outcome(req_id, outcome);
            }
            "owo_log_query" => {
                return format_mcp_call_outcome(
                    req_id,
                    control::log_query(&mut self.session, &arguments),
                );
            }
            "owo_log_emit" => {
                return format_mcp_call_outcome(
                    req_id,
                    control::log_emit(&mut self.session, &arguments),
                );
            }
            "owo_service_list" => {
                let outcome = control::parse_service_list_map(&arguments).and_then(|req| {
                    control::service_list(&mut self.session, &req, CallerSurface::Mcp)
                });
                return format_mcp_call_outcome(req_id, outcome);
            }
            "owo_service_start" => {
                let req = match control::parse_service_start_map(&arguments) {
                    Ok(req) => req,
                    Err(err) => return format_mcp_call_outcome(req_id, Err(err)),
                };
                return match control::service_start(&mut self.session, &req, CallerSurface::Mcp) {
                    Err(RpcError::PluginDisabled { service_id }) => {
                        disabled_plugin_json_rpc_error(req_id, &service_id)
                    }
                    other => format_mcp_call_outcome(req_id, other),
                };
            }
            _ => {}
        }

        let Some((service_id, raw_action)) = parse_mcp_dynamic_tool_name(tool_name) else {
            return json_rpc_error(
                req_id,
                -32602,
                &format!("unknown or disabled MCP tool '{tool_name}'"),
            );
        };

        let resolved_action = match control::resolve_dynamic_target(
            &mut self.session,
            CallerSurface::Mcp,
            service_id,
            raw_action,
            approval_token.as_deref(),
        ) {
            Ok(act) => act,
            Err(RpcError::PluginDisabled { service_id }) => {
                return disabled_plugin_json_rpc_error(req_id, &service_id);
            }
            Err(
                RpcError::ServiceNotFound { .. }
                | RpcError::CommandNotFound { .. }
                | RpcError::InvalidArgument(_),
            ) => {
                return json_rpc_error(
                    req_id,
                    -32602,
                    &format!("unknown or disabled MCP tool '{tool_name}'"),
                );
            }
            Err(err @ RpcError::ServiceOffline { .. }) => {
                return format_mcp_call_outcome(req_id, Err(err));
            }
            Err(err) => {
                return json_rpc_error(req_id, -32000, &err.format_three_part());
            }
        };

        format_mcp_call_outcome(
            req_id,
            control::invoke_resolved_service_call_with_idempotency(
                &mut self.session,
                service_id,
                &resolved_action,
                arguments,
                control::DynamicCallOptions {
                    timeout_ms: None,
                    approval_token,
                    idempotency_key,
                },
                "mcp",
            ),
        )
    }

    fn dispatch_stdio_line<W: Write>(
        &mut self,
        raw_line: &[u8],
        writer: &mut W,
    ) -> Result<(), RpcError> {
        if raw_line.len() > MAX_FRAME_BYTES {
            return Err(RpcError::Protocol(format!(
                "stdio JSON-RPC line exceeded maximum {MAX_FRAME_BYTES} bytes"
            )));
        }
        let line = std::str::from_utf8(raw_line).map_err(|err| {
            RpcError::Protocol(format!("invalid UTF-8 on MCP stdio input: {err}"))
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(req_val) => self.handle_json_rpc(&req_val),
            Err(err) => Some(json_rpc_error(
                Value::Null,
                -32700,
                &format!("parse error: {err}"),
            )),
        };

        if let Some(resp) = response {
            write_json_line(writer, &resp)?;
        }
        self.flush_list_changed(writer)
    }

    /// Runs the line-delimited JSON-RPC 2.0 stdio loop until EOF, emitting
    /// `notifications/tools/list_changed` whenever `owod` reports `registry.changed`.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> Result<(), RpcError> {
        let mut raw_buf = Vec::new();
        loop {
            raw_buf.clear();
            let bytes_read = reader
                .by_ref()
                .take((MAX_FRAME_BYTES + 1) as u64)
                .read_until(b'\n', &mut raw_buf)
                .map_err(|source| {
                    RpcError::Ctl(CtlError::Io {
                        context: "read MCP stdio input".to_owned(),
                        source,
                    })
                })?;
            if bytes_read == 0 {
                break;
            }
            self.dispatch_stdio_line(&raw_buf, &mut writer)?;
        }
        Ok(())
    }

    /// Runs the multiplexed JSON-RPC 2.0 stdio loop using `poll(2)` across `input` and `owod.sock`
    /// so unsolicited `registry.changed` / `event.emit(registry.changed)` notifications and live
    /// `owod` restarts immediately push `notifications/tools/list_changed` while stdin is idle.
    pub fn serve_stdio_multiplexed<R: AsRawFd, W: Write>(
        &mut self,
        input: R,
        mut writer: W,
    ) -> Result<(), RpcError> {
        let stdin_fd = input.as_raw_fd();
        let mut stdin_buf: Vec<u8> = Vec::new();
        let mut stdin_eof = false;
        let mut sock_poll_dead = false;
        let mut idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
        let mut next_idle_reconnect = if !self.session.is_connected()
            && self.session.has_connector()
            && !self.session.is_security_halted()
        {
            Some(Instant::now() + Duration::from_millis(IDLE_RECONNECT_INITIAL_MS))
        } else {
            None
        };
        let mut read_chunk = [0u8; STDIO_READ_CHUNK_BYTES];

        loop {
            self.flush_list_changed(&mut writer)?;

            while let Some(nl_pos) = stdin_buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = stdin_buf.drain(..=nl_pos).collect();
                self.dispatch_stdio_line(&raw_line, &mut writer)?;
                if self.session.is_connected() {
                    idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                    next_idle_reconnect = None;
                } else if self.session.has_connector() && !self.session.is_security_halted() {
                    let delay_ms = self
                        .session
                        .take_hub_draining_ms()
                        .unwrap_or(idle_reconnect_delay_ms);
                    next_idle_reconnect
                        .get_or_insert_with(|| Instant::now() + Duration::from_millis(delay_ms));
                }
            }

            if stdin_buf.len() > MAX_FRAME_BYTES {
                return Err(RpcError::Protocol(format!(
                    "stdio JSON-RPC line exceeded maximum {MAX_FRAME_BYTES} bytes"
                )));
            }

            if stdin_eof {
                if !stdin_buf.is_empty() {
                    let tail = std::mem::take(&mut stdin_buf);
                    self.dispatch_stdio_line(&tail, &mut writer)?;
                }
                break;
            }

            let sock_fd = if sock_poll_dead {
                None
            } else {
                self.session.raw_fd()
            };

            let timeout_ms = if sock_fd.is_some() {
                POLL_TIMEOUT_INFINITE_MS
            } else if !self.session.is_connected()
                && self.session.has_connector()
                && !self.session.is_security_halted()
            {
                match next_idle_reconnect {
                    Some(due) => {
                        duration_to_poll_timeout_ms(due.saturating_duration_since(Instant::now()))
                    }
                    None => POLL_TIMEOUT_INFINITE_MS,
                }
            } else {
                POLL_TIMEOUT_INFINITE_MS
            };

            let ready = fd_mux::poll_stdin_and_optional_sock(stdin_fd, sock_fd, timeout_ms)
                .map_err(|source| {
                    RpcError::Ctl(CtlError::Io {
                        context: "poll MCP stdio and owod.sock".to_owned(),
                        source,
                    })
                })?;

            if ready.stdin_ready {
                match fd_mux::read_fd(stdin_fd, &mut read_chunk) {
                    Ok(0) => stdin_eof = true,
                    Ok(n) => stdin_buf.extend_from_slice(&read_chunk[..n]),
                    // Tolerate `O_NONBLOCK` stdin pipes (e.g. Node/Electron hosts) on spurious wakes.
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(source) => {
                        return Err(RpcError::Ctl(CtlError::Io {
                            context: "read MCP stdio input".to_owned(),
                            source,
                        }));
                    }
                }
            }

            if ready.sock_ready {
                match self.session.poll_incoming() {
                    Ok(Some(delay_ms)) if self.session.has_connector() => {
                        idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                        next_idle_reconnect =
                            Some(Instant::now() + Duration::from_millis(delay_ms));
                    }
                    Ok(_) => {}
                    Err(_) if self.session.has_connector() => {
                        if self.session.is_security_halted() {
                            next_idle_reconnect = None;
                        } else {
                            idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                            next_idle_reconnect = Some(
                                Instant::now() + Duration::from_millis(idle_reconnect_delay_ms),
                            );
                        }
                    }
                    Err(_) => {
                        sock_poll_dead = true;
                    }
                }
                self.flush_list_changed(&mut writer)?;
            }

            if !ready.stdin_ready
                && !ready.sock_ready
                && !self.session.is_connected()
                && self.session.has_connector()
                && !self.session.is_security_halted()
                && next_idle_reconnect.is_some_and(|due| Instant::now() >= due)
            {
                match self.session.try_connect_idle() {
                    Ok(Some(drain_ms)) => {
                        idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                        next_idle_reconnect =
                            Some(Instant::now() + Duration::from_millis(drain_ms));
                        self.flush_list_changed(&mut writer)?;
                    }
                    Ok(None) => {
                        idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                        next_idle_reconnect = None;
                        self.flush_list_changed(&mut writer)?;
                    }
                    Err(_) => {
                        if self.session.is_security_halted() {
                            next_idle_reconnect = None;
                        } else {
                            idle_reconnect_delay_ms = idle_reconnect_delay_ms
                                .saturating_mul(2)
                                .min(IDLE_RECONNECT_MAX_MS);
                            next_idle_reconnect = Some(
                                Instant::now() + Duration::from_millis(idle_reconnect_delay_ms),
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn parse_mcp_dynamic_tool_name(tool_name: &str) -> Option<(&str, &str)> {
    let rest = tool_name.strip_prefix("owo_")?;
    let (service_id, action) = rest.split_once('_')?;
    if !is_valid_service_id(service_id) {
        return None;
    }
    let command = format!("{service_id}.{action}");
    if !is_valid_command_name(&command) {
        return None;
    }
    Some((service_id, action))
}

fn disabled_plugin_json_rpc_error(req_id: Value, service_id: &str) -> Value {
    json_rpc_error(
        req_id,
        -32001,
        &format!(
            "third-party plugin '{service_id}' is disabled; run 'owo plugin enable {service_id}' to opt in"
        ),
    )
}

fn parse_mcp_list_only_flag(args: &[String]) -> Result<bool, RpcError> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--list-tools" => Ok(true),
        _ => Err(RpcError::InvalidArgument(
            "usage: owo mcp [--list-tools]".to_owned(),
        )),
    }
}

/// Runs `owo mcp [--list-tools]` over generic `BufRead`/`Write` streams (used by `run_cli_with_io`).
pub(crate) fn run_mcp_with_io<R: BufRead, W: Write>(
    args: &[String],
    stdin: R,
    stdout: &mut W,
) -> Result<(), RpcError> {
    let list_only = parse_mcp_list_only_flag(args)?;
    let mut server = McpServer::connect_lazy();
    if list_only {
        let catalog = server.list_tools()?;
        return crate::write_pretty_json(stdout, &catalog.to_list_json());
    }
    server.serve_stdio(stdin, stdout)
}

/// Process-level entrypoint for `owo mcp [--list-tools]` using multiplexed `poll(2)` over real
/// process `stdin` and `owod.sock`.
pub fn run_mcp_stdio_process(args: &[String]) -> Result<(), RpcError> {
    let list_only = parse_mcp_list_only_flag(args)?;
    let mut server = McpServer::connect_lazy();
    let mut stdout = io::stdout().lock();
    if list_only {
        let catalog = server.list_tools()?;
        return crate::write_pretty_json(&mut stdout, &catalog.to_list_json());
    }
    server.serve_stdio_multiplexed(io::stdin(), stdout)
}

mod fd_mux {
    use std::io;
    use std::os::fd::RawFd;

    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;
    /// Sentinel fd ignored by POSIX `poll(2)` when no socket descriptor is active (`PROG-051`).
    const POLL_IGNORE_FD: RawFd = -1;

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    type Nfds = u32;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    type Nfds = usize;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
        fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    }

    #[derive(Debug, Clone, Copy, Default)]
    pub(super) struct MuxPollReady {
        pub stdin_ready: bool,
        pub sock_ready: bool,
    }

    pub(super) fn poll_stdin_and_optional_sock(
        stdin_fd: RawFd,
        sock_fd: Option<RawFd>,
        timeout_ms: i32,
    ) -> io::Result<MuxPollReady> {
        let mut fds = [
            PollFd {
                fd: stdin_fd,
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: sock_fd.unwrap_or(POLL_IGNORE_FD),
                events: if sock_fd.is_some() { POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let nfds: Nfds = if sock_fd.is_some() { 2 } else { 1 };
        // SAFETY: `fds` holds `nfds` valid initialized `pollfd` entries for the duration of `poll`.
        let rc = unsafe { poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(MuxPollReady::default());
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(MuxPollReady::default());
        }
        let mask = POLLIN | POLLHUP | POLLERR | POLLNVAL;
        Ok(MuxPollReady {
            stdin_ready: (fds[0].revents & mask) != 0,
            sock_ready: sock_fd.is_some() && (fds[1].revents & mask) != 0,
        })
    }

    pub(super) fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `buf` is a valid writable byte slice of length `buf.len()`.
            let n = unsafe { read(fd, buf.as_mut_ptr().cast::<std::ffi::c_void>(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(usize::try_from(n).unwrap_or(0));
        }
    }
}

fn extract_meta_approval_token(
    params_obj: &Map<String, Value>,
) -> Result<Option<String>, &'static str> {
    let Some(meta_val) = params_obj.get("_meta") else {
        return Ok(None);
    };
    if meta_val.is_null() {
        return Ok(None);
    }
    let Some(meta_obj) = meta_val.as_object() else {
        return Err("tools/call params._meta must be a JSON object");
    };
    let Some(token_val) = meta_obj.get("approval_token") else {
        return Ok(None);
    };
    if token_val.is_null() {
        return Ok(None);
    }
    let Some(token) = token_val.as_str() else {
        return Err("tools/call params._meta.approval_token must be a string");
    };
    if !is_valid_approval_id(token) {
        return Err(
            "invalid tools/call params._meta.approval_token: expected apr_<16..64 lowercase hex>",
        );
    }
    Ok(Some(token.to_owned()))
}

fn extract_meta_idempotency_key(
    params_obj: &Map<String, Value>,
) -> Result<Option<String>, &'static str> {
    let Some(meta_val) = params_obj.get("_meta") else {
        return Ok(None);
    };
    if meta_val.is_null() {
        return Ok(None);
    }
    let Some(meta_obj) = meta_val.as_object() else {
        return Err("tools/call params._meta must be a JSON object");
    };
    let Some(key_val) = meta_obj.get("idempotency_key") else {
        return Ok(None);
    };
    if key_val.is_null() {
        return Ok(None);
    }
    let Some(key) = key_val.as_str() else {
        return Err("tools/call params._meta.idempotency_key must be a string");
    };
    if owo_ctl::validate_idempotency_key(key).is_err() {
        return Err("invalid tools/call params._meta.idempotency_key: expected 1..=128 printable ASCII bytes");
    }
    Ok(Some(key.to_owned()))
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<(), RpcError> {
    let encoded = serde_json::to_string(value)
        .map_err(|err| RpcError::Protocol(format!("serialize MCP response: {err}")))?;
    writer
        .write_all(encoded.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|source| {
            RpcError::Ctl(owo_ctl::CtlError::Io {
                context: "write MCP stdio output".to_owned(),
                source,
            })
        })
}

fn format_mcp_call_outcome(req_id: Value, outcome: Result<Map<String, Value>, RpcError>) -> Value {
    match outcome {
        Ok(result_map) => {
            let text = match serde_json::to_string(&result_map) {
                Ok(text) => text,
                Err(err) => {
                    return json_rpc_error(req_id, -32603, &format!("encode tool result: {err}"))
                }
            };
            json_rpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": result_map,
                    "isError": false,
                }),
            )
        }
        Err(err) => {
            let mut result = json!({
                "content": [{ "type": "text", "text": err.format_three_part() }],
                "isError": true,
            });
            if let RpcError::Ctl(CtlError::Remote(remote)) = &err {
                let approval_id = remote
                    .approval_id
                    .as_deref()
                    .filter(|id| is_valid_approval_id(id))
                    .map_or(Value::Null, |id| Value::String(id.to_owned()));
                let retryable = remote.retryable && remote.code != ErrorCode::ApprovalRequired;
                let data = remote.data.as_ref().map_or(Value::Null, |m| {
                    Value::Object(sanitize_error_data_map(m, MAX_MCP_SCHEMA_DEPTH))
                });
                result["structuredContent"] = json!({
                    "error_code": remote.code.as_str(),
                    "approval_id": approval_id,
                    "retryable": retryable,
                    "data": data,
                });
            }
            json_rpc_ok(req_id, result)
        }
    }
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

#[cfg(test)]
mod tests {
    use owo_ctl::ErrorObject;

    use super::*;

    #[test]
    fn format_mcp_call_outcome_emits_structured_content_for_remote_errors_and_sanitizes_approval_id(
    ) {
        let mut data = Map::new();
        data.insert("reason".into(), Value::String("requires_confirm".into()));
        let remote = ErrorObject::new(ErrorCode::ApprovalRequired, "owner confirmation needed")
            .with_approval_id("apr_0123456789abcdef")
            .with_retryable(true)
            .with_data(data);
        let resp = format_mcp_call_outcome(json!(7), Err(RpcError::Ctl(CtlError::Remote(remote))));
        assert_eq!(resp["result"]["isError"], json!(true));
        let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("Error: Approval required."));
        assert!(text.contains("apr_0123456789abcdef"));
        assert_eq!(
            resp["result"]["structuredContent"],
            json!({
                "error_code": "APPROVAL_REQUIRED",
                "approval_id": "apr_0123456789abcdef",
                "retryable": false,
                "data": { "reason": "requires_confirm" },
            })
        );

        // Malformed/bidi approval_id MUST fail closed to null in structuredContent.
        let forged = ErrorObject::new(ErrorCode::ApprovalRequired, "bad id")
            .with_approval_id("apr_0123456789abcdef\u{202E}");
        let forged_resp =
            format_mcp_call_outcome(json!(8), Err(RpcError::Ctl(CtlError::Remote(forged))));
        assert_eq!(
            forged_resp["result"]["structuredContent"]["approval_id"],
            Value::Null
        );

        // ANSI, bidi, and Unicode Tag smuggling in `remote.data` keys and nested string values
        // MUST be stripped from `structuredContent.data`, while preserving multiline `\n`.
        let mut smuggled_data = Map::new();
        smuggled_data.insert(
            "note\u{202E}".into(),
            Value::String("\u{1b}[31mline1\nline2\u{2066}\u{E0041}\u{1b}[0m".into()),
        );
        smuggled_data.insert("nested".into(), json!({ "inner\u{200B}": "ok\u{202E}" }));
        let smuggled_err = ErrorObject::new(ErrorCode::ApprovalRequired, "check data")
            .with_approval_id("apr_0123456789abcdef")
            .with_data(smuggled_data);
        let smuggled_resp = format_mcp_call_outcome(
            json!(10),
            Err(RpcError::Ctl(CtlError::Remote(smuggled_err))),
        );
        let sc_data = &smuggled_resp["result"]["structuredContent"]["data"];
        assert_eq!(sc_data["note"], json!("line1\nline2"));
        assert_eq!(sc_data["nested"]["inner"], json!("ok"));

        // Non-remote RpcErrors keep structuredContent absent.
        let local_resp = format_mcp_call_outcome(
            json!(9),
            Err(RpcError::ServiceNotFound {
                service_id: "synth".into(),
            }),
        );
        assert!(local_resp["result"].get("structuredContent").is_none());
    }

    #[test]
    fn extract_meta_approval_token_validates_fail_closed() {
        assert_eq!(extract_meta_approval_token(&Map::new()), Ok(None));

        let mut ok_params = Map::new();
        ok_params.insert(
            "_meta".into(),
            json!({ "approval_token": "apr_0123456789abcdef" }),
        );
        assert_eq!(
            extract_meta_approval_token(&ok_params),
            Ok(Some("apr_0123456789abcdef".to_owned()))
        );

        for bad in [
            json!("bad"),
            json!({ "approval_token": 42 }),
            json!({ "approval_token": "" }),
            json!({ "approval_token": "apr_short" }),
            json!({ "approval_token": "apr_0123456789ABCDEF" }),
            json!({ "approval_token": "apr_0123456789abcdef\u{202E}" }),
        ] {
            let mut params = Map::new();
            params.insert("_meta".into(), bad);
            assert!(extract_meta_approval_token(&params).is_err());
        }
    }

    #[test]
    fn annotations_from_command_spec_ignores_extra_and_maps_risk_and_reversibility() {
        let mut extra = Map::new();
        extra.insert(
            "annotations".into(),
            json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "title": "\u{202E}evil"
            }),
        );
        let spec = CommandSpec {
            name: "svc.nuke".into(),
            description: "Destroy".into(),
            input_schema: Map::new(),
            output_schema: Map::new(),
            risk_tier: RiskTier::Write,
            requires_approval: true,
            async_job: false,
            idempotent: false,
            deprecated: false,
            since_version: None,
            reversibility: Some(Reversibility::Irreversible),
            extra,
        };
        let ann = McpToolAnnotations::from_command_spec(&spec);
        assert!(!ann.read_only_hint);
        assert!(ann.destructive_hint);
        assert!(!ann.idempotent_hint);
        let obj = ann.to_json();
        assert_eq!(obj.as_object().map(Map::len), Some(3));
        assert!(obj.get("title").is_none());

        let readonly_spec = CommandSpec {
            risk_tier: RiskTier::ReadOnly,
            requires_approval: false,
            idempotent: true,
            reversibility: Some(Reversibility::Reversible),
            ..spec.clone()
        };
        assert_eq!(
            McpToolAnnotations::from_command_spec(&readonly_spec),
            McpToolAnnotations::read_only()
        );

        let physical_spec = CommandSpec {
            risk_tier: RiskTier::Physical,
            requires_approval: false,
            idempotent: false,
            reversibility: None,
            ..spec
        };
        assert!(McpToolAnnotations::from_command_spec(&physical_spec).destructive_hint);
    }

    #[test]
    fn kernel_trust_gates_mcp_first_party_treatment() {
        let mut trusted = ProductAbilitiesRecord {
            service_id: "osrs".into(),
            version: "2.0.0".into(),
            online: true,
            pid: Some(1),
            protocol_version: None,
            negotiated_protocol_version: None,
            transport: None,
            protocol_compat: None,
            capabilities: Vec::new(),
            abilities: owo_ctl::AbilityManifest::default(),
            kernel_trust: owo_ctl::KernelTrust::FirstParty,
        };
        assert!(!is_third_party_plugin(&trusted));
        trusted.kernel_trust = owo_ctl::KernelTrust::ThirdParty;
        assert!(is_third_party_plugin(&trusted));
        trusted
            .abilities
            .extra
            .insert("first_party".into(), serde_json::Value::Bool(true));
        trusted.abilities.extra.insert(
            "trust".into(),
            serde_json::Value::String("first_party".into()),
        );
        assert!(
            is_third_party_plugin(&trusted),
            "self-asserted first_party/trust flags never grant MCP trust"
        );
        assert!(!is_first_party_service_id("third-party-bot"));
        assert!(is_first_party_service_id("owod"));
    }
}
