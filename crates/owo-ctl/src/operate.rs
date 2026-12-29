//! Shared Almanac Ch 3 (Operate) control-plane primitives:
//! - Deterministic canonical JSON + SHA-256 argument digests
//! - Caller `idempotency_key` generation preserving explicit caller keys
//! - Kernel-stamped caller identity & inbound `ForwardedServiceCall` parsing
//! - Bounded, monotonic-TTL owner `IdempotencyTable` (`InFlight` / `Completed` / `Conflict`)
//! - Uniform `<service_id>.applied_config` (`applied_config_rev` / `config_apply_error`) tracker
//! - Hardened `0700`/`0600` `O_NOFOLLOW` Pillar 5 single-use `ApprovalRecord` persistence

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{CtlError, ErrorCode, ErrorObject, ErrorReason, is_valid_approval_id};
use crate::hash::{bytes_to_lower_hex, sha256_hex};
use crate::model::{
    ConfigSetEntry, PeerRole, StatePublishParams, is_valid_service_id, validate_call_stack,
};
use crate::sqlite_fs::{ensure_dir_0700, open_regular_nofollow, write_atomic_0600};

/// Default maximum retained entries in [`IdempotencyTable`].
pub const DEFAULT_IDEMPOTENCY_CAPACITY: usize = 1_024;

/// Default monotonic TTL (`5 min`) for completed [`IdempotencyTable`] entries.
pub const DEFAULT_IDEMPOTENCY_TTL_MS: u64 = 300_000;

/// Default validity window (`5 min`) for minted Pillar 5 single-use approval records.
pub const DEFAULT_APPROVAL_TTL_MS: u64 = 300_000;

/// Canonical directory name under `$OWO_HOME/global/` (or isolated hub root) for Pillar 5 approval files.
pub const APPROVALS_DIR_NAME: &str = "approvals";

/// Canonical `StateTable` key suffix for live applied config revision telemetry (`<service_id>.applied_config`).
pub const APPLIED_CONFIG_STATE_SUFFIX: &str = "applied_config";

/// Maximum length of sanitized `config_apply_error` published in `StateTable` (keeps well under 4 KiB).
pub const MAX_CONFIG_APPLY_ERROR_BYTES: usize = 512;

/// Maximum serialized size of a single Pillar 5 approval record file (`16 KiB`).
const MAX_APPROVAL_FILE_BYTES: usize = 16_384;

/// Maximum length of an `idempotency_key` wire field (`owo-ctl` v2 contract).
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

static IDEMPOTENCY_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Canonical JSON & SHA-256 Digests
// ---------------------------------------------------------------------------

/// Serializes `value` into deterministic compact canonical JSON (object keys sorted by UTF-8 bytes).
#[must_use]
pub fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical_json(&mut out, value);
    out
}

fn write_canonical_json(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(num) => out.extend_from_slice(num.to_string().as_bytes()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.extend_from_slice(encoded.as_bytes());
            } else {
                out.extend_from_slice(b"\"\"");
            }
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(out, item);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push(b'{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                if let Ok(encoded_key) = serde_json::to_string(k) {
                    out.extend_from_slice(encoded_key.as_bytes());
                } else {
                    out.extend_from_slice(b"\"\"");
                }
                out.push(b':');
                write_canonical_json(out, v);
            }
            out.push(b'}');
        }
    }
}

/// Computes the canonical 64-character lowercase SHA-256 hex digest of a `service.call` arguments map.
#[must_use]
pub fn canonical_args_digest(arguments: &Map<String, Value>) -> String {
    let mut bytes = Vec::new();
    write_canonical_json(&mut bytes, &Value::Object(arguments.clone()));
    sha256_hex(&bytes)
}

/// Computes the canonical 64-character lowercase SHA-256 hex digest of raw `service.call` JSON object text.
///
/// Parses the JSON object only on cold paths (`requires_approval == true` or explicit `approval_token`)
/// so the zero-parse `&RawValue` hot path stays untouched for unapproved standard calls.
pub fn canonical_raw_args_digest(raw_args_json: &str) -> Result<String, CtlError> {
    let parsed: Value = serde_json::from_str(raw_args_json)
        .map_err(|err| CtlError::InvalidParams(format!("invalid service.call arguments: {err}")))?;
    let Value::Object(map) = parsed else {
        return Err(CtlError::InvalidParams(
            "service.call arguments must be a JSON object".into(),
        ));
    };
    Ok(canonical_args_digest(&map))
}

