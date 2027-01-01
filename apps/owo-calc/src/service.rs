//! OwO Calc service dispatcher (`calc.*` 5 seed verbs) and sync `DaemonHost` runner (`service_id = "calc"`).

use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use owo_ctl::{
    AbilityManifest, BackoffConfig, Clock, CommandSpec, CtlError, DaemonHost, DaemonSessionState,
    DaemonStepError, ErrorCode, ErrorObject, FEATURE_RPC_CANCEL, ForwardedServiceCall, HelloParams,
    HostEvent, HostStep, IdempotencyDecision, IdempotencyTable, PeerAuthPolicy,
    ProductDaemonRunner, RESERVED_HOST_LOCAL, RegisterParams, Reversibility, RiskTier, RunnerExit,
    SessionExit, StatePublishParams, StepAction, SummaryState, UptimeClock,
};
use serde_json::{Map, Value, json};

use crate::core::limits::{
    CalcCaps, LimitError, MAX_STATE_PAYLOAD_BYTES, MAX_TAB_BYTES, MAX_TAB_LINES,
    validate_tab_source,
};
use crate::core::mathmd::evaluate_tab;
use crate::core::types::CoreError;
use crate::fx_config::FxConfig;
use crate::sanitize::{sanitize_single_line, truncate_utf8_bytes};
use crate::service_mathmd::{
    build_eval_preview_payload, build_sanitized_lines, build_sanitized_vars, build_tab_get_payload,
};
use crate::store::{StoreError, TabId, WorkbookId, WorkbookStore};

/// Canonical OwO Control service identifier for `owo-calcd`.
pub const CALC_SERVICE_ID: &str = "calc";

/// Canonical `StateTable` projection key published by `owo-calcd`.
pub const CALC_STATUS_STATE_KEY: &str = "calc.status";

/// Default workbook identifier opened when `calc.workbook_open` omits `id`.
pub const DEFAULT_WORKBOOK_ID: &str = "scratch";

/// Default tab identifier created on first workbook open.
pub const DEFAULT_TAB_ID: &str = crate::store::DEFAULT_TAB_ID;

/// All Wave 1 seed target-state commands advertised by `owo-calcd`.
pub const CALC_TOOL_NAMES: &[&str] = &[
    "calc.status",
    "calc.workbook_open",
    "calc.tab_get",
    "calc.tab_edit",
    "calc.eval",
];

const MAX_STATUS_TEXT_BYTES: usize = 256;
const MAX_TITLE_CHARS: usize = 256;
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;
const MAX_ERROR_DATA_STRING_BYTES: usize = 256;

