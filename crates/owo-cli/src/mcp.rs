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
    strip_ansi, CommandSpec, ConfigSetEntry, CtlError, ErrorCode, PeerAuthPolicy,
    ProductAbilitiesRecord, Reversibility, RiskTier, ServiceCallParams, MAX_FRAME_BYTES,
};
use serde_json::{json, Map, Value};

use crate::rpc_client::{
    boot_reconciling_rpc_delay, is_hub_draining_rpc_error, is_retryable_call_error,
    is_retryable_connect_error, is_security_rpc_error, is_timeout_rpc_error, RpcClient, RpcError,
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

/// Bounded per-attempt reconnect backoff schedule (milliseconds) during `tools/list` / `tools/call`.
const DEFAULT_RECONNECT_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 500];

/// Initial idle reconnect retry delay (milliseconds) after `owod` disconnects or at cold start.
const IDLE_RECONNECT_INITIAL_MS: u64 = 50;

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

pub(crate) fn visible_plugins<S: Read + Write>(rpc: &mut RpcClient<S>) -> BTreeSet<String> {
    rpc.get_enabled_plugins().unwrap_or_else(|err| {
        eprintln!("Cannot read plugin visibility; hiding third-party services: {err}");
        BTreeSet::new()
    })
}

/// Reads enabled third-party plugins, propagating retryable/poisoned transport errors so
/// `McpServer::with_rpc` can reconnect instead of falsely treating enabled plugins as disabled,
/// while failing closed (empty set) on non-retryable config lookup errors.
fn visible_plugins_retryable<S: Read + Write>(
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

/// Local CLI-only raw-secret commands that MUST NEVER be exposed via `owo mcp` (`CHARTER.md` §10.6),
/// even if a misconfigured or spoofed service advertises them in `service.discover`.
const FORBIDDEN_MCP_TOOLS: &[&str] = &["owo_auth_key", "owo_auth_exec"];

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
                || FORBIDDEN_MCP_TOOLS.contains(&tool_name.as_str())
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
/// (config, logs, service discovery and state reads) so `owo mcp` exposes them without requiring a
/// fake service in `service.discover`.
#[must_use]
pub fn builtin_kernel_mcp_tools() -> Vec<McpToolEntry> {
    let config_get_schema = match json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "key": {
                "type": "string",
                "description": "Optional dotted config key to read (omit to return all config entries)."
            }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let config_set_schema = match json!({
        "type": "object",
        "required": ["entries"],
        "additionalProperties": false,
        "properties": {
            "entries": {
                "type": "array",
                "minItems": 1,
                "maxItems": 128,
                "description": "One or more {key, value} config entries to write atomically via owod config.set.",
                "items": {
                    "type": "object",
                    "required": ["key", "value"],
                    "additionalProperties": false,
                    "properties": {
                        "key": {
                            "type": "string",
                            "description": "Dotted config key (e.g. display.biome, buddy.enabled)."
                        },
                        "value": {
                            "description": "JSON value matching the key's schema (string, boolean, number, array, object, or null)."
                        }
                    }
                }
            },
            "expected_rev": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional optimistic concurrency revision check."
            },
            "dry_run": {
                "type": "boolean",
                "description": "Validate without persisting when true."
            }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let query_schema = match json!({
        "type": "object",
        "properties": {
            "fts_query": { "type": "string", "description": "SQLite FTS5 match expression over log fields." },
            "service": { "type": "string", "description": "Filter by emitting service_id (e.g. ptyd, owod)." },
            "session_id": { "type": "string", "description": "Filter by PTY or RPC session_id." },
            "op_id": { "type": "string", "description": "Filter by operation identifier." },
            "kind": {
                "type": "string",
                "enum": ["pty_out", "state", "rpc", "event", "error"],
                "description": "Structured owo-log event kind."
            },
            "min_level": {
                "type": "string",
                "enum": ["trace", "debug", "info", "warn", "error"],
                "description": "Minimum log severity level."
            },
            "since_ts_ms": { "type": "integer", "description": "Inclusive lower Unix timestamp bound in milliseconds." },
            "until_ts_ms": { "type": "integer", "description": "Inclusive upper Unix timestamp bound in milliseconds." },
            "since_seq": { "type": "integer", "description": "Return records with seq strictly greater than since_seq." },
            "limit": { "type": "integer", "description": "Maximum records to return (1..=1000)." },
            "descending": { "type": "boolean", "description": "Return newest records first when true." }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let emit_schema = match json!({
        "type": "object",
        "required": ["service", "kind"],
        "properties": {
            "service": { "type": "string", "description": "Emitting service identifier." },
            "kind": {
                "type": "string",
                "enum": ["pty_out", "state", "rpc", "event", "error"],
                "description": "Structured owo-log event kind."
            },
            "message": { "type": "string", "description": "Log message text (ANSI-stripped and secret-redacted)." },
            "session_id": { "type": "string", "description": "Optional associated session_id." },
            "op_id": { "type": "string", "description": "Optional operation identifier." },
            "level": {
                "type": "string",
                "enum": ["trace", "debug", "info", "warn", "error"],
                "description": "Severity level (defaults to info)."
            },
            "payload": { "type": "object", "description": "Optional structured JSON payload." }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let service_list_schema = match json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "include_stopped": {
                "type": "boolean",
                "description": "Include installed-but-stopped components in addition to running ones (defaults to true)."
            }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    let service_start_schema = match json!({
        "type": "object",
        "required": ["service_id"],
        "additionalProperties": false,
        "properties": {
            "service_id": {
                "type": "string",
                "description": "Installed OwO component service_id to start via owod service.start (e.g. speak, macros, print)."
            }
        }
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    vec![
        McpToolEntry {
            name: "owo_service_list".to_owned(),
            service_id: "service".to_owned(),
            action: "list".to_owned(),
            description: format_mcp_description(
                "service",
                "List installed OwO components and their running/stopped state via owod service.component.list.",
                false,
            ),
            input_schema: sanitize_mcp_schema(&service_list_schema),
            output_schema: None,
            annotations: McpToolAnnotations::read_only(),
            is_third_party: false,
        },
        McpToolEntry {
            name: "owo_service_start".to_owned(),
            service_id: "service".to_owned(),
            action: "start".to_owned(),
            description: format_mcp_description(
                "service",
                "Launch an installed OwO component (such as speak, macros, or print) via owod service.start.",
                false,
            ),
            input_schema: sanitize_mcp_schema(&service_start_schema),
            output_schema: None,
            annotations: McpToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: true,
            },
            is_third_party: false,
        },
        McpToolEntry {
            name: "owo_config_get".to_owned(),
            service_id: "config".to_owned(),
            action: "get".to_owned(),
            description: format_mcp_description(
                "config",
                "Read current OwO config or a single dotted key via owod config.get.",
                false,
            ),
            input_schema: sanitize_mcp_schema(&config_get_schema),
            output_schema: None,
            annotations: McpToolAnnotations::read_only(),
            is_third_party: false,
        },
        McpToolEntry {
            name: "owo_config_set".to_owned(),
            service_id: "config".to_owned(),
            action: "set".to_owned(),
            description: format_mcp_description(
                "config",
                "Atomically write one or more OwO config entries via owod config.set and return changed_keys and config_rev.",
                false,
            ),
            input_schema: sanitize_mcp_schema(&config_set_schema),
            output_schema: None,
            annotations: McpToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: true,
            },
            is_third_party: false,
        },
        crate::control::discovery_tool(),
        crate::control::state_tool(),
        McpToolEntry {
            name: "owo_log_emit".to_owned(),
            service_id: "log".to_owned(),
            action: "emit".to_owned(),
            description: format_mcp_description(
                "log",
                "Emit a structured log record to owo-log.db via owod log.emit (ANSI-stripped and secret-redacted).",
                false,
            ),
            input_schema: sanitize_mcp_schema(&emit_schema),
            output_schema: None,
            annotations: McpToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            is_third_party: false,
        },
        McpToolEntry {
            name: "owo_log_query".to_owned(),
            service_id: "log".to_owned(),
            action: "query".to_owned(),
            description: format_mcp_description(
                "log",
                "Query structured ANSI-stripped and secret-redacted records from owo-log.db via owod log.query.",
                false,
            ),
            input_schema: sanitize_mcp_schema(&query_schema),
            output_schema: None,
            annotations: McpToolAnnotations::read_only(),
            is_third_party: false,
        },
    ]
}

type ConnectFn<S> = Box<dyn FnMut() -> Result<RpcClient<S>, RpcError>>;
type SleepFn = Box<dyn FnMut(Duration)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPolicy {
    /// Read-only or idempotent operation: safe to retry on post-send transport disconnects.
    Idempotent,
    /// Potentially mutating operation: only retry pre-execution failures (`PROG-104`).
    AtMostOnce,
}

fn default_retry_delays() -> Vec<Duration> {
    DEFAULT_RECONNECT_BACKOFF_MS
        .iter()
        .copied()
        .map(Duration::from_millis)
        .collect()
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

/// Sanitized stdio MCP JSON-RPC 2.0 server backed by a lazy/auto-reconnecting [`RpcClient`].
pub struct McpServer<S = UnixStream> {
    rpc: Option<RpcClient<S>>,
    connector: Option<ConnectFn<S>>,
    initialized: bool,
    ever_connected: bool,
    saw_offline_failure: bool,
    pending_list_changed: bool,
    pending_hub_draining_ms: Option<u64>,
    security_halted: bool,
    retry_delays: Vec<Duration>,
    sleep_fn: SleepFn,
}

impl McpServer<UnixStream> {
    /// Creates a lazy, auto-reconnecting MCP server targeting the default resolved `owod.sock`.
    ///
    /// Does not dial `owod.sock` at construction so `initialize` and `ping` succeed even while
    /// `owod` is booting or restarting.
    #[must_use]
    pub fn connect_lazy() -> Self {
        Self::with_connector(RpcClient::connect_default)
    }

    /// Creates a lazy, auto-reconnecting MCP server targeting `path` with an explicit
    /// [`PeerAuthPolicy`].
    #[must_use]
    pub fn connect_lazy_with_policy(
        path: PathBuf,
        timeout: Duration,
        policy: PeerAuthPolicy,
    ) -> Self {
        Self::with_connector(move || RpcClient::connect_with_policy(&path, timeout, &policy))
    }
}

impl<S: Read + Write> McpServer<S> {
    /// Creates a new MCP server over an already-connected `owod.sock` [`RpcClient`].
    #[must_use]
    pub fn new(rpc: RpcClient<S>) -> Self {
        Self {
            rpc: Some(rpc),
            connector: None,
            initialized: true,
            ever_connected: true,
            saw_offline_failure: false,
            pending_list_changed: false,
            pending_hub_draining_ms: None,
            security_halted: false,
            retry_delays: default_retry_delays(),
            sleep_fn: Box::new(std::thread::sleep),
        }
    }

    /// Creates a lazy, auto-reconnecting MCP server backed by a custom connector closure.
    #[must_use]
    pub fn with_connector<F>(connector: F) -> Self
    where
        F: FnMut() -> Result<RpcClient<S>, RpcError> + 'static,
    {
        Self {
            rpc: None,
            connector: Some(Box::new(connector)),
            initialized: false,
            ever_connected: false,
            saw_offline_failure: false,
            pending_list_changed: false,
            pending_hub_draining_ms: None,
            security_halted: false,
            retry_delays: default_retry_delays(),
            sleep_fn: Box::new(std::thread::sleep),
        }
    }

    /// Overrides the bounded retry backoff schedule and sleep hook (primarily for deterministic
    /// tests).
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

    fn connect_once(&mut self) -> Result<(), RpcError> {
        let Some(connector) = self.connector.as_mut() else {
            return Err(RpcError::Protocol(
                "MCP server has no active owod connection or reconnect connector".to_owned(),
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
        // `McpServer::with_rpc` owns the bounded retry budget and injectable sleep hook.
        client.set_retry_boot_reconciling(false);

        // Best-effort subscribe for live registry/plugin-config notifications; tolerate peers that
        // do not expose `events.subscribe` (e.g., minimal mocks pushing `registry.changed` directly).
        match client.subscribe_events(MCP_CATALOG_EVENT_TOPICS) {
            Ok(()) => {}
            Err(RpcError::Ctl(CtlError::Remote(ref err)))
                if matches!(err.code, ErrorCode::MethodNotFound | ErrorCode::InvalidParams) => {}
            Err(err) => {
                if is_security_rpc_error(&err) {
                    self.security_halted = true;
                }
                return Err(err);
            }
        }

        if client.take_catalog_changed() || self.ever_connected || self.saw_offline_failure {
            self.pending_list_changed = true;
        }
        if let Some(drain_ms) = client.take_hub_draining_ms() {
            self.pending_hub_draining_ms = Some(drain_ms);
        }
        let _ = client.drain_notifications();
        self.ever_connected = true;
        self.saw_offline_failure = false;
        self.security_halted = false;
        self.rpc = Some(client);
        Ok(())
    }

    fn harvest_rpc_flags(&mut self) {
        let Some(rpc) = self.rpc.as_mut() else {
            return;
        };
        if rpc.take_catalog_changed() {
            self.pending_list_changed = true;
        }
        if let Some(drain_ms) = rpc.take_hub_draining_ms() {
            self.pending_hub_draining_ms = Some(drain_ms);
        }
        let _ = rpc.drain_notifications();
    }

    fn with_rpc<T, F>(&mut self, policy: RetryPolicy, mut op: F) -> Result<T, RpcError>
    where
        F: FnMut(&mut RpcClient<S>) -> Result<T, RpcError>,
    {
        let max_attempts = if self.connector.is_some() {
            1usize.saturating_add(self.retry_delays.len())
        } else {
            1
        };

        for attempt in 0..max_attempts {
            if self.connector.is_some()
                && (self.pending_hub_draining_ms.is_some()
                    || self.rpc.as_ref().is_some_and(RpcClient::is_poisoned))
            {
                self.rpc = None;
            }

            if self.rpc.is_none() {
                if let Err(err) = self.connect_once() {
                    let can_retry = self.connector.is_some()
                        && is_retryable_connect_error(&err)
                        && attempt + 1 < max_attempts;
                    if !can_retry {
                        if !is_security_rpc_error(&err) {
                            self.saw_offline_failure = true;
                        }
                        return Err(err);
                    }
                    let wait = boot_reconciling_rpc_delay(&err)
                        .or_else(|| self.pending_hub_draining_ms.take().map(Duration::from_millis))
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
                    "MCP server has no active owod connection".to_owned(),
                ));
            };
            let outcome = op(rpc);
            let pre_exec = rpc.last_error_was_pre_exec();
            let poisoned = rpc.is_poisoned();
            self.harvest_rpc_flags();
            let draining = self.pending_hub_draining_ms.is_some();

            match outcome {
                Ok(val) => {
                    if self.connector.is_some() && (draining || poisoned) {
                        self.rpc = None;
                    }
                    return Ok(val);
                }
                Err(err) => {
                    if self.connector.is_none() {
                        return Err(err);
                    }
                    if is_security_rpc_error(&err) {
                        self.security_halted = true;
                        self.rpc = None;
                        return Err(err);
                    }
                    // Never blindly replay a timed-out call (`PROG-104`), but drop the poisoned
                    // stream so the next call recovers cleanly instead of staying wedged.
                    if is_timeout_rpc_error(&err) {
                        self.rpc = None;
                        return Err(err);
                    }
                    let policy_allows =
                        matches!(policy, RetryPolicy::Idempotent) || pre_exec;
                    let can_retry = policy_allows
                        && is_retryable_call_error(&err)
                        && attempt + 1 < max_attempts;
                    if !can_retry {
                        if poisoned || draining || is_hub_draining_rpc_error(&err) {
                            self.rpc = None;
                        }
                        if self.rpc.is_none() && is_retryable_connect_error(&err) {
                            self.saw_offline_failure = true;
                        }
                        return Err(err);
                    }
                    let boot_delay = boot_reconciling_rpc_delay(&err);
                    let draining_delay =
                        self.pending_hub_draining_ms.take().map(Duration::from_millis);
                    if boot_delay.is_none()
                        || poisoned
                        || draining
                        || is_hub_draining_rpc_error(&err)
                    {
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
            "exhausted MCP reconnect retry budget".to_owned(),
        ))
    }

    fn flush_list_changed<W: Write>(&mut self, writer: &mut W) -> Result<(), RpcError> {
        self.harvest_rpc_flags();
        if self.initialized && std::mem::replace(&mut self.pending_list_changed, false) {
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
        self.with_rpc(RetryPolicy::Idempotent, |rpc| {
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
        if FORBIDDEN_MCP_TOOLS.contains(&tool_name) {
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

        if let Some(action @ ("discover" | "state")) = tool_name.strip_prefix("owo_") {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::Idempotent, |rpc| {
                    crate::control::read(rpc, action, arguments.clone())
                }),
            );
        }
        if tool_name == "owo_config_get" {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::Idempotent, |rpc| {
                    handle_mcp_config_get(rpc, arguments.clone())
                }),
            );
        }
        if tool_name == "owo_config_set" {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::AtMostOnce, |rpc| {
                    handle_mcp_config_set(rpc, arguments.clone(), approval_token.clone())
                }),
            );
        }
        if tool_name == "owo_log_query" {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::Idempotent, |rpc| {
                    rpc.log_query(arguments.clone())
                }),
            );
        }
        if tool_name == "owo_log_emit" {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::AtMostOnce, |rpc| {
                    rpc.log_emit(arguments.clone())
                }),
            );
        }
        if tool_name == "owo_service_list" {
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::Idempotent, |rpc| {
                    handle_mcp_service_list(rpc, arguments.clone())
                }),
            );
        }
        if tool_name == "owo_service_start" {
            let service_id = match parse_mcp_service_start_id(&arguments) {
                Ok(id) => id,
                Err(err) => return format_mcp_call_outcome(req_id, Err(err)),
            };
            let trusted = match self.with_rpc(RetryPolicy::Idempotent, |rpc| {
                let discovered = match rpc.service_discover(Some(&service_id), true) {
                    Ok(result) => result,
                    Err(RpcError::Ctl(owo_ctl::CtlError::Remote(err)))
                        if err.code == owo_ctl::ErrorCode::MethodNotFound =>
                    {
                        owo_ctl::AbilitiesGetResult {
                            products: Vec::new(),
                        }
                    }
                    Err(err) => return Err(err),
                };
                if discovered.products.iter().any(|product| {
                    product.service_id == service_id && !is_third_party_plugin(product)
                }) {
                    return Ok(true);
                }
                if discovered
                    .products
                    .iter()
                    .any(|product| product.service_id == service_id)
                {
                    return Ok(false);
                }
                let listed = rpc.service_component_list(true)?;
                if let Some(component) = listed
                    .components
                    .iter()
                    .find(|component| component.service_id == service_id)
                {
                    return Ok(component.kernel_trust == owo_ctl::KernelTrust::FirstParty);
                }
                // Unknown reserved IDs skip the plugin-enable gate so `service.start` can
                // fail closed as an unknown component. Unknown non-reserved IDs stay gated.
                Ok(is_first_party_service_id(&service_id))
            }) {
                Ok(flag) => flag,
                Err(err) => return json_rpc_error(req_id, -32000, &err.format_three_part()),
            };
            if !trusted {
                let enabled = match self.with_rpc(RetryPolicy::Idempotent, visible_plugins_retryable)
                {
                    Ok(set) => set,
                    Err(err) => return json_rpc_error(req_id, -32000, &err.format_three_part()),
                };
                if !enabled.contains(&service_id) {
                    return json_rpc_error(
                        req_id,
                        -32001,
                        &format!(
                            "third-party plugin '{service_id}' is disabled; run 'owo plugin enable {service_id}' to opt in"
                        ),
                    );
                }
            }
            return format_mcp_call_outcome(
                req_id,
                self.with_rpc(RetryPolicy::AtMostOnce, |rpc| {
                    rpc.service_start(&service_id)
                }),
            );
        }

        let catalog = match self.list_tools() {
            Ok(c) => c,
            Err(err) => return json_rpc_error(req_id, -32000, &err.format_three_part()),
        };

        let entry = if let Some(entry) = catalog.find_tool(tool_name) {
            entry
        } else if let Some(disabled_id) = catalog.disabled_plugin_for_tool(tool_name) {
            return json_rpc_error(
                req_id,
                -32001,
                &format!(
                    "third-party plugin '{disabled_id}' is disabled; run 'owo plugin enable {disabled_id}' to opt in"
                ),
            );
        } else {
            return json_rpc_error(
                req_id,
                -32602,
                &format!("unknown or disabled MCP tool '{tool_name}'"),
            );
        };

        let call = ServiceCallParams {
            service_id: entry.service_id.clone(),
            action: entry.action.clone(),
            arguments,
            timeout_ms: Some(15_000),
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token,
        };

        format_mcp_call_outcome(
            req_id,
            self.with_rpc(RetryPolicy::AtMostOnce, |rpc| rpc.service_call(&call)),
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
        let mut next_idle_reconnect =
            if self.rpc.is_none() && self.connector.is_some() && !self.security_halted {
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
                if self.rpc.is_some() {
                    idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                    next_idle_reconnect = None;
                } else if self.connector.is_some() && !self.security_halted {
                    let delay_ms = self
                        .pending_hub_draining_ms
                        .take()
                        .unwrap_or(idle_reconnect_delay_ms);
                    next_idle_reconnect.get_or_insert_with(|| {
                        Instant::now() + Duration::from_millis(delay_ms)
                    });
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
                self.rpc.as_ref().and_then(RpcClient::raw_fd)
            };

            let timeout_ms = if sock_fd.is_some() {
                POLL_TIMEOUT_INFINITE_MS
            } else if self.rpc.is_none() && self.connector.is_some() && !self.security_halted {
                match next_idle_reconnect {
                    Some(due) => duration_to_poll_timeout_ms(
                        due.saturating_duration_since(Instant::now()),
                    ),
                    None => POLL_TIMEOUT_INFINITE_MS,
                }
            } else {
                POLL_TIMEOUT_INFINITE_MS
            };

            let ready =
                fd_mux::poll_stdin_and_optional_sock(stdin_fd, sock_fd, timeout_ms).map_err(
                    |source| {
                        RpcError::Ctl(CtlError::Io {
                            context: "poll MCP stdio and owod.sock".to_owned(),
                            source,
                        })
                    },
                )?;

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
                let poll_outcome = match self.rpc.as_mut() {
                    Some(rpc) => rpc.poll_incoming_envelope(),
                    None => Ok(()),
                };
                self.harvest_rpc_flags();
                let draining_ms = self.pending_hub_draining_ms.take();
                if poll_outcome.is_err() || draining_ms.is_some() {
                    if self.connector.is_some() {
                        self.rpc = None;
                        idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                        let delay_ms = draining_ms.unwrap_or(idle_reconnect_delay_ms);
                        next_idle_reconnect =
                            Some(Instant::now() + Duration::from_millis(delay_ms));
                    } else if poll_outcome.is_err() {
                        sock_poll_dead = true;
                    }
                }
                self.flush_list_changed(&mut writer)?;
            }

            if !ready.stdin_ready
                && !ready.sock_ready
                && self.rpc.is_none()
                && self.connector.is_some()
                && !self.security_halted
                && next_idle_reconnect.is_some_and(|due| Instant::now() >= due)
            {
                match self.connect_once() {
                    Ok(()) => {
                        idle_reconnect_delay_ms = IDLE_RECONNECT_INITIAL_MS;
                        if let Some(drain_ms) = self.pending_hub_draining_ms.take() {
                            self.rpc = None;
                            next_idle_reconnect =
                                Some(Instant::now() + Duration::from_millis(drain_ms));
                        } else {
                            next_idle_reconnect = None;
                        }
                        self.flush_list_changed(&mut writer)?;
                    }
                    Err(_) => {
                        if self.security_halted {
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

fn handle_mcp_service_list<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut include_stopped = true;
    for (k, v) in arguments {
        if k != "include_stopped" {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected argument '{k}' for owo_service_list"
            )));
        }
        let Some(flag) = v.as_bool() else {
            return Err(RpcError::InvalidArgument(
                "owo_service_list 'include_stopped' must be a boolean".to_owned(),
            ));
        };
        include_stopped = flag;
    }
    let mut list = rpc.service_component_list(include_stopped)?;
    let enabled = visible_plugins_retryable(rpc)?;
    let trusted_ids: BTreeSet<String> = match rpc.service_discover(None, true) {
        Ok(result) => result
            .products
            .into_iter()
            .filter(|product| !is_third_party_plugin(product))
            .map(|product| product.service_id)
            .collect(),
        Err(_) => BTreeSet::new(),
    };
    list.components.retain(|c| {
        trusted_ids.contains(&c.service_id)
            || c.kernel_trust == owo_ctl::KernelTrust::FirstParty
            || is_first_party_service_id(&c.service_id)
            || enabled.contains(&c.service_id)
    });
    match serde_json::to_value(&list) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(RpcError::Protocol(
            "service.component.list did not serialize to a JSON object".to_owned(),
        )),
        Err(err) => Err(RpcError::Protocol(format!(
            "serialize owo_service_list response: {err}"
        ))),
    }
}

fn parse_mcp_service_start_id(arguments: &Map<String, Value>) -> Result<String, RpcError> {
    let mut service_id: Option<String> = None;
    for (k, v) in arguments {
        if k != "service_id" {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected argument '{k}' for owo_service_start"
            )));
        }
        let Some(s) = v.as_str() else {
            return Err(RpcError::InvalidArgument(
                "owo_service_start 'service_id' must be a string".to_owned(),
            ));
        };
        service_id = Some(s.to_owned());
    }
    let id = service_id.ok_or_else(|| {
        RpcError::InvalidArgument("owo_service_start requires string 'service_id'".to_owned())
    })?;
    if !is_valid_service_id(&id) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid service_id '{id}' (expected lowercase letters, digits, or '-')"
        )));
    }
    Ok(id)
}

fn handle_mcp_config_get<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    arguments: Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut key: Option<String> = None;
    for (k, v) in arguments {
        if k != "key" {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected argument '{k}' for owo_config_get"
            )));
        }
        let Some(s) = v.as_str() else {
            return Err(RpcError::InvalidArgument(
                "owo_config_get 'key' must be a string".to_owned(),
            ));
        };
        key = Some(s.to_owned());
    }
    rpc.config_get(key.as_deref())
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

