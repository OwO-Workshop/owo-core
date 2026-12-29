//! Shared CLI and MCP kernel operations layer (`discover`, `state`, `config`, `service`, `log`)
//! and unified dynamic `service.call` cold-start dispatch over [`ControlSession`].

use std::collections::BTreeSet;
use std::io::{Read, Write};

use owo_ctl::{
    is_valid_config_key, is_valid_service_id, is_valid_state_key, AbilitiesGetResult,
    ComponentInfo, ComponentState, ConfigSetEntry, ConfigSetParams, CtlError, ErrorCode,
    KernelTrust, ProductAbilitiesRecord, ServiceCallParams, StateGetParams, StateGetResult,
};
use serde_json::{json, Map, Value};

use crate::mcp::{
    build_mcp_catalog, format_mcp_description, is_first_party_service_id, is_third_party_plugin,
    object_schema, sanitize_mcp_schema, visible_plugins_retryable, McpToolAnnotations,
    McpToolEntry,
};
use crate::rpc_client::{
    is_valid_dynamic_action, resolve_dynamic_action, validate_cli_approval_token, ControlSession,
    RetryPolicy, RpcClient, RpcError,
};

/// Caller surface controlling visibility and security boundaries in shared operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerSurface {
    /// Local `owo` CLI caller.
    Cli,
    /// Coding-agent `owo mcp` caller: gates disabled third-party plugins fail-closed and forbids
    /// CLI-only raw-secret tools (`auth.key`, `auth.exec` per `CHARTER.md` §10.6).
    Mcp,
}

/// Allowed `owo-log` event kinds (`pty_in` is absent: PTY input is never logged, #314).
pub const VALID_LOG_KINDS: &[&str] = &["pty_out", "state", "rpc", "event", "error"];

/// Allowed `owo-log` severity levels shared by CLI validation and MCP tool schemas.
pub const VALID_LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error", "off"];

/// Inclusive upper bound on `log.query` `limit`.
pub const MAX_LOG_QUERY_LIMIT: usize = 1_000;

/// Maximum `service` field length accepted by `owod` `log.emit`.
const MAX_LOG_SERVICE_LEN: usize = 64;

/// Local CLI-only raw-secret `(service_id, action)` pairs forbidden over `owo mcp` (`CHARTER.md` §10.6).
pub(crate) fn is_forbidden_mcp_action(service_id: &str, action: &str) -> bool {
    service_id == "auth" && matches!(action, "key" | "exec")
}

/// Returns `true` when an MCP tool name corresponds to a CLI-only raw-secret command forbidden
/// over `owo mcp` (`CHARTER.md` §10.6).
pub(crate) fn is_forbidden_mcp_tool(tool_name: &str) -> bool {
    tool_name
        .strip_prefix("owo_")
        .and_then(|rest| rest.split_once('_'))
        .is_some_and(|(svc, act)| is_forbidden_mcp_action(svc, act))
}

/// Validates a canonical `owo-log` event kind (rejecting `pty_in` and unknown kinds).
pub fn validate_log_kind(raw: &str) -> Result<String, RpcError> {
    if VALID_LOG_KINDS.contains(&raw) {
        Ok(raw.to_owned())
    } else {
        Err(RpcError::InvalidArgument(format!(
            "invalid log kind '{raw}' (expected one of: {})",
            VALID_LOG_KINDS.join(", ")
        )))
    }
}

/// Validates and lowercases a canonical `owo-log` severity level (including `"off"`).
pub fn validate_log_level(raw: &str) -> Result<String, RpcError> {
    let lower = raw.to_ascii_lowercase();
    if VALID_LOG_LEVELS.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(RpcError::InvalidArgument(format!(
            "invalid log level '{raw}' (expected one of: {})",
            VALID_LOG_LEVELS.join(", ")
        )))
    }
}