/// Computes the canonical sorted key list and SHA-256 hex digest for a `config.set` entry batch.
#[must_use]
pub fn canonical_config_entries_binding(entries: &[ConfigSetEntry]) -> (String, String) {
    let mut sorted: BTreeMap<&str, &Value> = BTreeMap::new();
    for entry in entries {
        sorted.insert(entry.key.as_str(), &entry.value);
    }
    let keys_csv: String = sorted.keys().copied().collect::<Vec<_>>().join(",");
    let mut canonical_arr = Vec::with_capacity(sorted.len());
    for (k, v) in sorted {
        let mut obj = Map::new();
        obj.insert("key".to_owned(), Value::String(k.to_owned()));
        obj.insert("value".to_owned(), v.clone());
        canonical_arr.push(Value::Object(obj));
    }
    let bytes = canonical_json_bytes(&Value::Array(canonical_arr));
    (keys_csv, sha256_hex(&bytes))
}

// ---------------------------------------------------------------------------
// Caller Idempotency Key Generation
// ---------------------------------------------------------------------------

/// Generates a unique printable-ASCII `idempotency_key` (`<= 128` bytes) for a mutating `service.call`.
///
/// Format: `ik_<sanitized_prefix>_<pid>_<unix_ms_hex>_<seq_hex>`.
#[must_use]
pub fn generate_idempotency_key(prefix: &str) -> String {
    let mut clean_prefix = String::with_capacity(prefix.len().min(32));
    for b in prefix.bytes() {
        if clean_prefix.len() >= 32 {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            clean_prefix.push(char::from(b.to_ascii_lowercase()));
        } else {
            clean_prefix.push('_');
        }
    }
    if clean_prefix.is_empty() {
        clean_prefix.push_str("op");
    }
    let pid = std::process::id().max(1);
    let ts_ms = now_unix_ms();
    let seq = IDEMPOTENCY_SEQ.fetch_add(1, Ordering::Relaxed);
    let key = format!("ik_{clean_prefix}_{pid}_{ts_ms:x}_{seq:x}");
    if key.len() <= MAX_IDEMPOTENCY_KEY_LEN {
        key
    } else {
        key[..MAX_IDEMPOTENCY_KEY_LEN].to_owned()
    }
}