fn handle_mcp_config_set<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    arguments: Map<String, Value>,
    approval_token: Option<String>,
) -> Result<Map<String, Value>, RpcError> {
    let mut raw_entries: Option<Vec<Value>> = None;
    let mut expected_rev: Option<u64> = None;
    let mut dry_run = false;

    for (k, v) in arguments {
        match k.as_str() {
            "entries" => {
                let Value::Array(items) = v else {
                    return Err(RpcError::InvalidArgument(
                        "owo_config_set 'entries' must be an array of {key, value} objects"
                            .to_owned(),
                    ));
                };
                raw_entries = Some(items);
            }
            "expected_rev" => {
                let Some(rev) = v.as_u64() else {
                    return Err(RpcError::InvalidArgument(
                        "owo_config_set 'expected_rev' must be a non-negative integer".to_owned(),
                    ));
                };
                expected_rev = Some(rev);
            }
            "dry_run" => {
                let Some(flag) = v.as_bool() else {
                    return Err(RpcError::InvalidArgument(
                        "owo_config_set 'dry_run' must be a boolean".to_owned(),
                    ));
                };
                dry_run = flag;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unexpected argument '{other}' for owo_config_set"
                )));
            }
        }
    }

    let items = raw_entries.ok_or_else(|| {
        RpcError::InvalidArgument("owo_config_set requires an 'entries' array".to_owned())
    })?;
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(mut obj) = item else {
            return Err(RpcError::InvalidArgument(
                "each owo_config_set entry must be a JSON object with 'key' and 'value'".to_owned(),
            ));
        };
        let Some(Value::String(key)) = obj.remove("key") else {
            return Err(RpcError::InvalidArgument(
                "each owo_config_set entry requires string 'key'".to_owned(),
            ));
        };
        let Some(value) = obj.remove("value") else {
            return Err(RpcError::InvalidArgument(format!(
                "owo_config_set entry '{key}' requires 'value'"
            )));
        };
        if let Some(extra_key) = obj.keys().next() {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected field '{extra_key}' in owo_config_set entry '{key}'"
            )));
        }
        entries.push(ConfigSetEntry {
            key,
            value,
            extra: Map::new(),
        });
    }

    rpc.config_set(entries, expected_rev, dry_run, approval_token)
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
                let data = remote
                    .data
                    .as_ref()
                    .map_or(Value::Null, |m| {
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
    fn format_mcp_call_outcome_emits_structured_content_for_remote_errors_and_sanitizes_approval_id()
    {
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
        smuggled_data.insert(
            "nested".into(),
            json!({ "inner\u{200B}": "ok\u{202E}" }),
        );
        let smuggled_err = ErrorObject::new(ErrorCode::ApprovalRequired, "check data")
            .with_approval_id("apr_0123456789abcdef")
            .with_data(smuggled_data);
        let smuggled_resp =
            format_mcp_call_outcome(json!(10), Err(RpcError::Ctl(CtlError::Remote(smuggled_err))));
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
        trusted.abilities.extra.insert(
            "first_party".into(),
            serde_json::Value::Bool(true),
        );
        trusted
            .abilities
            .extra
            .insert("trust".into(), serde_json::Value::String("first_party".into()));
        assert!(
            is_third_party_plugin(&trusted),
            "self-asserted first_party/trust flags never grant MCP trust"
        );
        assert!(!is_first_party_service_id("third-party-bot"));
        assert!(is_first_party_service_id("owod"));
    }
}