/// Validates and normalizes `log.query` JSON arguments identically for CLI and MCP.
pub fn validate_log_query_params(
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut out = Map::with_capacity(params.len());
    for (key, val) in params {
        match key.as_str() {
            "fts_query" | "service" | "session_id" | "op_id" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.query '{key}' must be a string"
                    )));
                };
                out.insert(key.clone(), Value::String(s.to_owned()));
            }
            "kind" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(
                        "log.query 'kind' must be a string".to_owned(),
                    ));
                };
                out.insert(key.clone(), Value::String(validate_log_kind(s)?));
            }
            "min_level" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(
                        "log.query 'min_level' must be a string".to_owned(),
                    ));
                };
                out.insert(key.clone(), Value::String(validate_log_level(s)?));
            }
            "since_ts_ms" | "until_ts_ms" | "since_seq" => {
                let Some(n) = val.as_u64() else {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.query '{key}' must be a non-negative integer"
                    )));
                };
                out.insert(key.clone(), Value::from(n));
            }
            "limit" => {
                let Some(n) = val.as_u64() else {
                    return Err(RpcError::InvalidArgument(
                        "log.query 'limit' must be a positive integer in 1..=1000".to_owned(),
                    ));
                };
                if n == 0 || n > MAX_LOG_QUERY_LIMIT as u64 {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.query 'limit' must be in 1..={MAX_LOG_QUERY_LIMIT}, got {n}"
                    )));
                }
                out.insert(key.clone(), Value::from(n));
            }
            "descending" => {
                let Some(b) = val.as_bool() else {
                    return Err(RpcError::InvalidArgument(
                        "log.query 'descending' must be a boolean".to_owned(),
                    ));
                };
                out.insert(key.clone(), Value::Bool(b));
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unexpected argument '{other}' for log.query"
                )));
            }
        }
    }
    Ok(out)
}

/// Validates and normalizes `log.emit` JSON arguments identically for CLI and MCP.
pub fn validate_log_emit_params(
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut out = Map::with_capacity(params.len());
    let mut has_service = false;
    let mut has_kind = false;

    for (key, val) in params {
        match key.as_str() {
            "service" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(
                        "log.emit 'service' must be a string".to_owned(),
                    ));
                };
                if s.is_empty() || s.len() > MAX_LOG_SERVICE_LEN {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.emit 'service' length must be 1..={MAX_LOG_SERVICE_LEN}"
                    )));
                }
                has_service = true;
                out.insert(key.clone(), Value::String(s.to_owned()));
            }
            "kind" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(
                        "log.emit 'kind' must be a string".to_owned(),
                    ));
                };
                has_kind = true;
                out.insert(key.clone(), Value::String(validate_log_kind(s)?));
            }
            "level" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(
                        "log.emit 'level' must be a string".to_owned(),
                    ));
                };
                out.insert(key.clone(), Value::String(validate_log_level(s)?));
            }
            "message" | "session_id" | "op_id" => {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.emit '{key}' must be a string"
                    )));
                };
                out.insert(key.clone(), Value::String(s.to_owned()));
            }
            "ts_ms" | "ts_mono_ns" => {
                let Some(n) = val.as_u64() else {
                    return Err(RpcError::InvalidArgument(format!(
                        "log.emit '{key}' must be a non-negative integer"
                    )));
                };
                out.insert(key.clone(), Value::from(n));
            }
            "payload" => {
                out.insert(key.clone(), val.clone());
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unexpected argument '{other}' for log.emit"
                )));
            }
        }
    }

    if !has_service {
        return Err(RpcError::InvalidArgument(
            "log.emit requires non-empty string 'service'".to_owned(),
        ));
    }
    if !has_kind {
        return Err(RpcError::InvalidArgument(
            "log.emit requires valid string 'kind'".to_owned(),
        ));
    }
    Ok(out)
}

/// Validated `config.get` operation request shared by CLI and MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigGetRequest {
    pub key: Option<String>,
}

/// Parses and validates `config.get` JSON arguments.
pub fn parse_config_get_map(arguments: &Map<String, Value>) -> Result<ConfigGetRequest, RpcError> {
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
    Ok(ConfigGetRequest { key })
}

/// Validated `config.set` operation request shared by CLI and MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSetRequest {
    pub entries: Vec<ConfigSetEntry>,
    pub expected_rev: Option<u64>,
    pub dry_run: bool,
    pub approval_token: Option<String>,
}

/// Parses and validates `config.set` JSON arguments offline.
pub fn parse_config_set_map(
    arguments: &Map<String, Value>,
    approval_token: Option<String>,
) -> Result<ConfigSetRequest, RpcError> {
    let mut raw_entries: Option<&Vec<Value>> = None;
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
        let Some(obj) = item.as_object() else {
            return Err(RpcError::InvalidArgument(
                "each owo_config_set entry must be a JSON object with 'key' and 'value'".to_owned(),
            ));
        };
        let Some(key) = obj.get("key").and_then(Value::as_str) else {
            return Err(RpcError::InvalidArgument(
                "each owo_config_set entry requires string 'key'".to_owned(),
            ));
        };
        let Some(value) = obj.get("value") else {
            return Err(RpcError::InvalidArgument(format!(
                "owo_config_set entry '{key}' requires 'value'"
            )));
        };
        if let Some(extra_key) = obj
            .keys()
            .find(|k| k.as_str() != "key" && k.as_str() != "value")
        {
            return Err(RpcError::InvalidArgument(format!(
                "unexpected field '{extra_key}' in owo_config_set entry '{key}'"
            )));
        }
        entries.push(ConfigSetEntry {
            key: key.to_owned(),
            value: value.clone(),
            extra: Map::new(),
        });
    }

    let req = ConfigSetRequest {
        entries,
        expected_rev,
        dry_run,
        approval_token,
    };
    validate_config_set_request(&req)?;
    Ok(req)
}

