//! Capability-driven headless capture (`owo capture <svc|all>`, Refs `#2`).
//!
//! Discovers any online service advertising `surfaces[]` with `supports_capture` or a
//! `<service>.capture` command via `service.discover`, then invokes capture uniformly with
//! zero hardcoded product lists.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use owo_ctl::{
    CaptureRequest, CaptureResult, ProductAbilitiesRecord, ServiceCallParams, is_valid_service_id,
    is_valid_surface_id,
};
use serde_json::{Map, Value};

use crate::rpc_client::{RpcClient, RpcError};

/// Discovered capturable surface exposed by an online OwO service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTarget {
    pub service_id: String,
    pub surface_id: String,
    pub title: Option<String>,
    pub action: String,
}

/// Outcome of capturing a single discovered surface.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceCaptureOutcome {
    pub service_id: String,
    pub surface_id: String,
    pub result: Result<CaptureResult, String>,
}

/// Structured report returned by `owo capture <svc|all>`.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureBatchReport {
    pub target: String,
    pub outcomes: Vec<SurfaceCaptureOutcome>,
}

impl CaptureBatchReport {
    /// Returns `true` when at least one capture ran and every capture succeeded.
    #[must_use]
    pub fn all_succeeded(&self) -> bool {
        !self.outcomes.is_empty() && self.outcomes.iter().all(|o| o.result.is_ok())
    }

    /// Serializes the batch report to a structured JSON value for CLI output.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut root = Map::new();
        root.insert("target".to_owned(), Value::String(self.target.clone()));
        root.insert("ok".to_owned(), Value::Bool(self.all_succeeded()));
        let items: Vec<Value> = self
            .outcomes
            .iter()
            .map(|outcome| {
                let mut obj = Map::new();
                obj.insert(
                    "service_id".to_owned(),
                    Value::String(outcome.service_id.clone()),
                );
                obj.insert(
                    "surface_id".to_owned(),
                    Value::String(outcome.surface_id.clone()),
                );
                match &outcome.result {
                    Ok(cap) => {
                        obj.insert("ok".to_owned(), Value::Bool(true));
                        if let Ok(val) = serde_json::to_value(cap) {
                            obj.insert("capture".to_owned(), val);
                        }
                    }
                    Err(msg) => {
                        obj.insert("ok".to_owned(), Value::Bool(false));
                        obj.insert("error".to_owned(), Value::String(msg.clone()));
                    }
                }
                Value::Object(obj)
            })
            .collect();
        root.insert("captures".to_owned(), Value::Array(items));
        Value::Object(root)
    }
}

/// Pure discovery of all online `*.capture` capability targets from `service.discover` records.
#[must_use]
pub fn discover_capture_targets(products: &[ProductAbilitiesRecord]) -> Vec<CaptureTarget> {
    let mut by_key: BTreeMap<(String, String), CaptureTarget> = BTreeMap::new();

    for product in products.iter().filter(|p| p.online) {
        let svc_capture_cmd = format!("{}.capture", product.service_id);
        let has_svc_capture_cmd = product
            .abilities
            .commands
            .iter()
            .any(|c| c.name == svc_capture_cmd);

        let mut added_surface_for_service = false;
        for surf in &product.abilities.surfaces {
            let surf_capture_cmd = format!("{}.capture", surf.surface);
            let advertises_capture = surf.supports_capture
                || has_svc_capture_cmd
                || product
                    .abilities
                    .commands
                    .iter()
                    .any(|c| c.name == surf_capture_cmd);
            if advertises_capture {
                added_surface_for_service = true;
                by_key.entry((product.service_id.clone(), surf.surface.clone())).or_insert(
                    CaptureTarget {
                        service_id: product.service_id.clone(),
                        surface_id: surf.surface.clone(),
                        title: Some(surf.title.clone()),
                        action: "capture".to_owned(),
                    },
                );
            }
        }

        if has_svc_capture_cmd && !added_surface_for_service {
            by_key
                .entry((product.service_id.clone(), product.service_id.clone()))
                .or_insert(CaptureTarget {
                    service_id: product.service_id.clone(),
                    surface_id: product.service_id.clone(),
                    title: None,
                    action: "capture".to_owned(),
                });
        }
    }

    by_key.into_values().collect()
}