/// Validates a wire `idempotency_key` (`1..=128` printable ASCII bytes, no control chars).
pub fn validate_idempotency_key(key: &str) -> Result<(), CtlError> {
    if key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_LEN
        || key.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(CtlError::InvalidParams(
            "invalid idempotency_key: expected 1..=128 printable ASCII bytes".into(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Kernel-Stamped Caller Metadata & Inbound Forwarded Service Call
// ---------------------------------------------------------------------------

/// Kernel-verified caller identity stamped by `owod` on every forwarded `service.call`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CallerIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<PeerRole>,
}

impl CallerIdentity {
    /// Returns a stable canonical string keying `(role, service_id, pid)` across reconnects
    /// from the same caller process while isolating distinct processes and services.
    #[must_use]
    pub fn canonical_key(&self) -> String {
        let role = match self.role {
            Some(PeerRole::Client) => "client",
            Some(PeerRole::Product) => "product",
            None => "unknown",
        };
        let svc = self.service_id.as_deref().unwrap_or("-");
        let pid = self.pid.unwrap_or(0);
        format!("{role}:{svc}:{pid}")
    }
}

/// Typed inbound `service.call` payload forwarded by `owod` to the owning product daemon.
///
/// Unlike caller-submitted [`crate::ServiceCallParams`] (which enforces `deny_unknown_fields` so
/// callers cannot spoof kernel metadata), this struct decodes the verified `caller_pid`,
/// `caller_service_id`, and `caller_role` fields stamped by `owod`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardedServiceCall {
    pub service_id: String,
    pub action: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_stack: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_service_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_role: Option<PeerRole>,
}

impl ForwardedServiceCall {
    /// Parses and validates an inbound `service.call` parameter map.
    pub fn from_params_map(params: Map<String, Value>) -> Result<Self, CtlError> {
        if let Some(args_val) = params.get("arguments")
            && !args_val.is_null()
            && !args_val.is_object()
        {
            return Err(CtlError::InvalidParams(
                "service.call arguments must be a JSON object".into(),
            ));
        }
        let mut normalized = params;
        if normalized.get("arguments").is_some_and(Value::is_null) {
            normalized.insert("arguments".to_owned(), Value::Object(Map::new()));
        }
        let parsed: Self = serde_json::from_value(Value::Object(normalized))
            .map_err(|err| CtlError::InvalidParams(format!("invalid service.call params: {err}")))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates target service, action syntax, optional `idempotency_key`, and optional `approval_token`.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_service_id(&self.service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{}'",
                self.service_id
            )));
        }
        if self.action.is_empty()
            || self.action.len() > 64
            || !self
                .action
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            || !self.action.as_bytes()[0].is_ascii_lowercase()
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service.call action '{}'",
                self.action
            )));
        }
        if let Some(ref key) = self.idempotency_key {
            validate_idempotency_key(key)?;
        }
        if let Some(ref token) = self.approval_token
            && !is_valid_approval_id(token)
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_token '{token}'"
            )));
        }
        Ok(())
    }

    /// Returns the kernel-stamped [`CallerIdentity`] carried by this forwarded call.
    #[must_use]
    pub fn caller_identity(&self) -> CallerIdentity {
        CallerIdentity {
            pid: self.caller_pid,
            service_id: self.caller_service_id.clone(),
            role: self.caller_role,
        }
    }

    /// Validates `call_stack` for re-forwarding to a downstream `target_service`.
    pub fn next_call_stack_for(&self, target_service: &str) -> Result<Vec<String>, CtlError> {
        validate_call_stack(&self.call_stack, target_service)
    }
}

// ---------------------------------------------------------------------------
// Bounded Monotonic-TTL Owner Idempotency Table
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IdempotencyCompositeKey {
    caller_key: String,
    action: String,
    idempotency_key: String,
}

#[derive(Debug, Clone)]
enum IdempotencyEntryState {
    InFlight,
    CompletedOk(Map<String, Value>),
    CompletedErr(ErrorObject),
}

#[derive(Debug, Clone)]
struct IdempotencyEntry {
    args_digest: String,
    inserted_at_ms: u64,
    state: IdempotencyEntryState,
}

/// Reservation token returned by [`IdempotencyTable::begin`] when the caller should execute the
/// action and then call [`IdempotencyTable::complete_ok`], [`IdempotencyTable::complete_err`], or
/// [`IdempotencyTable::abort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyReservation {
    key: IdempotencyCompositeKey,
    args_digest: String,
}

/// Decision produced by [`IdempotencyTable::begin`] before executing a product action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyDecision {
    /// Fresh key (or expired prior entry): execute the action and settle via `reservation`.
    Execute(IdempotencyReservation),
    /// Exact duplicate of an already-committed successful call: return cached result with 0 effects.
    ReplayOk(Map<String, Value>),
    /// Exact duplicate of an already-completed non-retryable failure: return cached error.
    ReplayErr(ErrorObject),
    /// Same key + same arguments is currently in flight: return retryable conflict.
    InFlight(ErrorObject),
    /// Same key reused with different arguments: fail closed with `CONFLICT` and 0 effects.
    Conflict(ErrorObject),
}

/// Bounded, monotonic-TTL idempotency deduplication and reconciliation table embedded in shared
/// `DaemonHost` / `TokioDaemonHost` seams.
#[derive(Debug)]
pub struct IdempotencyTable {
    capacity: usize,
    ttl_ms: u64,
    entries: HashMap<IdempotencyCompositeKey, IdempotencyEntry>,
    order: VecDeque<IdempotencyCompositeKey>,
}

impl Default for IdempotencyTable {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CAPACITY, DEFAULT_IDEMPOTENCY_TTL_MS)
    }
}