fn validate_config_set_request(req: &ConfigSetRequest) -> Result<(), RpcError> {
    if let Some(ref token) = req.approval_token {
        let _ = validate_cli_approval_token(token)?;
    }
    let check = ConfigSetParams {
        entries: req.entries.clone(),
        expected_rev: req.expected_rev,
        dry_run: req.dry_run,
        approval_token: req.approval_token.clone(),
        ..Default::default()
    };
    check.validate()?;
    Ok(())
}

/// Validated `service.list` operation request shared by CLI and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceListRequest {
    pub include_stopped: bool,
}

/// Parses and validates `service.list` JSON arguments.
pub fn parse_service_list_map(
    arguments: &Map<String, Value>,
) -> Result<ServiceListRequest, RpcError> {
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
    Ok(ServiceListRequest { include_stopped })
}

/// Validated `service.start` operation request shared by CLI and MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStartRequest {
    pub service_id: String,
}

/// Parses and validates `service.start` JSON arguments.
pub fn parse_service_start_map(
    arguments: &Map<String, Value>,
) -> Result<ServiceStartRequest, RpcError> {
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
    Ok(ServiceStartRequest { service_id: id })
}

fn tool(action: &str, description: &str, input: Value, output: Value) -> McpToolEntry {
    McpToolEntry {
        name: format!("owo_{action}"),
        service_id: "control".into(),
        action: action.into(),
        description: description.into(),
        input_schema: input.as_object().cloned().unwrap_or_default(),
        output_schema: output.as_object().cloned(),
        annotations: McpToolAnnotations::read_only(),
        is_third_party: false,
    }
}

fn discovery_tool() -> McpToolEntry {
    tool(
        "discover",
        "List available services, their actions, argument and result schemas and declared state keys.",
        json!({
            "type": "object", "additionalProperties": false,
            "properties": {"service_id": {"type": "string"}}
        }),
        json!({
            "type": "object", "required": ["version", "services"],
            "properties": {
                "version": {"type": "integer"},
                "services": {"type": "array", "items": {"type": "object"}}
            }
        }),
    )
}

fn state_tool() -> McpToolEntry {
    tool(
        "state",
        "Read a named service's published state, optionally for one key. An empty entry list means unknown.",
        json!({
            "type": "object", "required": ["service_id"], "additionalProperties": false,
            "properties": {"service_id": {"type": "string"}, "key": {"type": "string"}}
        }),
        json!({
            "type": "object", "required": ["version", "service_id", "entries"],
            "properties": {
                "version": {"type": "integer"},
                "service_id": {"type": "string"},
                "entries": {"type": "array", "items": {
                    "type": "object",
                    "required": ["service_id", "key", "payload", "updated_at_unix_ms"],
                    "properties": {
                        "service_id": {"type": "string"},
                        "key": {"type": "string"},
                        "payload": {"type": "object"},
                        "updated_at_unix_ms": {"type": "integer"}
                    }
                }}
            }
        }),
    )
}

fn schema_object(val: Value) -> Map<String, Value> {
    match val {
        Value::Object(m) => sanitize_mcp_schema(&m),
        _ => Map::new(),
    }
}

