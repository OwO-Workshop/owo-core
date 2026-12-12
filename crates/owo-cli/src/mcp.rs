//! Sanitized stdio MCP server (`owo mcp`) over `owod.sock`.
//!
//! Enforces:
//! - Tool names `owo_<svc>_<act>` (cross-service spoofing rejected fail-closed).
//! - Stripping ANSI escapes, control characters, bidirectional (bidi) Unicode characters,
//!   zero-width/line-separator characters, and Unicode Tag smuggling characters from all
//!   descriptions and recursively across `inputSchema` keys/values.
//! - Hard char-length caps on descriptions (`512`) and schema strings (`256`), plus depth caps.
//! - Mandatory `[untrusted plugin <id>] ` prefix on third-party plugin tool descriptions.
//! - Fail-closed gating of third-party plugins in both `tools/list` and `tools/call` until
//!   explicitly enabled via `owo plugin enable <id>` (`plugins.<id>.enabled == true`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Write};

use owo_ctl::{
    MAX_FRAME_BYTES, ProductAbilitiesRecord, ServiceCallParams, is_reserved_owo_service_id,
    is_valid_service_id, strip_ansi,
};
use serde_json::{Map, Value, json};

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
    "auth", "authd", "buddy", "config", "control", "harness", "hw", "log", "macros", "mux",
    "ptyd", "session", "speak", "state", "stats",
];

/// Returns `true` when `record` must be treated as an untrusted third-party plugin.
///
/// Explicit `third_party: true` or `trust: "third_party" | "untrusted"` metadata always escalates
/// a service to third-party; a third-party service ID can NEVER self-downgrade to first-party.
#[must_use]
pub fn is_third_party_plugin(record: &ProductAbilitiesRecord) -> bool {
    if record.abilities.extra.get("third_party") == Some(&Value::Bool(true)) {
        return true;
    }
    if matches!(
        record
            .abilities
            .extra
            .get("trust")
            .and_then(Value::as_str),
        Some("third_party" | "untrusted")
    ) {
        return true;
    }
    !(is_reserved_owo_service_id(&record.service_id)
        || FIRST_PARTY_SERVICE_IDS.contains(&record.service_id.as_str()))
}

/// Returns `true` for any control, bidirectional (bidi) Unicode, zero-width, line-separator, or
/// Unicode Tag character that MUST be stripped from MCP tool metadata and schemas.
#[must_use]
pub fn is_forbidden_mcp_char(c: char) -> bool {
    if c.is_control() {
        return true;
    }
    matches!(
        c,
        '\u{061C}'                   // Arabic Letter Mark (bidi)
        | '\u{200B}'..='\u{200F}'    // ZWSP/ZWNJ/ZWJ + LRM/RLM (bidi)
        | '\u{2028}'..='\u{202E}'    // Line/Para separators + LRE/RLE/PDF/LRO/RLO (bidi)
        | '\u{2066}'..='\u{2069}'    // LRI/RLI/FSI/PDI (bidi isolates)
        | '\u{FEFF}'                 // BOM / ZWNBSP
        | '\u{E0000}'..='\u{E007F}'  // Unicode Tags block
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
/// and string values, capping string lengths to [`MAX_MCP_SCHEMA_STRING_CHARS`], and bounding
/// recursion depth to [`MAX_MCP_SCHEMA_DEPTH`].
#[must_use]
pub fn sanitize_mcp_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut sanitized = sanitize_schema_map(schema, MAX_MCP_SCHEMA_DEPTH);
    if !sanitized.contains_key("type") {
        sanitized.insert("type".to_owned(), Value::String("object".to_owned()));
    }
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
        out.insert(clean_key, sanitize_schema_value(v, depth_remaining));
    }
    out
}

/// Derives `(owo_<svc>_<act>, <act>)` when `command_name` belongs to `service_id` and both
/// identifiers satisfy OwO v2 syntax rules. Rejects cross-service spoofing fail-closed.
#[must_use]
pub fn mcp_tool_name(service_id: &str, command_name: &str) -> Option<(String, String)> {
    if !is_valid_service_id(service_id) {
        return None;
    }
    let rest = command_name.strip_prefix(service_id)?.strip_prefix('.')?;
    if !is_valid_mcp_action(rest) {
        return None;
    }
    Some((format!("owo_{service_id}_{rest}"), rest.to_owned()))
}