impl IdempotencyTable {
    /// Creates an [`IdempotencyTable`] bounded to `capacity` entries (min `1`) and `ttl_ms` monotonic ms.
    #[must_use]
    pub fn new(capacity: usize, ttl_ms: u64) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            ttl_ms,
            entries: HashMap::with_capacity(cap.min(64)),
            order: VecDeque::with_capacity(cap.min(64)),
        }
    }

    /// Returns the number of live (non-evicted) entries currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entries are currently retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Evicts entries whose monotonic age `>= ttl_ms`.
    pub fn prune_expired(&mut self, now_mono_ms: u64) {
        if self.ttl_ms == 0 {
            self.entries.retain(|_, entry| matches!(entry.state, IdempotencyEntryState::InFlight));
            self.order.retain(|k| self.entries.contains_key(k));
            return;
        }
        let ttl = self.ttl_ms;
        self.entries.retain(|_, entry| {
            matches!(entry.state, IdempotencyEntryState::InFlight)
                || now_mono_ms.saturating_sub(entry.inserted_at_ms) < ttl
        });
        self.order.retain(|k| self.entries.contains_key(k));
    }

    fn evict_one_if_full(&mut self) {
        if self.entries.len() < self.capacity {
            return;
        }
        // Prefer evicting the oldest completed entry so in-flight reservations stay protected.
        if let Some(pos) = self.order.iter().position(|k| {
            self.entries
                .get(k)
                .is_some_and(|e| !matches!(e.state, IdempotencyEntryState::InFlight))
        }) && let Some(victim) = self.order.remove(pos)
        {
            self.entries.remove(&victim);
            return;
        }
        if let Some(victim) = self.order.pop_front() {
            self.entries.remove(&victim);
        }
    }

    /// Evaluates `(caller, action, idempotency_key, arguments)` at monotonic time `now_mono_ms`.
    pub fn begin(
        &mut self,
        caller: &CallerIdentity,
        action: &str,
        idempotency_key: &str,
        arguments: &Map<String, Value>,
        now_mono_ms: u64,
    ) -> IdempotencyDecision {
        self.prune_expired(now_mono_ms);
        let key = IdempotencyCompositeKey {
            caller_key: caller.canonical_key(),
            action: action.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
        };
        let digest = canonical_args_digest(arguments);

        if let Some(existing) = self.entries.get(&key) {
            if existing.args_digest != digest {
                let mut data = Map::new();
                data.insert(
                    "reason".into(),
                    Value::String("idempotency_args_mismatch".into()),
                );
                data.insert(
                    "idempotency_key".into(),
                    Value::String(idempotency_key.to_owned()),
                );
                return IdempotencyDecision::Conflict(
                    ErrorObject::new(
                        ErrorCode::Conflict,
                        format!(
                            "idempotency_key '{idempotency_key}' was already used for '{action}' with different arguments"
                        ),
                    )
                    .with_data(data),
                );
            }
            return match &existing.state {
                IdempotencyEntryState::InFlight => IdempotencyDecision::InFlight(
                    ErrorObject::new(
                        ErrorCode::Conflict,
                        format!(
                            "operation '{action}' with idempotency_key '{idempotency_key}' is already in flight"
                        ),
                    )
                    .with_retryable(true)
                    .with_reason(ErrorReason::Unknown("idempotency_in_flight".into())),
                ),
                IdempotencyEntryState::CompletedOk(res) => {
                    IdempotencyDecision::ReplayOk(res.clone())
                }
                IdempotencyEntryState::CompletedErr(err) => {
                    IdempotencyDecision::ReplayErr(err.clone())
                }
            };
        }

        self.evict_one_if_full();
        self.entries.insert(
            key.clone(),
            IdempotencyEntry {
                args_digest: digest.clone(),
                inserted_at_ms: now_mono_ms,
                state: IdempotencyEntryState::InFlight,
            },
        );
        self.order.push_back(key.clone());
        IdempotencyDecision::Execute(IdempotencyReservation {
            key,
            args_digest: digest,
        })
    }

    /// Commits a successful response for `reservation` so matching retries replay it cleanly.
    pub fn complete_ok(
        &mut self,
        reservation: IdempotencyReservation,
        result: Map<String, Value>,
        now_mono_ms: u64,
    ) {
        if let Some(entry) = self.entries.get_mut(&reservation.key) {
            entry.inserted_at_ms = now_mono_ms;
            entry.state = IdempotencyEntryState::CompletedOk(result);
        } else {
            self.evict_one_if_full();
            self.entries.insert(
                reservation.key.clone(),
                IdempotencyEntry {
                    args_digest: reservation.args_digest,
                    inserted_at_ms: now_mono_ms,
                    state: IdempotencyEntryState::CompletedOk(result),
                },
            );
            self.order.push_back(reservation.key);
        }
    }

    /// Settles a failed execution: retryable or `ApprovalRequired` pre-commit rejections abort the
    /// reservation so a subsequent approved/recovered attempt can proceed; deterministic terminal
    /// errors are cached for replay consistency.
    pub fn complete_err(
        &mut self,
        reservation: IdempotencyReservation,
        error: ErrorObject,
        now_mono_ms: u64,
    ) {
        if error.retryable || error.code == ErrorCode::ApprovalRequired {
            self.abort(reservation);
            return;
        }
        if let Some(entry) = self.entries.get_mut(&reservation.key) {
            entry.inserted_at_ms = now_mono_ms;
            entry.state = IdempotencyEntryState::CompletedErr(error);
        }
    }

    /// Releases an `InFlight` reservation without caching a result.
    pub fn abort(&mut self, reservation: IdempotencyReservation) {
        if self.entries.remove(&reservation.key).is_some() {
            self.order.retain(|k| k != &reservation.key);
        }
    }

    /// Synchronously executes `handler` with full idempotency deduplication when `call.idempotency_key`
    /// is present, or runs `handler` directly when omitted.
    pub fn run_call<F>(
        &mut self,
        call: &ForwardedServiceCall,
        now_mono_ms: u64,
        handler: F,
    ) -> Result<Map<String, Value>, ErrorObject>
    where
        F: FnOnce(&ForwardedServiceCall) -> Result<Map<String, Value>, ErrorObject>,
    {
        let Some(key) = call.idempotency_key.as_deref() else {
            return handler(call);
        };
        let caller = call.caller_identity();
        match self.begin(&caller, &call.action, key, &call.arguments, now_mono_ms) {
            IdempotencyDecision::ReplayOk(res) => Ok(res),
            IdempotencyDecision::ReplayErr(err)
            | IdempotencyDecision::InFlight(err)
            | IdempotencyDecision::Conflict(err) => Err(err),
            IdempotencyDecision::Execute(reservation) => match handler(call) {
                Ok(res) => {
                    self.complete_ok(reservation, res.clone(), now_mono_ms);
                    Ok(res)
                }
                Err(err) => {
                    self.complete_err(reservation, err.clone(), now_mono_ms);
                    Err(err)
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Live `applied_config_rev` StateTable Publication Tracker
// ---------------------------------------------------------------------------

/// Returns the canonical `StateTable` key for a product's applied config revision
/// (`"<service_id>.applied_config"`).
#[must_use]
pub fn applied_config_state_key(service_id: &str) -> String {
    format!("{service_id}.{APPLIED_CONFIG_STATE_SUFFIX}")
}

/// Tracks a product's last successfully applied `config_rev` separately from failed reload attempts
/// so saved `config_rev` vs live running behavior drift is always observable in `StateTable`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigApplyTracker {
    applied_config_rev: Option<u64>,
    failed_config_rev: Option<u64>,
    config_apply_error: Option<String>,
}

impl ConfigApplyTracker {
    /// Creates an empty tracker with no applied revision yet recorded.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            applied_config_rev: None,
            failed_config_rev: None,
            config_apply_error: None,
        }
    }

    /// Returns the last successfully applied `config_rev`.
    #[must_use]
    pub const fn applied_config_rev(&self) -> Option<u64> {
        self.applied_config_rev
    }

    /// Returns the last failed reload error, if the most recent apply failed.
    #[must_use]
    pub fn config_apply_error(&self) -> Option<&str> {
        self.config_apply_error.as_deref()
    }

    /// Returns the target `config_rev` that failed to apply, if any.
    #[must_use]
    pub const fn failed_config_rev(&self) -> Option<u64> {
        self.failed_config_rev
    }

    /// Records a successfully applied configuration revision (`applied_config_rev` advances strictly
    /// AFTER the caller has finished applying the settings) and clears any prior apply error.
    pub fn record_applied(&mut self, rev: u64) -> Map<String, Value> {
        self.applied_config_rev = Some(self.applied_config_rev.map_or(rev, |prev| prev.max(rev)));
        self.failed_config_rev = None;
        self.config_apply_error = None;
        self.payload_map()
    }

    /// Records a failed runtime configuration apply WITHOUT advancing `applied_config_rev`,
    /// surfacing drift via `config_apply_error` and optional `failed_config_rev`.
    pub fn record_apply_error(
        &mut self,
        attempted_rev: Option<u64>,
        error_msg: &str,
    ) -> Map<String, Value> {
        self.failed_config_rev = attempted_rev;
        self.config_apply_error = Some(sanitize_single_line_error(
            error_msg,
            MAX_CONFIG_APPLY_ERROR_BYTES,
        ));
        self.payload_map()
    }

    /// Builds the `StateTable` payload object for `<service_id>.applied_config`.
    #[must_use]
    pub fn payload_map(&self) -> Map<String, Value> {
        let mut payload = Map::new();
        match self.applied_config_rev {
            Some(rev) => {
                payload.insert("applied_config_rev".to_owned(), Value::from(rev));
            }
            None => {
                payload.insert("applied_config_rev".to_owned(), Value::Null);
            }
        }
        if let Some(ref err) = self.config_apply_error {
            payload.insert("config_apply_error".to_owned(), Value::String(err.clone()));
        }
        if let Some(failed_rev) = self.failed_config_rev {
            payload.insert("failed_config_rev".to_owned(), Value::from(failed_rev));
        }
        payload
    }

    /// Builds validated [`StatePublishParams`] for `<service_id>.applied_config`.
    pub fn state_publish_params(&self, service_id: &str) -> Result<StatePublishParams, CtlError> {
        let params = StatePublishParams {
            service_id: service_id.to_owned(),
            key: applied_config_state_key(service_id),
            summary_state: None,
            payload: self.payload_map(),
            host_id: None,
        };
        params.validate()?;
        Ok(params)
    }
}

fn sanitize_single_line_error(raw: &str, max_bytes: usize) -> String {
    let stripped = crate::logging::strip_ansi(raw);
    let mut clean = String::with_capacity(stripped.len().min(max_bytes));
    for ch in stripped.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if clean.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        clean.push(mapped);
    }
    let trimmed = clean.trim().to_owned();
    if trimmed.is_empty() {
        "config apply failed".to_owned()
    } else {
        trimmed
    }
}