/// Returns built-in first-party MCP tools backed directly by frozen `owod` kernel primitives
/// (`config`, `log`, `service`, `discover`, `state`), generated from the same constants and
/// schemas enforced by the shared operations layer.
#[must_use]
pub fn builtin_kernel_mcp_tools() -> Vec<McpToolEntry> {
    let config_get_schema = schema_object(json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "key": {
                "type": "string",
                "description": "Optional dotted config key to read (omit to return all config entries)."
            }
        }
    }));

    let config_set_schema = schema_object(json!({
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
    }));

    let query_schema = schema_object(json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "fts_query": { "type": "string", "description": "SQLite FTS5 match expression over log fields." },
            "service": { "type": "string", "description": "Filter by emitting service_id (e.g. ptyd, owod)." },
            "session_id": { "type": "string", "description": "Filter by PTY or RPC session_id." },
            "op_id": { "type": "string", "description": "Filter by operation identifier." },
            "kind": {
                "type": "string",
                "enum": VALID_LOG_KINDS,
                "description": "Structured owo-log event kind."
            },
            "min_level": {
                "type": "string",
                "enum": VALID_LOG_LEVELS,
                "description": "Minimum log severity level."
            },
            "since_ts_ms": { "type": "integer", "description": "Inclusive lower Unix timestamp bound in milliseconds." },
            "until_ts_ms": { "type": "integer", "description": "Inclusive upper Unix timestamp bound in milliseconds." },
            "since_seq": { "type": "integer", "description": "Return records with seq strictly greater than since_seq." },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LOG_QUERY_LIMIT,
                "description": "Maximum records to return (1..=1000)."
            },
            "descending": { "type": "boolean", "description": "Return newest records first when true." }
        }
    }));

    let emit_schema = schema_object(json!({
        "type": "object",
        "required": ["service", "kind"],
        "additionalProperties": false,
        "properties": {
            "service": { "type": "string", "description": "Emitting service identifier." },
            "kind": {
                "type": "string",
                "enum": VALID_LOG_KINDS,
                "description": "Structured owo-log event kind."
            },
            "message": { "type": "string", "description": "Log message text (ANSI-stripped and secret-redacted)." },
            "session_id": { "type": "string", "description": "Optional associated session_id." },
            "op_id": { "type": "string", "description": "Optional operation identifier." },
            "level": {
                "type": "string",
                "enum": VALID_LOG_LEVELS,
                "description": "Severity level (defaults to info)."
            },
            "payload": { "type": "object", "description": "Optional structured JSON payload." }
        }
    }));

    let service_list_schema = schema_object(json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "include_stopped": {
                "type": "boolean",
                "description": "Include installed-but-stopped components in addition to running ones (defaults to true)."
            }
        }
    }));

    let service_start_schema = schema_object(json!({
        "type": "object",
        "required": ["service_id"],
        "additionalProperties": false,
        "properties": {
            "service_id": {
                "type": "string",
                "description": "Installed OwO component service_id to start via owod service.start (e.g. speak, macros, print)."
            }
        }
    }));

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
            input_schema: service_list_schema,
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
            input_schema: service_start_schema,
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
            input_schema: config_get_schema,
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
            input_schema: config_set_schema,
            output_schema: None,
            annotations: McpToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: true,
            },
            is_third_party: false,
        },
        discovery_tool(),
        state_tool(),
        McpToolEntry {
            name: "owo_log_emit".to_owned(),
            service_id: "log".to_owned(),
            action: "emit".to_owned(),
            description: format_mcp_description(
                "log",
                "Emit a structured log record to owo-log.db via owod log.emit (ANSI-stripped and secret-redacted).",
                false,
            ),
            input_schema: emit_schema,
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
            input_schema: query_schema,
            output_schema: None,
            annotations: McpToolAnnotations::read_only(),
            is_third_party: false,
        },
    ]
}

/// Owner-defined state projections are optional. Never infer a schema from sampled values.
fn state_schemas(product: &ProductAbilitiesRecord) -> Option<Map<String, Value>> {
    let declared = product.abilities.extra.get("state_schemas")?.as_object()?;
    Some(
        declared
            .iter()
            .filter(|(key, _)| is_valid_state_key(key))
            .map(|(key, schema)| {
                (
                    key.clone(),
                    schema
                        .as_object()
                        .and_then(object_schema)
                        .map_or(Value::Null, Value::Object),
                )
            })
            .collect(),
    )
}

fn parse_control_cli_args(action: &str, args: &[String]) -> Result<Map<String, Value>, RpcError> {
    if !matches!((action, args.len()), ("discover", 0..=1) | ("state", 1..=2)) {
        return Err(RpcError::InvalidArgument(
            "usage: owo --discover [service_id] | owo --state <service_id> [key]".into(),
        ));
    }
    Ok(["service_id", "key"]
        .into_iter()
        .zip(args)
        .map(|(key, value)| (key.to_owned(), Value::String(value.clone())))
        .collect())
}

/// CLI entry point over a single [`RpcClient`] (injectable for isolated parity exercises).
pub fn execute<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let map = parse_control_cli_args(action, args)?;
    let result = read_rpc(rpc, action, map)?;
    crate::write_pretty_json(stdout, &Value::Object(result))
}

/// CLI entry point over a unified [`ControlSession`] with full `hub.draining` / restart recovery.
pub fn execute_session<S: Read + Write, W: Write>(
    session: &mut ControlSession<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let map = parse_control_cli_args(action, args)?;
    let result = read(session, action, map)?;
    crate::write_pretty_json(stdout, &Value::Object(result))
}