fn json_obj(val: Value) -> Map<String, Value> {
    match val {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Builds the structured `AbilityManifest` advertised to `owod` and companion CI dumps.
#[must_use]
pub fn calc_ability_manifest() -> AbilityManifest {
    let mut tab_edit_extra = Map::new();
    tab_edit_extra.insert("redact_args".to_owned(), json!(["text"]));

    let mut eval_extra = Map::new();
    eval_extra.insert("journal_policy".to_owned(), Value::String("skip".to_owned()));
    eval_extra.insert("redact_args".to_owned(), json!(["text", "expr"]));

    AbilityManifest {
        commands: vec![
            CommandSpec {
                name: "calc.status".to_owned(),
                description: "Read active OwO Calc workbook/tab metadata, revision triplet, and resource caps.".to_owned(),
                input_schema: json_obj(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "wb_id": { "type": "string", "minLength": 1, "maxLength": 64 }
                    }
                })),
                output_schema: json_obj(json!({
                    "type": "object",
                    "required": ["service_id", "zone", "caps"]
                })),
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: None,
                extra: Map::new(),
            },
            CommandSpec {
                name: "calc.workbook_open".to_owned(),
                description: "Open or create a managed OwO Calc workbook (defaults to 'scratch') and initialize its default tab.".to_owned(),
                input_schema: json_obj(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "title": { "type": "string", "maxLength": MAX_TITLE_CHARS }
                    }
                })),
                output_schema: json_obj(json!({
                    "type": "object",
                    "required": ["wb_id", "active_tab_id", "workbook_rev", "tab_rev", "eval_rev", "created"]
                })),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "calc.tab_get".to_owned(),
                description: "Read a tab's sanitized source, deterministic evaluation lines, live KPI, vars, revisions, and untrusted_data marker.".to_owned(),
                input_schema: json_obj(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "wb_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "tab_id": { "type": "string", "minLength": 1, "maxLength": 64 }
                    }
                })),
                output_schema: json_obj(json!({
                    "type": "object",
                    "required": ["wb_id", "tab_id", "source_text", "lines", "vars", "tab_rev", "eval_rev", "content_trust"]
                })),
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: None,
                extra: Map::new(),
            },
            CommandSpec {
                name: "calc.tab_edit".to_owned(),
                description: "Commit a CAS-checked (.mmd) tab edit with envelope idempotency deduplication and redacted RPC journaling.".to_owned(),
                input_schema: json_obj(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["text", "expected_tab_rev"],
                    "properties": {
                        "wb_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "tab_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "text": { "type": "string", "maxLength": MAX_TAB_BYTES },
                        "expected_tab_rev": { "type": "integer", "minimum": 0 }
                    }
                })),
                output_schema: json_obj(json!({
                    "type": "object",
                    "required": ["wb_id", "tab_id", "tab_rev", "eval_rev", "workbook_rev", "lines", "vars"]
                })),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: false,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: tab_edit_extra,
            },
            CommandSpec {
                name: "calc.eval".to_owned(),
                description: "Evaluate an ephemeral mathmd/1 sheet or expression preview with zero storage writes and skipped RPC journaling.".to_owned(),
                input_schema: json_obj(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "text": { "type": "string", "maxLength": MAX_TAB_BYTES },
                        "expr": { "type": "string", "maxLength": MAX_TAB_BYTES }
                    }
                })),
                output_schema: json_obj(json!({
                    "type": "object",
                    "required": ["ephemeral", "lines", "vars", "error_count", "steps_used"]
                })),
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: None,
                extra: eval_extra,
            },
        ],
        events: Vec::new(),
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Stateful service coordinator owning a [`WorkbookStore`] and bounded [`IdempotencyTable`].
pub struct CalcService<S: WorkbookStore> {
    store: S,
    _fx_config: FxConfig,
    idempotency: IdempotencyTable,
    clock: UptimeClock,
}

impl<S: WorkbookStore> CalcService<S> {
    #[must_use]
    pub fn new(store: S) -> Self {
        Self {
            store,
            _fx_config: FxConfig::default(),
            idempotency: IdempotencyTable::default(),
            clock: UptimeClock::new(),
        }
    }

    #[must_use]
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Dispatches one validated [`ForwardedServiceCall`], returning `(result_map, mutated)`.
    ///
    /// Enforces `PROG-107` idempotency on the canonical `service.call` envelope `idempotency_key`
    /// (`--idempotency-key` in CLI, `params._meta.idempotency_key` in MCP) and sanitizes/bounds
    /// every returned [`ErrorObject`] so wire `ErrorObject::validate()` always succeeds.
    pub fn dispatch_call(
        &mut self,
        call: &ForwardedServiceCall,
    ) -> Result<(Map<String, Value>, bool), ErrorObject> {
        if call.service_id != CALC_SERVICE_ID {
            return Err(typed_error(
                ErrorCode::InvalidParams,
                "InvalidParams",
                format!(
                    "unexpected service_id '{}', expected '{CALC_SERVICE_ID}'",
                    call.service_id
                ),
            ));
        }

        let action = call.action.strip_prefix("calc.").unwrap_or(&call.action);

        // Read-only actions never need idempotency reservations.
        if matches!(action, "status" | "tab_get" | "eval") {
            return self
                .execute_action(action, &call.arguments)
                .map_err(sanitize_error_object);
        }

        if let Some(key) = call.idempotency_key.as_deref() {
            let caller = call.caller_identity();
            let now_ms = self.clock.now_ms();
            match self
                .idempotency
                .begin(&caller, action, key, &call.arguments, now_ms)
            {
                IdempotencyDecision::ReplayOk(cached) => return Ok((cached, false)),
                IdempotencyDecision::ReplayErr(err)
                | IdempotencyDecision::InFlight(err)
                | IdempotencyDecision::Conflict(err) => return Err(sanitize_error_object(err)),
                IdempotencyDecision::Execute(reservation) => {
                    match self.execute_action(action, &call.arguments) {
                        Ok((result, mutated)) => {
                            self.idempotency
                                .complete_ok(reservation, result.clone(), self.clock.now_ms());
                            return Ok((result, mutated));
                        }
                        Err(err) => {
                            let clean_err = sanitize_error_object(err);
                            self.idempotency.complete_err(
                                reservation,
                                clean_err.clone(),
                                self.clock.now_ms(),
                            );
                            return Err(clean_err);
                        }
                    }
                }
            }
        }

        self.execute_action(action, &call.arguments)
            .map_err(sanitize_error_object)
    }

