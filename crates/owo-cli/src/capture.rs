//! Capability-driven headless capture (`owo capture <svc|all>`, Refs `#2`).
//!
//! Discovers any online service advertising `surfaces[]` with `supports_capture: true` or a
//! `<service>.capture` command via `service.discover`, then invokes capture uniformly with
//! zero hardcoded product lists.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use owo_ctl::{
    CaptureRequest, CaptureResult, ProductAbilitiesRecord, ServiceCallParams, is_valid_service_id,
    is_valid_surface_id,
};
use serde_json::{Value, json};

use crate::rpc_client::{into_json_object, ControlSession, RetryPolicy, RpcClient, RpcError};

/// Discovered capturable surface exposed by an online OwO service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTarget {
    pub service_id: String,
    pub surface_id: String,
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
        let captures: Vec<Value> = self
            .outcomes
            .iter()
            .map(|outcome| match &outcome.result {
                Ok(cap) => json!({
                    "service_id": outcome.service_id,
                    "surface_id": outcome.surface_id,
                    "ok": true,
                    "capture": serde_json::to_value(cap).unwrap_or(Value::Null),
                }),
                Err(msg) => json!({
                    "service_id": outcome.service_id,
                    "surface_id": outcome.surface_id,
                    "ok": false,
                    "error": msg,
                }),
            })
            .collect();
        json!({
            "target": self.target,
            "ok": self.all_succeeded(),
            "captures": captures,
        })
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
            if surf.supports_capture {
                added_surface_for_service = true;
                by_key
                    .entry((product.service_id.clone(), surf.surface.clone()))
                    .or_insert_with(|| CaptureTarget {
                        service_id: product.service_id.clone(),
                        surface_id: surf.surface.clone(),
                    });
            }
        }

        // Headless services advertising `<service_id>.capture` without explicit `supports_capture`
        // surfaces still register a single service-level capture target.
        if has_svc_capture_cmd && !added_surface_for_service {
            by_key
                .entry((product.service_id.clone(), product.service_id.clone()))
                .or_insert_with(|| CaptureTarget {
                    service_id: product.service_id.clone(),
                    surface_id: product.service_id.clone(),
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
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out" | "--out-path" => {
                req.out_path = Some(next_opt_value(&mut iter, arg, "a file path")?.to_owned());
            }
            "--width" => {
                let raw = next_opt_value(&mut iter, arg, "a positive integer")?;
                req.width = Some(raw.parse::<u32>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --width value '{raw}'"))
                })?);
            }
            "--height" => {
                let raw = next_opt_value(&mut iter, arg, "a positive integer")?;
                req.height = Some(raw.parse::<u32>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --height value '{raw}'"))
                })?);
            }
            "--scale" => {
                let raw = next_opt_value(&mut iter, arg, "a positive number")?;
                req.scale = Some(raw.parse::<f64>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --scale value '{raw}'"))
                })?);
            }
            "--layout-rects" | "--include-layout-rects" | "--include-layout" => {
                req.include_layout_rects = true;
            }
            "--host" | "--host-id" => {
                req.host_id = Some(next_opt_value(&mut iter, arg, "a host_id")?.to_owned());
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

fn next_opt_value<'a>(
    iter: &mut std::slice::Iter<'a, String>,
    flag: &str,
    expected: &str,
) -> Result<&'a str, RpcError> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| RpcError::InvalidArgument(format!("{flag} requires {expected}")))
}

/// Discovers capturable surfaces over `owod.sock` and invokes capture uniformly via [`ControlSession`].
pub fn execute_capture_session<S: Read + Write>(
    session: &mut ControlSession<S>,
    target: &str,
    base_request: &CaptureRequest,
) -> Result<CaptureBatchReport, RpcError> {
    base_request.validate()?;

    let discovered = session.execute(RetryPolicy::Idempotent, |rpc| {
        rpc.service_discover(None, false)
    })?;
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
        let outcome_res = session.execute(RetryPolicy::AtMostOnce, |rpc| {
            invoke_single_capture(rpc, &surf, &req)
        });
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
    let arguments = into_json_object(serde_json::to_value(req), "CaptureRequest")?;

    let call = ServiceCallParams {
        service_id: target.service_id.clone(),
        action: "capture".to_owned(),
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