/// Shared `discover` / `state` read over [`ControlSession`] (`RetryPolicy::Idempotent`).
pub fn read<S: Read + Write>(
    session: &mut ControlSession<S>,
    action: &str,
    args: Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let _ = validate_read_args(action, &args)?;
    session.execute(RetryPolicy::Idempotent, |rpc| {
        read_rpc(rpc, action, args.clone())
    })
}

fn validate_read_args<'a>(
    action: &str,
    args: &'a Map<String, Value>,
) -> Result<(Option<&'a str>, Option<&'a str>), RpcError> {
    if args.iter().any(|(key, v)| {
        !v.is_string() || !(key == "service_id" || action == "state" && key == "key")
    }) {
        return Err(RpcError::InvalidArgument(
            "unexpected control argument or non-string value".into(),
        ));
    }
    let id = args.get("service_id").and_then(Value::as_str);
    let key = args.get("key").and_then(Value::as_str);
    if action == "state" && id.is_none() {
        return Err(RpcError::InvalidArgument(
            "state requires a service_id".into(),
        ));
    }
    let request = StateGetParams {
        service_id: id.map(str::to_owned),
        key: key.map(str::to_owned),
        host_id: None,
    };
    request.validate()?;
    Ok((id, key))
}

pub(crate) fn read_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let (id, key) = validate_read_args(action, &args)?;
    let mut products = rpc.service_discover(id, false)?.products;
    let enabled = visible_plugins_retryable(rpc)?;
    products.retain(|p| {
        p.online
            && id.is_none_or(|s| p.service_id == s)
            && (!is_third_party_plugin(p) || enabled.contains(&p.service_id))
    });
    if let Some(service_id) = id.filter(|_| products.is_empty()) {
        return Err(RpcError::ServiceNotFound {
            service_id: service_id.to_owned(),
        });
    }
    let mut out = Map::from_iter([("version".into(), json!(1))]);
    if action == "discover" {
        let catalog = build_mcp_catalog(&products, &enabled);
        let services = products
            .iter()
            .map(|product| {
                let actions = catalog
                    .tools
                    .iter()
                    .filter(|tool| tool.service_id == product.service_id)
                    .map(|tool| {
                        json!({
                            "action": tool.action,
                            "tool": tool.name,
                            "description": tool.description,
                            "input_schema": tool.input_schema,
                            "output_schema": tool.output_schema
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "service_id": product.service_id,
                    "version": product.version,
                    "actions": actions,
                    "state_schemas": state_schemas(product)
                })
            })
            .collect();
        out.insert("services".into(), Value::Array(services));
    } else {
        let raw = rpc.call_raw("state.get", args.clone())?;
        let state: StateGetResult = serde_json::from_value(Value::Object(raw))
            .map_err(|e| RpcError::Protocol(format!("decode state.get: {e}")))?;
        state.validate()?;
        if state
            .entries
            .iter()
            .any(|e| Some(e.service_id.as_str()) != id || key.is_some_and(|k| e.key != k))
        {
            return Err(RpcError::Protocol(
                "state.get returned an entry outside the requested scope".into(),
            ));
        }
        out.insert("service_id".into(), json!(id));
        out.insert("entries".into(), json!(state.entries));
    }
    Ok(out)
}

/// Shared `config.get` over [`ControlSession`] (`RetryPolicy::Idempotent`).
pub fn config_get<S: Read + Write>(
    session: &mut ControlSession<S>,
    req: &ConfigGetRequest,
) -> Result<Map<String, Value>, RpcError> {
    if let Some(ref k) = req.key {
        if !is_valid_config_key(k) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid config key '{k}'"
            )));
        }
    }
    session.execute(RetryPolicy::Idempotent, |rpc| config_get_rpc(rpc, req))
}

pub(crate) fn config_get_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    req: &ConfigGetRequest,
) -> Result<Map<String, Value>, RpcError> {
    rpc.config_get(req.key.as_deref())
}

/// Shared `config.set` over [`ControlSession`] (`RetryPolicy::AtMostOnce`).
pub fn config_set<S: Read + Write>(
    session: &mut ControlSession<S>,
    req: &ConfigSetRequest,
) -> Result<Map<String, Value>, RpcError> {
    validate_config_set_request(req)?;
    session.execute(RetryPolicy::AtMostOnce, |rpc| config_set_rpc(rpc, req))
}

pub(crate) fn config_set_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    req: &ConfigSetRequest,
) -> Result<Map<String, Value>, RpcError> {
    rpc.config_set(
        req.entries.clone(),
        req.expected_rev,
        req.dry_run,
        req.approval_token.clone(),
    )
}

