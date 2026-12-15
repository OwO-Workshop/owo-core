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
use std::io::{BufRead, Read, Write};

use owo_ctl::{
    is_reserved_owo_service_id, is_valid_command_name, is_valid_config_key, is_valid_service_id,
    strip_ansi, ConfigSetEntry, ProductAbilitiesRecord, ServiceCallParams, MAX_FRAME_BYTES,
};
use serde_json::{json, Map, Value};

use crate::rpc_client::{RpcClient, RpcError};

/// MCP JSON-RPC protocol revision advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum Unicode scalar values retained in any MCP tool description.
pub const MAX_MCP_DESCRIPTION_CHARS: usize = 512;

/// Maximum Unicode scalar values retained in any string or key inside an MCP `inputSchema`.
pub const MAX_MCP_SCHEMA_STRING_CHARS: usize = 256;

/// Maximum JSON recursion depth allowed when sanitizing `inputSchema`.
pub const MAX_MCP_SCHEMA_DEPTH: usize = 32;

/// Known first-party OwO Line v2 core service IDs (in addition to `owo`, `owod`, `owo-*`).
pub const FIRST_PARTY_SERVICE_IDS: &[&str] = &[
    "auth", "authd", "buddy", "config", "control", "harness", "hw", "log", "macros", "mux", "ptyd",
    "session", "speak", "state", "stats", "updater",
];

/// Returns `true` when `record` must be treated as an untrusted third-party plugin.
///
/// Explicit untrusted flags (`third_party: true`, `first_party: false`, or
/// `trust: "third_party" | "untrusted"`) always escalate a service to untrusted; a third-party
/// service ID can NEVER self-downgrade to first-party.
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
    !(is_reserved_owo_service_id(&record.service_id)
        || FIRST_PARTY_SERVICE_IDS.contains(&record.service_id.as_str()))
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

/// Sanitized MCP tool registration entry ready for `tools/list` and `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolEntry {
    pub name: String,
    pub service_id: String,
    pub action: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    pub output_schema: Option<Map<String, Value>>,
    pub is_third_party: bool,
}

impl McpToolEntry {
    /// Serializes this entry into the MCP `Tool` JSON object with optional owner-declared `outputSchema`.
    #[must_use]
    pub fn to_mcp_tool_json(&self) -> Value {
        let mut tool = json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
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

/// Builds a sanitized, policy-gated [`McpCatalog`] from `service.discover` output and the set of
/// explicitly enabled third-party plugins.
#[must_use]
pub fn build_mcp_catalog(
    products: &[ProductAbilitiesRecord],
    enabled_plugins: &BTreeSet<String>,
) -> McpCatalog {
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
            // Discovery must agree with tools/call when a product claims a kernel route.
            if matches!(
                tool_name.as_str(),
                "owo_config_get" | "owo_config_set" | "owo_log_query" | "owo_log_emit"
            ) {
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
                            "description": "Dotted config key (e.g. display.mode)."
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
                "enum": ["pty_in", "pty_out", "state", "rpc", "event", "error"],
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
                "enum": ["pty_in", "pty_out", "state", "rpc", "event", "error"],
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

    vec![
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
            is_third_party: false,
        },
    ]
}

/// Sanitized stdio MCP JSON-RPC 2.0 server backed by [`RpcClient`].
pub struct McpServer<S> {
    rpc: RpcClient<S>,
}

impl<S: Read + Write> McpServer<S> {
    /// Creates a new MCP server over an already-connected `owod.sock` [`RpcClient`].
    #[must_use]
    pub fn new(rpc: RpcClient<S>) -> Self {
        Self { rpc }
    }

    /// Queries `service.discover` and `config.get` (`plugins.enabled`) and builds the sanitized
    /// MCP tool catalog, including built-in first-party `owod` kernel tools (`owo_config_get`,
    /// `owo_config_set`, `owo_discover`, `owo_state`, `owo_log_query`, and `owo_log_emit`). Fails
    /// closed on config lookup errors (zero third-party plugins exposed when opt-in state cannot be
    /// read).
    pub fn list_tools(&mut self) -> Result<McpCatalog, RpcError> {
        let discovered = self.rpc.service_discover(None, false)?;
        let enabled = visible_plugins(&mut self.rpc);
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
            "initialize" => Some(json_rpc_ok(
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
            )),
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

        if let Some(action @ ("discover" | "state")) = tool_name.strip_prefix("owo_") {
            return format_mcp_call_outcome(
                req_id,
                crate::control::read(&mut self.rpc, action, arguments),
            );
        }
        if tool_name == "owo_config_get" {
            return format_mcp_call_outcome(
                req_id,
                handle_mcp_config_get(&mut self.rpc, arguments),
            );
        }
        if tool_name == "owo_config_set" {
            return format_mcp_call_outcome(
                req_id,
                handle_mcp_config_set(&mut self.rpc, arguments),
            );
        }
        if tool_name == "owo_log_query" {
            return format_mcp_call_outcome(req_id, self.rpc.log_query(arguments));
        }
        if tool_name == "owo_log_emit" {
            return format_mcp_call_outcome(req_id, self.rpc.log_emit(arguments));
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
            approval_token: None,
        };

        format_mcp_call_outcome(req_id, self.rpc.service_call(&call))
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
                    RpcError::Ctl(owo_ctl::CtlError::Io {
                        context: "read MCP stdio input".to_owned(),
                        source,
                    })
                })?;
            if bytes_read == 0 {
                break;
            }
            if bytes_read > MAX_FRAME_BYTES {
                return Err(RpcError::Protocol(format!(
                    "stdio JSON-RPC line exceeded maximum {MAX_FRAME_BYTES} bytes"
                )));
            }
            let line = std::str::from_utf8(&raw_buf).map_err(|err| {
                RpcError::Protocol(format!("invalid UTF-8 on MCP stdio input: {err}"))
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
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
                write_json_line(&mut writer, &resp)?;
            }

            let saw_registry_change = self
                .rpc
                .drain_notifications()
                .iter()
                .any(|method| method == "registry.changed");
            if saw_registry_change {
                let notify = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed"
                });
                write_json_line(&mut writer, &notify)?;
            }
        }
        Ok(())
    }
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
        if !is_valid_config_key(s) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid config key '{s}'"
            )));
        }
        key = Some(s.to_owned());
    }
    rpc.config_get(key.as_deref())
}

fn handle_mcp_config_set<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    arguments: Map<String, Value>,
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

    rpc.config_set(entries, expected_rev, dry_run)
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
        Err(err) => json_rpc_ok(
            req_id,
            json!({
                "content": [{ "type": "text", "text": err.format_three_part() }],
                "isError": true,
            }),
        ),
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