/// Selects matching capture targets for `<svc>` or `"all"`.
pub fn select_capture_targets(
    targets: &[CaptureTarget],
    selector: &str,
) -> Result<Vec<CaptureTarget>, RpcError> {
    if selector.is_empty() {
        return Err(RpcError::InvalidArgument(
            "capture requires a target service/surface name or 'all'".to_owned(),
        ));
    }
    if selector == "all" {
        if targets.is_empty() {
            return Err(RpcError::InvalidArgument(
                "no online services advertise a *.capture capability surface".to_owned(),
            ));
        }
        return Ok(targets.to_vec());
    }

    if !is_valid_service_id(selector) && !is_valid_surface_id(selector) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid capture target '{selector}'"
        )));
    }

    let matched: Vec<CaptureTarget> = targets
        .iter()
        .filter(|t| t.service_id == selector || t.surface_id == selector)
        .cloned()
        .collect();
    if matched.is_empty() {
        let available: Vec<String> = targets
            .iter()
            .map(|t| {
                if t.service_id == t.surface_id {
                    t.service_id.clone()
                } else {
                    format!("{} ({})", t.service_id, t.surface_id)
                }
            })
            .collect();
        let hint = if available.is_empty() {
            "none online".to_owned()
        } else {
            available.join(", ")
        };
        return Err(RpcError::InvalidArgument(format!(
            "no online capture surface matched '{selector}' (discovered: {hint})"
        )));
    }

    Ok(matched)
}

/// Parses and validates optional `owo capture <svc|all>` flags into a [`CaptureRequest`].
pub fn parse_capture_options(args: &[String]) -> Result<CaptureRequest, RpcError> {
    let mut req = CaptureRequest::default();
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--out" | "--out-path" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(format!(
                        "{arg} requires a file path"
                    )));
                };
                req.out_path = Some(val.clone());
                idx += 2;
            }
            "--width" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(
                        "--width requires a positive integer".to_owned(),
                    ));
                };
                let parsed = val.parse::<u32>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --width value '{val}'"))
                })?;
                req.width = Some(parsed);
                idx += 2;
            }
            "--height" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(
                        "--height requires a positive integer".to_owned(),
                    ));
                };
                let parsed = val.parse::<u32>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --height value '{val}'"))
                })?;
                req.height = Some(parsed);
                idx += 2;
            }
            "--scale" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(
                        "--scale requires a positive number".to_owned(),
                    ));
                };
                let parsed = val.parse::<f64>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --scale value '{val}'"))
                })?;
                req.scale = Some(parsed);
                idx += 2;
            }
            "--layout-rects" | "--include-layout-rects" => {
                req.include_layout_rects = true;
                idx += 1;
            }
            "--host" | "--host-id" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(format!(
                        "{arg} requires a host_id"
                    )));
                };
                req.host_id = Some(val.clone());
                idx += 2;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown capture option '{other}'"
                )));
            }
        }
    }

    req.validate()?;
    Ok(req)
}

/// Discovers capturable surfaces over `owod.sock` and invokes capture uniformly.
pub fn execute_capture<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    target: &str,
    base_request: &CaptureRequest,
) -> Result<CaptureBatchReport, RpcError> {
    base_request.validate()?;

    let discovered = rpc.service_discover(None, false)?;
    let all_targets = discover_capture_targets(&discovered.products);
    let selected = select_capture_targets(&all_targets, target)?;

    if selected.len() > 1 && base_request.out_path.is_some() {
        return Err(RpcError::InvalidArgument(
            "--out cannot be used when capturing multiple surfaces (each surface writes its own PNG under ~/.owo/global/captures/)"
                .to_owned(),
        ));
    }

    let mut outcomes = Vec::with_capacity(selected.len());
    for surf in selected {
        let mut req = base_request.clone();
        req.surface = Some(surf.surface_id.clone());
        let outcome_res = invoke_single_capture(rpc, &surf, &req);
        outcomes.push(SurfaceCaptureOutcome {
            service_id: surf.service_id,
            surface_id: surf.surface_id,
            result: outcome_res.map_err(|e| e.to_string()),
        });
    }

    Ok(CaptureBatchReport {
        target: target.to_owned(),
        outcomes,
    })
}

fn invoke_single_capture<S: Read + Write>(
    rpc: &mut RpcClient<S>,
    target: &CaptureTarget,
    req: &CaptureRequest,
) -> Result<CaptureResult, RpcError> {
    req.validate()?;
    let req_val = serde_json::to_value(req)
        .map_err(|err| RpcError::Protocol(format!("serialize CaptureRequest: {err}")))?;
    let Value::Object(arguments) = req_val else {
        return Err(RpcError::Protocol(
            "CaptureRequest did not serialize to a JSON object".to_owned(),
        ));
    };

    let call = ServiceCallParams {
        service_id: target.service_id.clone(),
        action: target.action.clone(),
        arguments,
        timeout_ms: Some(15_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: req.host_id.clone(),
        approval_token: None,
    };
    let raw_map = rpc.service_call(&call)?;
    let capture: CaptureResult = serde_json::from_value(Value::Object(raw_map))
        .map_err(|err| RpcError::Protocol(format!("invalid CaptureResult payload: {err}")))?;
    capture.validate()?;
    Ok(capture)
}