/// Shared `service.list` over [`ControlSession`] (`RetryPolicy::Idempotent`).
pub fn service_list<S: Read + Write>(
    session: &mut ControlSession<S>,
    req: &ServiceListRequest,
    surface: CallerSurface,
) -> Result<Map<String, Value>, RpcError> {
    session.execute(RetryPolicy::Idempotent, |rpc| {
        service_list_rpc(rpc, req, surface)
    })
}

pub(crate) fn service_list_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    req: &ServiceListRequest,
    surface: CallerSurface,
) -> Result<Map<String, Value>, RpcError> {
    let mut list = rpc.service_component_list(req.include_stopped)?;
    if matches!(surface, CallerSurface::Mcp) {
        let enabled = visible_plugins_retryable(rpc)?;
        let trusted_ids = mcp_trusted_service_ids(rpc);
        list.components
            .retain(|component| mcp_component_visible(component, &trusted_ids, &enabled));
    }
    match serde_json::to_value(&list) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(RpcError::Protocol(
            "service.component.list did not serialize to a JSON object".to_owned(),
        )),
        Err(err) => Err(RpcError::Protocol(format!(
            "serialize service.component.list response: {err}"
        ))),
    }
}

/// Shared `service.start` over [`ControlSession`] (plugin opt-in gate under `Idempotent`,
/// `service.start` launch under `AtMostOnce`).
pub fn service_start<S: Read + Write>(
    session: &mut ControlSession<S>,
    req: &ServiceStartRequest,
    surface: CallerSurface,
) -> Result<Map<String, Value>, RpcError> {
    if !is_valid_service_id(&req.service_id) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid service_id '{}' (expected lowercase letters, digits, or '-')",
            req.service_id
        )));
    }
    if matches!(surface, CallerSurface::Mcp) {
        let trusted = session.execute(RetryPolicy::Idempotent, |rpc| {
            mcp_service_is_trusted(rpc, &req.service_id)
        })?;
        if !trusted {
            let enabled = session.execute(RetryPolicy::Idempotent, visible_plugins_retryable)?;
            if !enabled.contains(&req.service_id) {
                return Err(RpcError::PluginDisabled {
                    service_id: req.service_id.clone(),
                });
            }
        }
    }
    session.execute(RetryPolicy::AtMostOnce, |rpc| {
        rpc.service_start(&req.service_id)
    })
}

pub(crate) fn service_start_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    req: &ServiceStartRequest,
    surface: CallerSurface,
) -> Result<Map<String, Value>, RpcError> {
    if matches!(surface, CallerSurface::Mcp) && !mcp_service_is_trusted(rpc, &req.service_id)? {
        let enabled = visible_plugins_retryable(rpc)?;
        if !enabled.contains(&req.service_id) {
            return Err(RpcError::PluginDisabled {
                service_id: req.service_id.clone(),
            });
        }
    }
    rpc.service_start(&req.service_id)
}

fn mcp_trusted_service_ids<S: Read + Write>(rpc: &mut RpcClient<S>) -> BTreeSet<String> {
    match rpc.service_discover(None, true) {
        Ok(result) => result
            .products
            .into_iter()
            .filter(|product| !is_third_party_plugin(product))
            .map(|product| product.service_id)
            .collect(),
        Err(_) => BTreeSet::new(),
    }
}

fn mcp_component_visible(
    component: &ComponentInfo,
    trusted_ids: &BTreeSet<String>,
    enabled: &BTreeSet<String>,
) -> bool {
    trusted_ids.contains(&component.service_id)
        || component.kernel_trust == KernelTrust::FirstParty
        || is_first_party_service_id(&component.service_id)
        || enabled.contains(&component.service_id)
}

/// Kernel-stamped first-party services skip the MCP plugin-enable gate. Unknown reserved IDs
/// also skip the gate so `service.start` can fail closed as an unknown component.
fn mcp_service_is_trusted<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    service_id: &str,
) -> Result<bool, RpcError> {
    let discovered = match rpc.service_discover(Some(service_id), true) {
        Ok(result) => result,
        Err(RpcError::Ctl(CtlError::Remote(err))) if err.code == ErrorCode::MethodNotFound => {
            AbilitiesGetResult {
                products: Vec::new(),
            }
        }
        Err(err) => return Err(err),
    };
    if discovered
        .products
        .iter()
        .any(|product| product.service_id == service_id && !is_third_party_plugin(product))
    {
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
        return Ok(component.kernel_trust == KernelTrust::FirstParty);
    }
    Ok(is_first_party_service_id(service_id))
}