// ---------------------------------------------------------------------------
// Pillar 5 Single-Use Approval Record & Hardened 0700/0600 Disk Persistence
// ---------------------------------------------------------------------------

/// Lifecycle state of a Pillar 5 single-use approval record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    /// Challenge minted by `owod` on unapproved request; MUST NOT be spent until owner approves.
    Pending,
    /// Explicitly approved by the verified local owner; spendable exactly once before expiry.
    Approved,
    /// Explicitly denied by the owner; fails closed.
    Denied,
    /// Already consumed by one execution; replay fails closed.
    Consumed,
}

/// Authoritative Pillar 5 single-use approval record bound to caller identity, target service,
/// action or sorted config keys, canonical SHA-256 argument digest, and expiration timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub status: ApprovalStatus,
    pub caller_role: PeerRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_service_id: Option<String>,
    /// Optional strict caller PID binding (`Some(pid)` requires exact `LOCAL_PEERPID` match;
    /// `None` permits cross-process same-UID CLI retries while keeping role/service/target/args bound).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<i32>,
    pub target_service: String,
    pub action_or_keys: String,
    pub canonical_args_digest: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

impl ApprovalRecord {
    /// Validates structural invariants of this approval record.
    pub fn validate(&self) -> Result<(), CtlError> {
        if !is_valid_approval_id(&self.approval_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid approval_id '{}'",
                self.approval_id
            )));
        }
        if self.target_service.is_empty() || self.target_service.len() > 64 {
            return Err(CtlError::InvalidParams(
                "approval target_service must be 1..=64 bytes".into(),
            ));
        }
        if self.action_or_keys.is_empty() || self.action_or_keys.len() > 1024 {
            return Err(CtlError::InvalidParams(
                "approval action_or_keys must be 1..=1024 bytes".into(),
            ));
        }
        if self.canonical_args_digest.len() != 64
            || !self
                .canonical_args_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(CtlError::InvalidParams(
                "approval canonical_args_digest must be 64 lowercase hex chars".into(),
            ));
        }
        if self.expires_at_unix_ms == 0 {
            return Err(CtlError::InvalidParams(
                "approval expires_at_unix_ms must be >= 1".into(),
            ));
        }
        Ok(())
    }

    /// Checks whether this record's binding matches `(caller_role, caller_service_id, caller_pid,
    /// target_service, action_or_keys, canonical_args_digest)`.
    #[must_use]
    pub fn matches_binding(
        &self,
        caller_role: PeerRole,
        caller_service_id: Option<&str>,
        caller_pid: i32,
        target_service: &str,
        action_or_keys: &str,
        canonical_args_digest: &str,
    ) -> bool {
        if self.caller_role != caller_role {
            return false;
        }
        if self.caller_service_id.as_deref() != caller_service_id {
            return false;
        }
        if let Some(bound_pid) = self.caller_pid
            && bound_pid != caller_pid
        {
            return false;
        }
        self.target_service == target_service
            && self.action_or_keys == action_or_keys
            && self.canonical_args_digest == canonical_args_digest
    }
}