    fn execute_action(
        &mut self,
        action: &str,
        args: &Map<String, Value>,
    ) -> Result<(Map<String, Value>, bool), ErrorObject> {
        match action {
            "status" => self.handle_status(args).map(|m| (m, false)),
            "workbook_open" => self.handle_workbook_open(args),
            "tab_get" => self.handle_tab_get(args).map(|m| (m, false)),
            "tab_edit" => self.handle_tab_edit(args),
            "eval" => self.handle_eval(args).map(|m| (m, false)),
            other => Err(typed_error(
                ErrorCode::MethodNotFound,
                "MethodNotFound",
                format!("unknown calc action '{other}'"),
            )),
        }
    }

    fn handle_status(&self, args: &Map<String, Value>) -> Result<Map<String, Value>, ErrorObject> {
        reject_unknown_args(args, &["wb_id"])?;
        let target = if let Some(raw_wb) = optional_string_arg(args, "wb_id")? {
            let wb_id = WorkbookId::parse(raw_wb).map_err(map_store_error)?;
            let wb = self
                .store
                .get_workbook(&wb_id)
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    map_store_error(StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))
                })?;
            let tab_id = TabId::parse(&wb.active_tab_id).map_err(map_store_error)?;
            let tab = self
                .store
                .get_tab(&wb_id, &tab_id)
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    map_store_error(StoreError::TabNotFound {
                        wb_id: wb.wb_id.clone(),
                        tab_id: wb.active_tab_id.clone(),
                    })
                })?;
            Some((wb, tab))
        } else {
            self.store
                .active_workbook_summary()
                .map_err(map_store_error)?
        };

        Ok(build_status_map(target.as_ref()))
    }

    fn handle_workbook_open(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<(Map<String, Value>, bool), ErrorObject> {
        reject_unknown_args(args, &["id", "title"])?;
        let raw_id = optional_string_arg(args, "id")?.unwrap_or(DEFAULT_WORKBOOK_ID);
        let wb_id = WorkbookId::parse(raw_id).map_err(map_store_error)?;
        let title = optional_string_arg(args, "title")?;
        if let Some(t) = title {
            if t.chars().count() > MAX_TITLE_CHARS {
                return Err(typed_error(
                    ErrorCode::InvalidParams,
                    "InvalidParams",
                    format!("argument 'title' exceeds maxLength {MAX_TITLE_CHARS}"),
                ));
            }
        }

        let outcome = self
            .store
            .open_or_create_workbook(&wb_id, title)
            .map_err(map_store_error)?;

        let mut out = Map::new();
        out.insert(
            "wb_id".to_owned(),
            Value::String(sanitize_single_line(&outcome.workbook.wb_id)),
        );
        out.insert(
            "title".to_owned(),
            Value::String(sanitize_single_line(&outcome.workbook.title)),
        );
        out.insert(
            "active_tab_id".to_owned(),
            Value::String(sanitize_single_line(&outcome.workbook.active_tab_id)),
        );
        out.insert(
            "active_tab_title".to_owned(),
            Value::String(sanitize_single_line(&outcome.active_tab.title)),
        );
        out.insert(
            "workbook_rev".to_owned(),
            Value::from(outcome.workbook.workbook_rev),
        );
        out.insert("tab_rev".to_owned(), Value::from(outcome.active_tab.tab_rev));
        out.insert(
            "eval_rev".to_owned(),
            Value::from(outcome.active_tab.eval_rev),
        );
        out.insert(
            "tab_count".to_owned(),
            Value::from(outcome.workbook.tab_count as u64),
        );
        out.insert("created".to_owned(), Value::Bool(outcome.created));
        Ok((out, true))
    }

    fn handle_tab_get(&self, args: &Map<String, Value>) -> Result<Map<String, Value>, ErrorObject> {
        reject_unknown_args(args, &["wb_id", "tab_id"])?;
        let (wb_id, tab_id) = self.resolve_wb_and_tab_ids(args)?;
        let wb = self
            .store
            .get_workbook(&wb_id)
            .map_err(map_store_error)?
            .ok_or_else(|| {
                map_store_error(StoreError::WorkbookNotFound(wb_id.as_str().to_owned()))
            })?;
        let tab = self
            .store
            .get_tab(&wb_id, &tab_id)
            .map_err(map_store_error)?
            .ok_or_else(|| {
                map_store_error(StoreError::TabNotFound {
                    wb_id: wb_id.as_str().to_owned(),
                    tab_id: tab_id.as_str().to_owned(),
                })
            })?;

        let eval = evaluate_tab(&tab.source_text).map_err(map_core_error)?;
        Ok(build_tab_get_payload(&tab, wb.workbook_rev, &eval))
    }

    fn handle_tab_edit(
        &mut self,
        args: &Map<String, Value>,
    ) -> Result<(Map<String, Value>, bool), ErrorObject> {
        reject_unknown_args(args, &["wb_id", "tab_id", "text", "expected_tab_rev"])?;
        let (wb_id, tab_id) = self.resolve_wb_and_tab_ids(args)?;
        let text = required_string_arg(args, "text")?;
        let expected_tab_rev = required_u64_arg(args, "expected_tab_rev")?;

        // Fail closed on payload/line limits BEFORE touching the store (`effect == 0`).
        let _ = validate_tab_source(text).map_err(map_limit_error)?;

        // Fail closed on hard step-budget overrun before committing.
        let eval = evaluate_tab(text).map_err(map_core_error)?;

        let outcome = self
            .store
            .edit_tab_cas(&wb_id, &tab_id, text, expected_tab_rev)
            .map_err(map_store_error)?;

        let mut out = Map::new();
        out.insert(
            "wb_id".to_owned(),
            Value::String(sanitize_single_line(&outcome.tab.wb_id)),
        );
        out.insert(
            "tab_id".to_owned(),
            Value::String(sanitize_single_line(&outcome.tab.tab_id)),
        );
        out.insert(
            "title".to_owned(),
            Value::String(sanitize_single_line(&outcome.tab.title)),
        );
        out.insert("tab_rev".to_owned(), Value::from(outcome.tab.tab_rev));
        out.insert("eval_rev".to_owned(), Value::from(outcome.tab.eval_rev));
        out.insert(
            "workbook_rev".to_owned(),
            Value::from(outcome.workbook_rev),
        );
        out.insert("lines".to_owned(), build_sanitized_lines(&eval));
        out.insert(
            "kpi".to_owned(),
            eval.kpi
                .as_deref()
                .map_or(Value::Null, |k| Value::String(sanitize_single_line(k))),
        );
        out.insert("vars".to_owned(), build_sanitized_vars(&eval));
        out.insert("error_count".to_owned(), Value::from(eval.error_count as u64));
        out.insert("steps_used".to_owned(), Value::from(eval.steps_used as u64));
        out.insert(
            "sha256".to_owned(),
            Value::String(outcome.tab.last_written_sha256),
        );
        Ok((out, true))
    }

    fn handle_eval(&self, args: &Map<String, Value>) -> Result<Map<String, Value>, ErrorObject> {
        reject_unknown_args(args, &["text", "expr"])?;
        let text_opt = optional_string_arg(args, "text")?;
        let expr_opt = optional_string_arg(args, "expr")?;

        let combined: String = match (text_opt, expr_opt) {
            (Some(t), Some(e)) => {
                if t.is_empty() {
                    e.to_owned()
                } else if e.is_empty() {
                    t.to_owned()
                } else if t.ends_with('\n') {
                    format!("{t}{e}")
                } else {
                    format!("{t}\n{e}")
                }
            }
            (Some(t), None) => t.to_owned(),
            (None, Some(e)) => e.to_owned(),
            (None, None) => {
                return Err(typed_error(
                    ErrorCode::InvalidParams,
                    "InvalidParams",
                    "calc.eval requires 'text' and/or 'expr'".to_owned(),
                ));
            }
        };

        let _ = validate_tab_source(&combined).map_err(map_limit_error)?;
        let eval = evaluate_tab(&combined).map_err(map_core_error)?;
        Ok(build_eval_preview_payload(&eval))
    }

    fn resolve_wb_and_tab_ids(
        &self,
        args: &Map<String, Value>,
    ) -> Result<(WorkbookId, TabId), ErrorObject> {
        let active = self
            .store
            .active_workbook_summary()
            .map_err(map_store_error)?;

        let wb_str = match optional_string_arg(args, "wb_id")? {
            Some(raw) => raw.to_owned(),
            None => active
                .as_ref()
                .map_or_else(|| DEFAULT_WORKBOOK_ID.to_owned(), |(wb, _)| wb.wb_id.clone()),
        };
        let wb_id = WorkbookId::parse(&wb_str).map_err(map_store_error)?;

        let tab_str = match optional_string_arg(args, "tab_id")? {
            Some(raw) => raw.to_owned(),
            None => match self.store.get_workbook(&wb_id).map_err(map_store_error)? {
                Some(wb) => wb.active_tab_id,
                None => DEFAULT_TAB_ID.to_owned(),
            },
        };
        let tab_id = TabId::parse(&tab_str).map_err(map_store_error)?;
        Ok((wb_id, tab_id))
    }

    /// Builds a bounded (`<= 4_096` bytes), sanitized `calc.status` `StateTable` publication.
    pub fn build_status_state_publish(&self) -> Result<StatePublishParams, CtlError> {
        let active = self
            .store
            .active_workbook_summary()
            .map_err(|err| CtlError::InvalidFrame(format!("calc store summary failed: {err}")))?;
        let payload = build_status_map(active.as_ref());
        let error_count = payload
            .get("error_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let summary_state = if error_count > 0 {
            SummaryState::Alert
        } else {
            SummaryState::Idle
        };

        let params = StatePublishParams {
            service_id: CALC_SERVICE_ID.to_owned(),
            key: CALC_STATUS_STATE_KEY.to_owned(),
            summary_state: Some(summary_state),
            payload,
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
        };
        let encoded_len = serde_json::to_vec(&params.payload)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if encoded_len > MAX_STATE_PAYLOAD_BYTES {
            return Err(CtlError::InvalidParams(format!(
                "calc.status payload {encoded_len} bytes exceeds MAX_STATE_PAYLOAD_BYTES ({MAX_STATE_PAYLOAD_BYTES})"
            )));
        }
        params.validate()?;
        Ok(params)
    }
}