/// Shared `log.query` over [`ControlSession`] (`RetryPolicy::Idempotent`), validating params
/// locally before dialing `owod`.
pub fn log_query<S: Read + Write>(
    session: &mut ControlSession<S>,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let validated = validate_log_query_params(params)?;
    session.execute(RetryPolicy::Idempotent, |rpc| {
        rpc.log_query(validated.clone())
    })
}

pub(crate) fn log_query_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let validated = validate_log_query_params(params)?;
    rpc.log_query(validated)
}

/// Shared `log.emit` over [`ControlSession`] (`RetryPolicy::AtMostOnce`), validating params
/// locally before dialing `owod`.
pub fn log_emit<S: Read + Write>(
    session: &mut ControlSession<S>,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let validated = validate_log_emit_params(params)?;
    session.execute(RetryPolicy::AtMostOnce, |rpc| {
        rpc.log_emit(validated.clone())
    })
}

pub(crate) fn log_emit_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let validated = validate_log_emit_params(params)?;
    rpc.log_emit(validated)
}

fn validate_dynamic_inputs(
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    approval_token: Option<&str>,
) -> Result<String, RpcError> {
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
    let normalized = raw_action.replace('-', "_");
    if !is_valid_dynamic_action(&normalized) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid action '{raw_action}' (expected lowercase letters, digits, '-', or '_')"
        )));
    }
    if matches!(surface, CallerSurface::Mcp) && is_forbidden_mcp_action(service_id, &normalized) {
        return Err(RpcError::InvalidArgument(format!(
            "tool 'owo_{service_id}_{normalized}' is CLI-only and forbidden over MCP"
        )));
    }
    if let Some(token) = approval_token {
        let _ = validate_cli_approval_token(token)?;
    }
    Ok(normalized)
}

/// Resolves `(service_id, raw_action)` against `owod` `service.discover(include_offline = true)`
/// with `service.component.list(include_stopped = true)` cold-start fallback, enforcing
/// third-party plugin opt-in gating fail-closed on `CallerSurface::Mcp`.
pub(crate) fn resolve_dynamic_target_rpc<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    normalized: &str,
) -> Result<String, RpcError> {
    let discovered = rpc.service_discover(Some(service_id), true)?;
    if let Some(product) = discovered
        .products
        .iter()
        .find(|p| p.service_id == service_id)
    {
        let third_party = is_third_party_plugin(product);
        if matches!(surface, CallerSurface::Mcp) && third_party {
            let enabled = visible_plugins_retryable(rpc)?;
            if !enabled.contains(service_id) {
                return Err(RpcError::PluginDisabled {
                    service_id: service_id.to_owned(),
                });
            }
        }
        if !product.online && third_party {
            return Err(RpcError::ServiceOffline {
                service_id: service_id.to_owned(),
            });
        }
        return resolve_dynamic_action(service_id, raw_action, normalized, product);
    }

    let component = match rpc.service_component_list(true) {
        Ok(list) => list
            .components
            .into_iter()
            .find(|c| c.service_id == service_id),
        Err(RpcError::Ctl(CtlError::Remote(ref err))) if err.code == ErrorCode::MethodNotFound => {
            None
        }
        Err(err) => return Err(err),
    };
    match component {
        Some(comp) => {
            if matches!(comp.state, ComponentState::NotInstalled) {
                return Err(RpcError::ServiceNotFound {
                    service_id: service_id.to_owned(),
                });
            }
            let third_party = comp.kernel_trust != KernelTrust::FirstParty
                && !is_first_party_service_id(&comp.service_id);
            if matches!(surface, CallerSurface::Mcp) && third_party {
                let enabled = visible_plugins_retryable(rpc)?;
                if !enabled.contains(&comp.service_id) {
                    return Err(RpcError::PluginDisabled {
                        service_id: comp.service_id,
                    });
                }
            }
            if third_party
                && !matches!(
                    comp.state,
                    ComponentState::Running | ComponentState::Starting
                )
            {
                return Err(RpcError::ServiceOffline {
                    service_id: service_id.to_owned(),
                });
            }
            match comp.state {
                ComponentState::Running | ComponentState::Starting => Ok(normalized.to_owned()),
                ComponentState::Stopped | ComponentState::Failed if comp.cold_start_supported => {
                    Ok(normalized.to_owned())
                }
                ComponentState::Stopped | ComponentState::Failed => Err(RpcError::ServiceOffline {
                    service_id: service_id.to_owned(),
                }),
                _ => Err(RpcError::ServiceNotFound {
                    service_id: service_id.to_owned(),
                }),
            }
        }
        None => Err(RpcError::ServiceNotFound {
            service_id: service_id.to_owned(),
        }),
    }
}