/// Mints a CSPRNG Pillar 5 single-use approval identifier (`apr_<32 lowercase hex>`).
pub fn mint_approval_id() -> Result<String, CtlError> {
    let mut buf = [0u8; 16];
    let mut urandom = File::open("/dev/urandom")
        .map_err(|err| CtlError::io("open /dev/urandom for approval_id", err))?;
    urandom
        .read_exact(&mut buf)
        .map_err(|err| CtlError::io("read /dev/urandom for approval_id", err))?;
    Ok(format!("apr_{}", bytes_to_lower_hex(&buf)))
}

/// Returns `<owo_home>/global/approvals`.
#[must_use]
pub fn approvals_dir_for_owo_home(owo_home: &Path) -> PathBuf {
    owo_home.join("global").join(APPROVALS_DIR_NAME)
}

/// Resolves the default approvals directory from `$OWO_HOME` or `$HOME/.owo`.
pub fn resolve_default_approvals_dir() -> Result<PathBuf, CtlError> {
    if let Some(raw) = std::env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        return Ok(approvals_dir_for_owo_home(Path::new(&raw)));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(approvals_dir_for_owo_home(&PathBuf::from(home).join(".owo")));
    }
    Err(CtlError::InvalidPath {
        path: String::new(),
        reason: "neither OWO_HOME nor HOME is set".into(),
    })
}