fn build_status_map(
    active: Option<&(crate::store::WorkbookRecord, crate::store::TabRecord)>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "service_id".to_owned(),
        Value::String(CALC_SERVICE_ID.to_owned()),
    );
    out.insert("zone".to_owned(), Value::String("B1".to_owned()));
    out.insert(
        "caps".to_owned(),
        serde_json::to_value(CalcCaps::default()).unwrap_or_else(|_| {
            json!({
                "max_tab_bytes": MAX_TAB_BYTES,
                "max_tab_lines": MAX_TAB_LINES,
                "max_state_payload_bytes": MAX_STATE_PAYLOAD_BYTES,
            })
        }),
    );

    if let Some((wb, tab)) = active {
        let (kpi, error_count) = match evaluate_tab(&tab.source_text) {
            Ok(eval) => (
                eval.kpi.as_deref().map(sanitize_single_line),
                eval.error_count as u64,
            ),
            Err(_) => (None, 1u64),
        };
        let clean_wb_id = sanitize_single_line(&wb.wb_id);
        let clean_wb_title = sanitize_single_line(&wb.title);
        let clean_tab_id = sanitize_single_line(&tab.tab_id);
        let clean_tab_title = sanitize_single_line(&tab.title);

        out.insert(
            "active_wb_id".to_owned(),
            Value::String(truncate_utf8_bytes(&clean_wb_id, 64).to_owned()),
        );
        out.insert(
            "active_wb_title".to_owned(),
            Value::String(truncate_utf8_bytes(&clean_wb_title, MAX_STATUS_TEXT_BYTES).to_owned()),
        );
        out.insert(
            "active_tab_id".to_owned(),
            Value::String(truncate_utf8_bytes(&clean_tab_id, 64).to_owned()),
        );
        out.insert(
            "active_tab_title".to_owned(),
            Value::String(truncate_utf8_bytes(&clean_tab_title, MAX_STATUS_TEXT_BYTES).to_owned()),
        );
        out.insert("workbook_rev".to_owned(), Value::from(wb.workbook_rev));
        out.insert("tab_rev".to_owned(), Value::from(tab.tab_rev));
        out.insert("eval_rev".to_owned(), Value::from(tab.eval_rev));
        out.insert("tab_count".to_owned(), Value::from(wb.tab_count as u64));
        out.insert("error_count".to_owned(), Value::from(error_count));
        out.insert(
            "active_kpi".to_owned(),
            kpi.map_or(Value::Null, |k| {
                Value::String(truncate_utf8_bytes(&k, MAX_STATUS_TEXT_BYTES).to_owned())
            }),
        );
    } else {
        out.insert("active_wb_id".to_owned(), Value::Null);
        out.insert("active_tab_id".to_owned(), Value::Null);
        out.insert("workbook_rev".to_owned(), Value::from(0u64));
        out.insert("tab_rev".to_owned(), Value::from(0u64));
        out.insert("eval_rev".to_owned(), Value::from(0u64));
        out.insert("tab_count".to_owned(), Value::from(0u64));
        out.insert("error_count".to_owned(), Value::from(0u64));
        out.insert("active_kpi".to_owned(), Value::Null);
    }

    out
}

