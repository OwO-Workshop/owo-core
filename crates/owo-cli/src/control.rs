//! Read-only CLI and MCP projections of the live service registry and state table.

use std::io::{Read, Write};

use owo_ctl::{is_valid_state_key, ProductAbilitiesRecord, StateGetParams, StateGetResult};
use serde_json::{json, Map, Value};

use crate::mcp::{
    build_mcp_catalog, is_third_party_plugin, object_schema, McpToolAnnotations, McpToolEntry,
};
use crate::rpc_client::{RpcClient, RpcError};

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

pub(crate) fn discovery_tool() -> McpToolEntry {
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

pub(crate) fn state_tool() -> McpToolEntry {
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

/// CLI entry point. The connection is injectable for isolated parity exercises.
pub fn execute<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    if !matches!((action, args.len()), ("discover", 0..=1) | ("state", 1..=2)) {
        return Err(RpcError::InvalidArgument(
            "usage: owo --discover [service_id] | owo --state <service_id> [key]".into(),
        ));
    }
    let args = ["service_id", "key"]
        .into_iter()
        .zip(args)
        .map(|(key, value)| (key.to_owned(), Value::String(value.clone())))
        .collect();
    let result = read(rpc, action, args)?;
    crate::write_pretty_json(stdout, &Value::Object(result))
}

pub(crate) fn read<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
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
    let mut products = rpc.service_discover(id, false)?.products;
    let enabled = crate::mcp::visible_plugins(rpc);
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
