//! `mathmd/1` RPC projection seam (expanded in Wave 3 without editing `service.rs`).

use serde_json::{Map, Value};

use crate::core::types::TabEvalResult;
use crate::sanitize::{
    CONTENT_TRUST_UNTRUSTED_DATA, sanitize_multiline, sanitize_single_line, truncate_utf8_bytes,
};
use crate::store::TabRecord;

/// Upper bound on per-line error text in RPC replies so 512 error lines never threaten `256 KiB`.
const MAX_LINE_ERROR_BYTES: usize = 200;

/// Projects a persisted tab plus its evaluated result into a sanitized `calc.tab_get` `Ok` payload.
///
/// Omits duplicate `raw` source inside `lines[]` (callers already receive `source_text` and
/// 1-indexed `line`) so even a quote-heavy `65_536`-byte tab stays well under `MAX_FRAME_BYTES`.
#[must_use]
pub fn build_tab_get_payload(
    tab: &TabRecord,
    workbook_rev: u64,
    eval: &TabEvalResult,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "wb_id".to_owned(),
        Value::String(sanitize_single_line(&tab.wb_id)),
    );
    out.insert(
        "tab_id".to_owned(),
        Value::String(sanitize_single_line(&tab.tab_id)),
    );
    out.insert(
        "title".to_owned(),
        Value::String(sanitize_single_line(&tab.title)),
    );
    out.insert(
        "source_text".to_owned(),
        Value::String(sanitize_multiline(&tab.source_text)),
    );
    out.insert("lines".to_owned(), build_sanitized_lines(eval));
    out.insert(
        "kpi".to_owned(),
        eval.kpi
            .as_deref()
            .map_or(Value::Null, |k| Value::String(sanitize_single_line(k))),
    );
    out.insert("vars".to_owned(), build_sanitized_vars(eval));
    out.insert("error_count".to_owned(), Value::from(eval.error_count as u64));
    out.insert("steps_used".to_owned(), Value::from(eval.steps_used as u64));
    out.insert("tab_rev".to_owned(), Value::from(tab.tab_rev));
    out.insert("eval_rev".to_owned(), Value::from(tab.eval_rev));
    out.insert("workbook_rev".to_owned(), Value::from(workbook_rev));
    out.insert(
        "sync_state".to_owned(),
        Value::String(sanitize_single_line(&tab.sync_state)),
    );
    out.insert(
        "content_trust".to_owned(),
        Value::String(CONTENT_TRUST_UNTRUSTED_DATA.to_owned()),
    );
    out
}

/// Projects an ephemeral `calc.eval` result into a sanitized read-only `Ok` payload.
#[must_use]
pub fn build_eval_preview_payload(eval: &TabEvalResult) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("ephemeral".to_owned(), Value::Bool(true));
    out.insert("lines".to_owned(), build_sanitized_lines(eval));
    out.insert(
        "kpi".to_owned(),
        eval.kpi
            .as_deref()
            .map_or(Value::Null, |k| Value::String(sanitize_single_line(k))),
    );
    out.insert("vars".to_owned(), build_sanitized_vars(eval));
    out.insert("error_count".to_owned(), Value::from(eval.error_count as u64));
    out.insert("steps_used".to_owned(), Value::from(eval.steps_used as u64));
    out
}

/// Builds the compact, sanitized `lines` JSON array from a [`TabEvalResult`].
#[must_use]
pub fn build_sanitized_lines(eval: &TabEvalResult) -> Value {
    let items: Vec<Value> = eval
        .lines
        .iter()
        .map(|line| {
            let mut obj = Map::new();
            obj.insert("line".to_owned(), Value::from(line.line as u64));
            obj.insert(
                "kind".to_owned(),
                serde_json::to_value(line.kind).unwrap_or(Value::String("expression".to_owned())),
            );
            if let Some(ref binding) = line.binding {
                obj.insert(
                    "binding".to_owned(),
                    Value::String(sanitize_single_line(binding)),
                );
            }
            if let Some(ref value) = line.value {
                obj.insert(
                    "value".to_owned(),
                    Value::String(sanitize_single_line(value)),
                );
            }
            if let Some(ref error) = line.error {
                let clean = sanitize_single_line(error);
                let bounded = truncate_utf8_bytes(&clean, MAX_LINE_ERROR_BYTES);
                obj.insert("error".to_owned(), Value::String(bounded.to_owned()));
            }
            Value::Object(obj)
        })
        .collect();
    Value::Array(items)
}

/// Builds the sanitized `vars` JSON object from a [`TabEvalResult`].
#[must_use]
pub fn build_sanitized_vars(eval: &TabEvalResult) -> Value {
    let mut vars = Map::new();
    for (k, v) in &eval.vars {
        vars.insert(
            sanitize_single_line(k),
            Value::String(sanitize_single_line(v)),
        );
    }
    Value::Object(vars)
}