fn reject_unknown_args(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), ErrorObject> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            let safe_key = sanitize_single_line(key);
            let bounded_key = truncate_utf8_bytes(&safe_key, 64);
            return Err(typed_error(
                ErrorCode::InvalidParams,
                "InvalidParams",
                format!("unexpected argument '{bounded_key}'"),
            ));
        }
    }
    Ok(())
}

fn optional_string_arg<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ErrorObject> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(typed_error(
            ErrorCode::InvalidParams,
            "InvalidParams",
            format!("argument '{key}' must be a string"),
        )),
    }
}

fn required_string_arg<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a str, ErrorObject> {
    optional_string_arg(args, key)?.ok_or_else(|| {
        typed_error(
            ErrorCode::InvalidParams,
            "InvalidParams",
            format!("missing required string argument '{key}'"),
        )
    })
}

fn required_u64_arg(args: &Map<String, Value>, key: &str) -> Result<u64, ErrorObject> {
    match args.get(key) {
        Some(v) => v.as_u64().ok_or_else(|| {
            typed_error(
                ErrorCode::InvalidParams,
                "InvalidParams",
                format!("argument '{key}' must be a non-negative integer"),
            )
        }),
        None => Err(typed_error(
            ErrorCode::InvalidParams,
            "InvalidParams",
            format!("missing required integer argument '{key}'"),
        )),
    }
}