/// Persists `record` atomically (`0700` dir, `0600` file, `O_NOFOLLOW`) inside `dir`.
pub fn write_approval_record(dir: &Path, record: &ApprovalRecord) -> Result<PathBuf, CtlError> {
    record.validate()?;
    ensure_dir_0700(dir)?;
    let path = dir.join(format!("{}.json", record.approval_id));
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|err| CtlError::InvalidFrame(format!("serialize approval record: {err}")))?;
    write_atomic_0600(&path, &bytes, "approval")?;
    Ok(path)
}

/// Reads and verifies an [`ApprovalRecord`] from `dir/<approval_id>.json` fail-closed (`0700` dir,
/// `O_NOFOLLOW`, owner-UID match, mode `0600`, max 16 KiB).
pub fn read_approval_record(
    dir: &Path,
    approval_id: &str,
) -> Result<Option<ApprovalRecord>, CtlError> {
    if !is_valid_approval_id(approval_id) {
        return Err(CtlError::InvalidParams(format!(
            "invalid approval_id '{approval_id}'"
        )));
    }
    let dir_meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CtlError::io(format!("lstat '{}'", dir.display()), err)),
    };
    if dir_meta.file_type().is_symlink() {
        return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
    }
    if !dir_meta.is_dir() {
        return Err(CtlError::InvalidPath {
            path: dir.display().to_string(),
            reason: "approvals path is not a directory".into(),
        });
    }
    // SAFETY: `geteuid` is an infallible POSIX getter.
    let expected_uid = unsafe { libc::geteuid() };
    let dir_mode = dir_meta.mode() & 0o7777;
    if dir_meta.uid() != expected_uid || (dir_mode & 0o077) != 0 {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode: dir_mode,
            uid: dir_meta.uid(),
            expected_uid,
            reason: "approvals directory must be owned by current UID with mode 0700".into(),
        });
    }

    let path = dir.join(format!("{approval_id}.json"));
    let mut file = match open_regular_nofollow(&path) {
        Ok(f) => f,
        Err(CtlError::Io { ref source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat '{}'", path.display()), err))?;
    let file_mode = meta.mode() & 0o7777;
    if meta.uid() != expected_uid || (file_mode & 0o077) != 0 {
        return Err(CtlError::InsecurePermissions {
            path,
            mode: file_mode,
            uid: meta.uid(),
            expected_uid,
            reason: "approval file must be owned by current UID with mode 0600".into(),
        });
    }
    if meta.len() as usize > MAX_APPROVAL_FILE_BYTES {
        return Err(CtlError::InvalidFrame(format!(
            "approval record exceeds {MAX_APPROVAL_FILE_BYTES} bytes"
        )));
    }
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)
        .map_err(|err| CtlError::io(format!("read '{}'", path.display()), err))?;
    let record: ApprovalRecord = serde_json::from_slice(&raw)
        .map_err(|err| CtlError::InvalidFrame(format!("malformed approval record: {err}")))?;
    record.validate()?;
    if record.approval_id != approval_id {
        return Err(CtlError::InvalidParams(
            "approval_id inside file does not match filename".into(),
        ));
    }
    Ok(Some(record))
}

/// Transitions a `Pending` approval file in `dir` to `Approved` atomically (`0600`).
///
/// When `bind_pid == Some(false)` (or when `bind_pid.is_none()` for a `PeerRole::Client` whose
/// originating one-shot CLI process has already exited), clears `caller_pid` so the next CLI
/// retry with `--approval-token` succeeds while keeping role, service, target, action/keys,
/// canonical argument digest, and expiry strictly bound.
pub fn approve_pending_record(
    dir: &Path,
    approval_id: &str,
    bind_pid: Option<bool>,
) -> Result<ApprovalRecord, CtlError> {
    let Some(mut record) = read_approval_record(dir, approval_id)? else {
        return Err(CtlError::stream(
            ErrorCode::InvalidParams,
            format!("approval_id '{approval_id}' not found"),
        ));
    };
    if record.status != ApprovalStatus::Pending {
        return Err(CtlError::stream(
            ErrorCode::Conflict,
            format!(
                "approval_id '{approval_id}' is not pending (status={:?})",
                record.status
            ),
        ));
    }
    if now_unix_ms() >= record.expires_at_unix_ms {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("approval_id '{approval_id}' has already expired"),
        ));
    }
    match bind_pid {
        Some(false) => {
            record.caller_pid = None;
        }
        Some(true) => {}
        None => {
            if record.caller_role == PeerRole::Client
                && let Some(pid) = record.caller_pid
                && !is_process_alive(pid)
            {
                record.caller_pid = None;
            }
        }
    }
    record.status = ApprovalStatus::Approved;
    let _ = write_approval_record(dir, &record)?;
    Ok(record)
}

/// Transitions a `Pending` approval file in `dir` to `Denied` atomically (`0600`).
pub fn deny_pending_record(dir: &Path, approval_id: &str) -> Result<ApprovalRecord, CtlError> {
    let Some(mut record) = read_approval_record(dir, approval_id)? else {
        return Err(CtlError::stream(
            ErrorCode::InvalidParams,
            format!("approval_id '{approval_id}' not found"),
        ));
    };
    if record.status != ApprovalStatus::Pending {
        return Err(CtlError::stream(
            ErrorCode::Conflict,
            format!(
                "approval_id '{approval_id}' is not pending (status={:?})",
                record.status
            ),
        ));
    }
    record.status = ApprovalStatus::Denied;
    let _ = write_approval_record(dir, &record)?;
    Ok(record)
}

fn is_process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` sends no signal and probes process existence for same-UID caller.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