fn is_valid_mcp_action(action: &str) -> bool {
    let bytes = action.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Sanitized MCP tool registration entry ready for `tools/list` and `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolEntry {
    pub name: String,
    pub service_id: String,
    pub action: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    pub is_third_party: bool,
}

impl McpToolEntry {
    /// Serializes this entry into the MCP `Tool` JSON object (`name`, `description`, `inputSchema`).
    #[must_use]
    pub fn to_mcp_tool_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": Value::Object(self.input_schema.clone()),
        })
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
        let tools: Vec<Value> = self.tools.iter().map(McpToolEntry::to_mcp_tool_json).collect();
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
            by_name.entry(tool_name.clone()).or_insert_with(|| McpToolEntry {
                name: tool_name,
                service_id: product.service_id.clone(),
                action,
                description: format_mcp_description(
                    &product.service_id,
                    &cmd.description,
                    third_party,
                ),
                input_schema: sanitize_mcp_schema(&cmd.input_schema),
                is_third_party: third_party,
            });
        }
    }

    McpCatalog {
        tools: by_name.into_values().collect(),
        blocked_plugins,
    }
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

    /// Returns mutable access to the underlying RPC client.
    pub fn rpc_mut(&mut self) -> &mut RpcClient<S> {
        &mut self.rpc
    }

    /// Queries `service.discover` and `config.get` (`plugins.<id>.enabled`) and builds the
    /// sanitized MCP tool catalog. Fails closed on config lookup errors (zero third-party plugins
    /// exposed if opt-in state cannot be read).
    pub fn list_tools(&mut self) -> Result<McpCatalog, RpcError> {
        let discovered = self.rpc.service_discover(None, false)?;
        let enabled = self.rpc.get_enabled_plugins().unwrap_or_default();
        Ok(build_mcp_catalog(&discovered.products, &enabled))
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

        let catalog = match self.list_tools() {
            Ok(c) => c,
            Err(err) => return json_rpc_error(req_id, -32000, &err.format_three_part()),
        };

        if let Some(disabled_id) = catalog.disabled_plugin_for_tool(tool_name) {
            return json_rpc_error(
                req_id,
                -32001,
                &format!(
                    "third-party plugin '{disabled_id}' is disabled; run 'owo plugin enable {disabled_id}' to opt in"
                ),
            );
        }

        let Some(entry) = catalog.find_tool(tool_name) else {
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

        match self.rpc.service_call(&call) {
            Ok(result_map) => {
                let text = serde_json::to_string(&Value::Object(result_map))
                    .unwrap_or_else(|_| "{}".to_owned());
                json_rpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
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

    /// Runs the line-delimited JSON-RPC 2.0 stdio loop until EOF, emitting
    /// `notifications/tools/list_changed` whenever `owod` reports `registry.changed`.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> Result<(), RpcError> {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = read_bounded_line(&mut reader, &mut line, MAX_FRAME_BYTES)?;
            if bytes_read == 0 {
                break;
            }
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
                .any(|n| n.method == "registry.changed");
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

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> Result<usize, RpcError> {
    let mut raw = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .map_err(|source| {
                RpcError::Ctl(owo_ctl::CtlError::Io {
                    context: "read MCP stdio input".to_owned(),
                    source,
                })
            })?;
        if available.is_empty() {
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(RpcError::Protocol(format!(
                    "stdio JSON-RPC line exceeded maximum {max_bytes} bytes"
                )));
            }
            raw.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            break;
        }
        let len = available.len();
        if total.saturating_add(len) > max_bytes {
            return Err(RpcError::Protocol(format!(
                "stdio JSON-RPC line exceeded maximum {max_bytes} bytes"
            )));
        }
        raw.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }

    if total == 0 {
        return Ok(0);
    }
    let decoded = String::from_utf8(raw)
        .map_err(|err| RpcError::Protocol(format!("invalid UTF-8 on MCP stdio input: {err}")))?;
    buf.push_str(&decoded);
    Ok(total)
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