fn typed_error(code: ErrorCode, kind: &str, message: String) -> ErrorObject {
    let mut data = Map::new();
    data.insert("kind".to_owned(), Value::String(kind.to_owned()));
    sanitize_error_object(ErrorObject::new(code, message).with_data(data))
}

fn sanitize_error_value(val: &mut Value) {
    match val {
        Value::String(s) => {
            let clean = sanitize_single_line(s);
            *s = truncate_utf8_bytes(&clean, MAX_ERROR_DATA_STRING_BYTES).to_owned();
        }
        Value::Array(items) => {
            for item in items {
                sanitize_error_value(item);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                sanitize_error_value(v);
            }
        }
        _ => {}
    }
}

/// Ensures every outbound `ErrorObject` obeys `owo_ctl::ErrorObject::validate()` (`1..=1024`
/// bytes, zero forbidden control/bidi characters in `message` or `data`).
fn sanitize_error_object(mut err: ErrorObject) -> ErrorObject {
    let clean = sanitize_single_line(&err.message);
    let bounded = truncate_utf8_bytes(&clean, MAX_ERROR_MESSAGE_BYTES);
    err.message = if bounded.is_empty() {
        "calc error".to_owned()
    } else {
        bounded.to_owned()
    };
    if let Some(ref mut data) = err.data {
        for v in data.values_mut() {
            sanitize_error_value(v);
        }
    }
    err
}

fn map_limit_error(err: LimitError) -> ErrorObject {
    match &err {
        LimitError::PayloadTooLarge { bytes, max_bytes } => {
            let mut data = Map::new();
            data.insert(
                "kind".to_owned(),
                Value::String("PayloadTooLarge".to_owned()),
            );
            data.insert("bytes".to_owned(), Value::from(*bytes as u64));
            data.insert("max_bytes".to_owned(), Value::from(*max_bytes as u64));
            sanitize_error_object(
                ErrorObject::new(ErrorCode::InvalidParams, err.to_string()).with_data(data),
            )
        }
        LimitError::LineLimitExceeded { lines, max_lines } => {
            let mut data = Map::new();
            data.insert(
                "kind".to_owned(),
                Value::String("LineLimitExceeded".to_owned()),
            );
            data.insert("lines".to_owned(), Value::from(*lines as u64));
            data.insert("max_lines".to_owned(), Value::from(*max_lines as u64));
            sanitize_error_object(
                ErrorObject::new(ErrorCode::InvalidParams, err.to_string()).with_data(data),
            )
        }
    }
}