/// Resolves a dynamic service action over [`ControlSession`] (`RetryPolicy::Idempotent`).
pub(crate) fn resolve_dynamic_target<S: Read + Write>(
    session: &mut ControlSession<S>,
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    approval_token: Option<&str>,
) -> Result<String, RpcError> {
    let normalized = validate_dynamic_inputs(surface, service_id, raw_action, approval_token)?;
    session.execute(RetryPolicy::Idempotent, |rpc| {
        resolve_dynamic_target_rpc(rpc, surface, service_id, raw_action, &normalized)
    })
}

/// Optional call modifiers shared by CLI and MCP dynamic `service.call` dispatchers.
#[derive(Debug, Clone, Default)]
pub struct DynamicCallOptions {
    pub timeout_ms: Option<u64>,
    pub approval_token: Option<String>,
    pub idempotency_key: Option<String>,
}

/// Executes an already-resolved dynamic `service.call` over [`ControlSession`].
///
/// Always carries an explicit or auto-generated `idempotency_key`. When the caller supplied an
/// explicit `idempotency_key` (and no single-use `approval_token`), uses
/// [`ControlSession::service_call_reconciled`] to recover dropped replies; otherwise keeps
/// [`RetryPolicy::AtMostOnce`].
pub(crate) fn invoke_resolved_service_call_with_idempotency<S: Read + Write>(
    session: &mut ControlSession<S>,
    service_id: &str,
    action: &str,
    arguments: Map<String, Value>,
    options: DynamicCallOptions,
    key_prefix: &str,
) -> Result<Map<String, Value>, RpcError> {
    let explicit_key = options.idempotency_key.is_some();
    let call = ServiceCallParams {
        service_id: service_id.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: options.timeout_ms,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: options.idempotency_key,
        target_host: None,
        approval_token: options.approval_token,
    }
    .with_auto_idempotency_key(key_prefix);
    call.validate()?;
    if explicit_key && call.approval_token.is_none() {
        session.service_call_reconciled(call, key_prefix)
    } else {
        session.execute(RetryPolicy::AtMostOnce, |rpc| rpc.service_call(&call))
    }
}

/// Unified dynamic `service.call` dispatch over [`ControlSession`] shared by CLI and MCP:
/// resolves offline/cold-start policy under `Idempotent`, then invokes `service.call` carrying an
/// auto-generated or caller-supplied `idempotency_key`.
pub fn dispatch_dynamic<S: Read + Write>(
    session: &mut ControlSession<S>,
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    arguments: Map<String, Value>,
    timeout_ms: Option<u64>,
    approval_token: Option<String>,
) -> Result<Map<String, Value>, RpcError> {
    dispatch_dynamic_with_idempotency(
        session,
        surface,
        service_id,
        raw_action,
        arguments,
        DynamicCallOptions {
            timeout_ms,
            approval_token,
            idempotency_key: None,
        },
    )
}

/// Unified dynamic `service.call` dispatch carrying optional timeout, `approval_token`, and
/// `idempotency_key` modifiers.
pub fn dispatch_dynamic_with_idempotency<S: Read + Write>(
    session: &mut ControlSession<S>,
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    arguments: Map<String, Value>,
    options: DynamicCallOptions,
) -> Result<Map<String, Value>, RpcError> {
    let action = resolve_dynamic_target(
        session,
        surface,
        service_id,
        raw_action,
        options.approval_token.as_deref(),
    )?;
    let prefix = match surface {
        CallerSurface::Cli => "cli",
        CallerSurface::Mcp => "mcp",
    };
    invoke_resolved_service_call_with_idempotency(
        session,
        service_id,
        &action,
        arguments,
        options,
        prefix,
    )
}

/// Single-connection dynamic `service.call` carrying optional caller modifiers.
pub(crate) fn dispatch_dynamic_rpc_with_idempotency<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    surface: CallerSurface,
    service_id: &str,
    raw_action: &str,
    arguments: Map<String, Value>,
    options: DynamicCallOptions,
) -> Result<Map<String, Value>, RpcError> {
    let normalized = validate_dynamic_inputs(
        surface,
        service_id,
        raw_action,
        options.approval_token.as_deref(),
    )?;
    let action = resolve_dynamic_target_rpc(rpc, surface, service_id, raw_action, &normalized)?;
    let prefix = match surface {
        CallerSurface::Cli => "cli",
        CallerSurface::Mcp => "mcp",
    };
    let call = ServiceCallParams {
        service_id: service_id.to_owned(),
        action,
        arguments,
        timeout_ms: options.timeout_ms,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: options.idempotency_key,
        target_host: None,
        approval_token: options.approval_token,
    }
    .with_auto_idempotency_key(prefix);
    rpc.service_call(&call)
}