fn map_core_error(err: CoreError) -> ErrorObject {
    match err {
        CoreError::Limit(lim) => map_limit_error(lim),
        CoreError::EvalStepBudgetExceeded { max_steps } => {
            let mut data = Map::new();
            data.insert(
                "kind".to_owned(),
                Value::String("EvalStepBudgetExceeded".to_owned()),
            );
            data.insert("max_steps".to_owned(), Value::from(max_steps as u64));
            sanitize_error_object(
                ErrorObject::new(
                    ErrorCode::ResourceExhausted,
                    format!("evaluation exceeded MAX_EVAL_STEPS_PER_TAB ({max_steps})"),
                )
                .with_data(data),
            )
        }
        other => typed_error(ErrorCode::InvalidParams, "CoreError", other.to_string()),
    }
}

fn map_store_error(err: StoreError) -> ErrorObject {
    match err {
        StoreError::Limit(lim) => map_limit_error(lim),
        StoreError::Conflict { expected, actual } => {
            let mut data = Map::new();
            data.insert("kind".to_owned(), Value::String("Conflict".to_owned()));
            data.insert("expected_tab_rev".to_owned(), Value::from(expected));
            data.insert("actual_tab_rev".to_owned(), Value::from(actual));
            sanitize_error_object(
                ErrorObject::new(
                    ErrorCode::Conflict,
                    format!("CAS conflict: expected tab_rev {expected}, actual {actual}"),
                )
                .with_data(data),
            )
        }
        StoreError::InvalidIdentifier | StoreError::InvalidPath(_) => {
            typed_error(ErrorCode::InvalidParams, "InvalidParams", err.to_string())
        }
        StoreError::WorkbookNotFound(_) | StoreError::TabNotFound { .. } => {
            typed_error(ErrorCode::InvalidParams, "NotFound", err.to_string())
        }
        StoreError::TabLimitExceeded { .. } => typed_error(
            ErrorCode::ResourceExhausted,
            "TabLimitExceeded",
            err.to_string(),
        ),
        StoreError::SymlinkRefused(_) => typed_error(
            ErrorCode::PolicyDenied,
            "SymlinkRefused",
            err.to_string(),
        ),
        StoreError::Backend(_) => {
            typed_error(ErrorCode::InternalError, "StorageError", err.to_string())
        }
    }
}

// ---------------------------------------------------------------------------
// Sync OwO Control Daemon Host Loop (`DaemonHost` + `ProductDaemonRunner`)
// ---------------------------------------------------------------------------

/// Outbound-only sync `owod.sock` daemon runner wrapping [`CalcService`].
pub struct CalcDaemon;

impl CalcDaemon {
    /// Connects to `owod.sock`, registers `service_id = "calc"`, publishes initial `calc.status`,
    /// and serves RPCs with automatic reconnect and `0 Hz` idle blocking via `FdPoller`.
    pub fn run_reconnecting_with_wake<S: WorkbookStore>(
        socket_path: &Path,
        mut service: CalcService<S>,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<(), CtlError> {
        let mut last_logged_err: Option<String> = None;
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x4341_4C43_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket_path);

        let exit = runner.run_stateful(
            shutdown,
            &mut service,
            |svc, session_state| {
                match connect_and_register(socket_path, Duration::from_secs(2), svc, session_state) {
                    Ok(host) => {
                        last_logged_err = None;
                        Ok(host)
                    }
                    Err(ctl_err) => {
                        let msg = ctl_err.to_string();
                        if last_logged_err.as_deref() != Some(msg.as_str()) {
                            eprintln!("owo-calcd: hub connect/register failed: {msg}");
                            last_logged_err = Some(msg);
                        }
                        Err(DaemonStepError::<CtlError>::Ctl(ctl_err))
                    }
                }
            },
            |svc, session_state, host| {
                host.run_and_save_state(session_state, |host| {
                    if let Some(exit) = host.take_pending_exit() {
                        return Ok(exit);
                    }
                    match serve_session(host, svc, shutdown, wake_fd) {
                        Ok(exit) => Ok(exit),
                        Err(err) if err.is_peer_closed() => Ok(SessionExit::Disconnected),
                        Err(err) => Err(DaemonStepError::<CtlError>::Ctl(err)),
                    }
                })
            },
        )?;

        if exit == RunnerExit::SecurityHalted {
            return Err(CtlError::PeerAuth(
                runner.last_error().map_or_else(
                    || "hub peer security check failed".to_owned(),
                    ToString::to_string,
                ),
            ));
        }
        Ok(())
    }
}

fn connect_and_register<S: WorkbookStore>(
    socket_path: &Path,
    timeout: Duration,
    service: &CalcService<S>,
    session_state: &mut DaemonSessionState,
) -> Result<DaemonHost<UnixStream>, CtlError> {
    let hello = HelloParams::product(
        CALC_SERVICE_ID,
        env!("CARGO_PKG_VERSION"),
        &["state"],
        &[FEATURE_RPC_CANCEL],
    );
    let (host, ()) = DaemonHost::connect_and_init_with_state(
        socket_path,
        timeout,
        &PeerAuthPolicy::default(),
        &hello,
        session_state,
        |host| -> Result<(), CtlError> {
            host.set_drain_unexpected_stream_fds(true);
            let abilities = calc_ability_manifest();
            abilities.validate()?;
            let reg = RegisterParams {
                service_id: CALC_SERVICE_ID.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid: std::process::id(),
                host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
                capabilities: vec!["state".to_owned()],
                abilities,
                extra: Map::new(),
            };
            if let Err(err) = host.register(&reg).map(|_| ()) {
                if host.has_pending_exit() {
                    return Ok(());
                }
                return Err(err);
            }
            if host.has_pending_exit() {
                return Ok(());
            }
            publish_status_on(host, service)?;
            Ok(())
        },
    )?;
    Ok(host)
}

fn serve_session<S: WorkbookStore>(
    host: &mut DaemonHost<UnixStream>,
    service: &mut CalcService<S>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
) -> Result<SessionExit, CtlError> {
    let outcome = host.run_reactor::<CtlError, _, _>(
        shutdown,
        wake_fd,
        |_| {},
        |host, step| match step {
            HostStep::Tick => {
                let idle_timeout = if wake_fd.is_some() {
                    None
                } else {
                    Some(Duration::from_millis(50))
                };
                Ok(StepAction::Wait(idle_timeout))
            }
            HostStep::Event(ev) => match handle_host_event(host, service, ev)? {
                Some(exit) => Ok(StepAction::Exit(exit)),
                None => Ok(StepAction::Continue),
            },
        },
    )?;
    Ok(outcome.exit)
}

fn handle_host_event<S: WorkbookStore>(
    host: &mut DaemonHost<UnixStream>,
    service: &mut CalcService<S>,
    event: HostEvent,
) -> Result<Option<SessionExit>, CtlError> {
    match event {
        HostEvent::Exit(exit) => Ok(Some(exit)),
        HostEvent::Request { id, method, params } => {
            if method != "service.call" {
                host.reply_err(
                    id,
                    typed_error(
                        ErrorCode::MethodNotFound,
                        "MethodNotFound",
                        format!("owo-calcd does not handle request method '{method}'"),
                    ),
                )?;
                return Ok(None);
            }
            let call = match ForwardedServiceCall::from_params_map(params) {
                Ok(c) => c,
                Err(err) => {
                    host.reply_err(id, sanitize_error_object(err.to_error_object()))?;
                    return Ok(None);
                }
            };
            match service.dispatch_call(&call) {
                Ok((result, mutated)) => {
                    if mutated {
                        if let Err(err) = publish_status_on(host, service) {
                            if err.is_peer_closed() {
                                return Err(err);
                            }
                            eprintln!("owo-calcd: calc.status publish failed: {err}");
                        }
                    }
                    match host.reply_ok(id, result) {
                        Ok(()) => {}
                        Err(CtlError::FrameTooLarge { len, max }) => {
                            host.reply_err(
                                id,
                                typed_error(
                                    ErrorCode::FrameTooLarge,
                                    "FrameTooLarge",
                                    format!(
                                        "calc reply payload ({len} bytes) exceeded MAX_FRAME_BYTES ({max})"
                                    ),
                                ),
                            )?;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(error) => {
                    host.reply_err(id, sanitize_error_object(error))?;
                }
            }
            Ok(None)
        }
        HostEvent::Response(_) | HostEvent::Notify { .. } | HostEvent::StreamOpen(_) => Ok(None),
    }
}

fn publish_status_on<S: WorkbookStore>(
    host: &mut DaemonHost<UnixStream>,
    service: &CalcService<S>,
) -> Result<(), CtlError> {
    let params = service.build_status_state_publish()?;
    let val = serde_json::to_value(&params)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize calc.status: {err}")))?;
    let Value::Object(map) = val else {
        return Err(CtlError::InvalidFrame(
            "calc.status StatePublishParams did not serialize to object".to_owned(),
        ));
    };
    host.send_notify("state.publish", map)
}
