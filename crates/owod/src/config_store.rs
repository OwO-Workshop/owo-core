//! Single-writer `owo.db` configuration store (`config_kv` + Genesis `config_history`)
//! supporting atomic multi-key batches, `expected_rev` optimistic concurrency, conflict-safe undo,
//! schema validation with `secret` raw-value rejection, and `origin_client_id` echo suppression.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use owo_ctl::{
    ConfigChangedParams, ConfigSetEntry, ErrorCode, REDACTED, is_valid_config_key, is_valid_job_id,
    redact_fields,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db_migrations::{DbError, now_unix_ms, open_owo_db, write_lkg_checkpoint};

/// Maximum entries permitted in a single `config.set` / `import_batch` transaction.
pub const MAX_BATCH_ENTRIES: usize = 4_096;

/// Sensitive key segments that classify a config key as secret-typed even without an explicit
/// schema registration (`CHARTER.md` §10.6, `ADR-0002`).
const SECRET_KEY_SEGMENTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "private_key",
    "credential",
    "access_code",
    "signing_key",
];

/// Unified fail-closed error type for [`ConfigStore`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ConfigStoreError {
    /// Underlying database lifecycle or migration error.
    Db(DbError),
    /// Invalid key, batch, tag, or schema value.
    InvalidParams(String),
    /// Raw value was rejected on a `secret`-typed key or contained raw credential material.
    SecretRejected { key: String, reason: String },
    /// Optimistic concurrency mismatch (`expected_rev`) or superseded undo conflict.
    Conflict {
        message: String,
        current_rev: u64,
        conflicting_keys: Vec<String>,
    },
    /// Requested revision, batch ID, or tag does not exist.
    NotFound(String),
    /// Underlying SQLite error.
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    /// JSON serialization/deserialization error.
    Json {
        context: String,
        source: serde_json::Error,
    },
}

impl ConfigStoreError {
    /// Maps this error to its canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::Db(err) => err.error_code(),
            Self::InvalidParams(_) | Self::NotFound(_) => ErrorCode::InvalidParams,
            Self::SecretRejected { .. } => ErrorCode::SecretRejected,
            Self::Conflict { .. } => ErrorCode::Conflict,
            Self::Sqlite { .. } | Self::Json { .. } => ErrorCode::InternalError,
        }
    }

    fn sqlite(context: impl Into<String>, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            context: context.into(),
            source,
        }
    }

    fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }
}

impl From<DbError> for ConfigStoreError {
    fn from(value: DbError) -> Self {
        Self::Db(value)
    }
}

impl fmt::Display for ConfigStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "{err}"),
            Self::InvalidParams(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::SecretRejected { key, reason } => {
                write!(f, "SECRET_REJECTED for '{key}': {reason}")
            }
            Self::Conflict {
                message,
                current_rev,
                conflicting_keys,
            } => {
                if conflicting_keys.is_empty() {
                    write!(f, "CONFLICT (current_rev={current_rev}): {message}")
                } else {
                    write!(
                        f,
                        "CONFLICT (current_rev={current_rev}, keys=[{}]): {message}",
                        conflicting_keys.join(", ")
                    )
                }
            }
            Self::NotFound(msg) => write!(f, "NOT_FOUND: {msg}"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
        }
    }
}

impl std::error::Error for ConfigStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Supported schema value types for `config_kv` keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigValueType {
    String,
    Bool,
    Integer { min: Option<i64>, max: Option<i64> },
    Float { min: Option<f64>, max: Option<f64> },
    Enum(Vec<String>),
    StringArray,
    Object,
    /// Keychain-only reference (`keychain://...` or `null`); raw secret values fail closed.
    Secret,
    AnyJson,
}

/// Declarative schema entry for a single dotted configuration key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigSchemaField {
    pub key: String,
    pub value_type: ConfigValueType,
    pub default_value: Option<Value>,
    pub description: String,
}

/// Extensible schema registry for `config_kv` keys (supports core + zero-core-edit plugins).
#[derive(Debug, Clone, Default)]
pub struct ConfigSchemaRegistry {
    fields: BTreeMap<String, ConfigSchemaField>,
}

impl ConfigSchemaRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fields: BTreeMap::new(),
        }
    }

    /// Creates a registry pre-populated with OwO v2 display-blind generic core keys.
    #[must_use]
    pub fn with_core_defaults() -> Self {
        let mut reg = Self::new();
        let defaults = [
            ConfigSchemaField {
                key: "display.mode".to_owned(),
                value_type: ConfigValueType::Enum(vec!["boring".to_owned(), "fun".to_owned()]),
                default_value: Some(Value::String("boring".to_owned())),
                description: "Global display skin mode (boring | fun)".to_owned(),
            },
            ConfigSchemaField {
                key: "display.palette".to_owned(),
                value_type: ConfigValueType::String,
                default_value: Some(Value::String("default".to_owned())),
                description: "Active Boring color palette slug".to_owned(),
            },
            ConfigSchemaField {
                key: "display.biome".to_owned(),
                value_type: ConfigValueType::String,
                default_value: Some(Value::String("default".to_owned())),
                description: "Active Fun biome slug".to_owned(),
            },
            ConfigSchemaField {
                key: "display.audio".to_owned(),
                value_type: ConfigValueType::Bool,
                default_value: Some(Value::Bool(false)),
                description: "Opt-in cross-surface audio cues".to_owned(),
            },
            ConfigSchemaField {
                key: "buddy.enabled".to_owned(),
                value_type: ConfigValueType::Bool,
                default_value: Some(Value::Bool(false)),
                description: "Enable optional owo-buddy actor independently of biome".to_owned(),
            },
            ConfigSchemaField {
                key: "buddy.brain".to_owned(),
                value_type: ConfigValueType::Enum(vec![
                    "code".to_owned(),
                    "local_llm".to_owned(),
                    "off".to_owned(),
                ]),
                default_value: Some(Value::String("code".to_owned())),
                description: "BuddyBrain implementation selector".to_owned(),
            },
            ConfigSchemaField {
                key: "logging.level".to_owned(),
                value_type: ConfigValueType::Enum(vec![
                    "trace".to_owned(),
                    "debug".to_owned(),
                    "info".to_owned(),
                    "warn".to_owned(),
                    "error".to_owned(),
                    "off".to_owned(),
                ]),
                default_value: Some(Value::String("info".to_owned())),
                description: "Default fleet structured log level".to_owned(),
            },
            ConfigSchemaField {
                key: "auth.enabled_providers".to_owned(),
                value_type: ConfigValueType::StringArray,
                default_value: Some(Value::Array(Vec::new())),
                description: "Active fleet auth providers shown in Top-Bar status pills".to_owned(),
            },
            ConfigSchemaField {
                key: "auth.switch_confirm".to_owned(),
                value_type: ConfigValueType::Bool,
                default_value: Some(Value::Bool(true)),
                description: "Require confirmation before Tier 2/3 fleet auth switches".to_owned(),
            },
            ConfigSchemaField {
                key: "mux.skin".to_owned(),
                value_type: ConfigValueType::String,
                default_value: None,
                description: "Optional per-surface skin override for OwO Mux".to_owned(),
            },
            ConfigSchemaField {
                key: "speak.skin".to_owned(),
                value_type: ConfigValueType::String,
                default_value: None,
                description: "Optional per-surface skin override for OwO Speak".to_owned(),
            },
            ConfigSchemaField {
                key: "speak.encrypt".to_owned(),
                value_type: ConfigValueType::Bool,
                default_value: Some(Value::Bool(false)),
                description: "Opt-in at-rest dictation vault encryption".to_owned(),
            },
        ];
        for field in defaults {
            reg.fields.insert(field.key.clone(), field);
        }
        reg
    }

    /// Registers or updates a schema entry after validating its dotted config key.
    pub fn register(&mut self, field: ConfigSchemaField) -> Result<(), ConfigStoreError> {
        if !is_valid_config_key(&field.key) {
            return Err(ConfigStoreError::InvalidParams(format!(
                "invalid schema config key '{}'",
                field.key
            )));
        }
        self.fields.insert(field.key.clone(), field);
        Ok(())
    }

    /// Returns all registered schema fields in deterministic key order.
    #[must_use]
    pub fn fields(&self) -> &BTreeMap<String, ConfigSchemaField> {
        &self.fields
    }

    /// Returns `true` if `key` is declared [`ConfigValueType::Secret`] or matches sensitive
    /// secret key naming conventions.
    #[must_use]
    pub fn is_secret_key(&self, key: &str) -> bool {
        if self
            .fields
            .get(key)
            .is_some_and(|field| matches!(field.value_type, ConfigValueType::Secret))
        {
            return true;
        }
        let lower = key.to_ascii_lowercase();
        lower.split('.').any(|seg| {
            SECRET_KEY_SEGMENTS
                .iter()
                .any(|needle| seg == *needle || seg.contains(needle))
        })
    }

    /// Validates a single `(key, value)` pair against syntax, secret-key rules, and schema types.
    pub fn validate_entry(&self, key: &str, value: &Value) -> Result<(), ConfigStoreError> {
        if !is_valid_config_key(key) {
            return Err(ConfigStoreError::InvalidParams(format!(
                "invalid config key '{key}'"
            )));
        }

        if self.is_secret_key(key) {
            return validate_secret_value(key, value);
        }

        // Defense in depth: reject raw credential signatures even in non-secret keys.
        if value_contains_raw_credential(value) {
            return Err(ConfigStoreError::SecretRejected {
                key: key.to_owned(),
                reason: "raw credential material must be stored in macOS Keychain, never in owo.db"
                    .into(),
            });
        }

        if let Some(field) = self.fields.get(key) {
            validate_value_type(key, value, &field.value_type)?;
        }
        Ok(())
    }
}

fn validate_secret_value(key: &str, value: &Value) -> Result<(), ConfigStoreError> {
    match value {
        Value::Null => Ok(()),
        Value::String(raw) if is_valid_keychain_ref(raw) => Ok(()),
        _ => Err(ConfigStoreError::SecretRejected {
            key: key.to_owned(),
            reason: "secret-typed keys reject raw values; supply a 'keychain://<service>/<account>' reference or null"
                .into(),
        }),
    }
}

fn is_valid_keychain_ref(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("keychain://") else {
        return false;
    };
    if rest.is_empty() || rest.len() > 240 || rest.contains("..") {
        return false;
    }
    let valid_chars = rest
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    valid_chars && !value_contains_raw_credential(&Value::String(raw.to_owned()))
}

fn value_contains_raw_credential(value: &Value) -> bool {
    match value {
        Value::String(s) => {
            if s == REDACTED {
                return false;
            }
            let mut probe = Map::with_capacity(1);
            probe.insert("v".to_owned(), Value::String(s.clone()));
            let scrubbed = redact_fields(probe);
            scrubbed
                .get("v")
                .and_then(Value::as_str)
                .is_some_and(|out| out == REDACTED)
        }
        Value::Array(items) => items.iter().any(value_contains_raw_credential),
        Value::Object(map) => map.values().any(value_contains_raw_credential),
        _ => false,
    }
}

fn validate_value_type(
    key: &str,
    value: &Value,
    expected: &ConfigValueType,
) -> Result<(), ConfigStoreError> {
    match expected {
        ConfigValueType::String => {
            if !value.is_string() {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects a string"
                )));
            }
        }
        ConfigValueType::Bool => {
            if !value.is_boolean() {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects a boolean"
                )));
            }
        }
        ConfigValueType::Integer { min, max } => {
            let Some(n) = value.as_i64() else {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects an integer"
                )));
            };
            if let Some(lo) = min {
                if n < *lo {
                    return Err(ConfigStoreError::InvalidParams(format!(
                        "config key '{key}' value {n} is below minimum {lo}"
                    )));
                }
            }
            if let Some(hi) = max {
                if n > *hi {
                    return Err(ConfigStoreError::InvalidParams(format!(
                        "config key '{key}' value {n} exceeds maximum {hi}"
                    )));
                }
            }
        }
        ConfigValueType::Float { min, max } => {
            let Some(n) = value.as_f64() else {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects a number"
                )));
            };
            if !n.is_finite() {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects a finite number"
                )));
            }
            if let Some(lo) = min {
                if n < *lo {
                    return Err(ConfigStoreError::InvalidParams(format!(
                        "config key '{key}' value {n} is below minimum {lo}"
                    )));
                }
            }
            if let Some(hi) = max {
                if n > *hi {
                    return Err(ConfigStoreError::InvalidParams(format!(
                        "config key '{key}' value {n} exceeds maximum {hi}"
                    )));
                }
            }
        }
        ConfigValueType::Enum(allowed) => {
            let Some(s) = value.as_str() else {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects one of [{}]",
                    allowed.join(", ")
                )));
            };
            if !allowed.iter().any(|candidate| candidate == s) {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' value '{s}' is not in allowed set [{}]",
                    allowed.join(", ")
                )));
            }
        }
        ConfigValueType::StringArray => {
            let Some(arr) = value.as_array() else {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects an array of strings"
                )));
            };
            if !arr.iter().all(Value::is_string) {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects an array of strings"
                )));
            }
        }
        ConfigValueType::Object => {
            if !value.is_object() {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "config key '{key}' expects a JSON object"
                )));
            }
        }
        ConfigValueType::Secret => validate_secret_value(key, value)?,
        ConfigValueType::AnyJson => {}
    }
    Ok(())
}

/// Request payload for atomic multi-key `config.set` / `config.import_batch`.
#[derive(Debug, Clone)]
pub struct ConfigWriteRequest {
    pub entries: Vec<ConfigSetEntry>,
    pub actor_id: String,
    pub origin_client_id: Option<String>,
    pub expected_rev: Option<u64>,
    pub batch_id: Option<String>,
    pub tag: Option<String>,
    pub dry_run: bool,
}

/// Snapshot of a single stored row in `config_kv`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEntrySnapshot {
    pub key: String,
    pub value: Value,
    pub rev: u64,
    pub updated_ts_ms: u64,
    pub actor_id: String,
    pub origin_client_id: Option<String>,
}

/// Broadcast notification emitted on a non-no-op config commit, carrying `origin_client_id`
/// for echo suppression across multi-window clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChangeNotification {
    pub config_rev: u64,
    pub batch_id: String,
    pub changed_keys: Vec<String>,
    pub origin_client_id: Option<String>,
}

impl ConfigChangeNotification {
    /// Returns `true` when `receiver_client_id` matches `origin_client_id`, suppressing self-echo.
    #[must_use]
    pub fn should_suppress_echo(&self, receiver_client_id: Option<&str>) -> bool {
        match (self.origin_client_id.as_deref(), receiver_client_id) {
            (Some(origin), Some(receiver)) => origin == receiver,
            _ => false,
        }
    }

    /// Converts this change notification into an `owo-ctl` v2 wire [`ConfigChangedParams`].
    #[must_use]
    pub fn to_wire_params(
        &self,
        file: impl Into<String>,
        blake3: impl Into<String>,
        hub_epoch: Option<u64>,
        seq: Option<u64>,
    ) -> ConfigChangedParams {
        ConfigChangedParams {
            file: file.into(),
            generation: self.config_rev.max(1),
            blake3: blake3.into(),
            changed_keys: self.changed_keys.clone(),
            config_rev: Some(self.config_rev),
            origin_client_id: self.origin_client_id.clone(),
            batch_id: Some(self.batch_id.clone()),
            hub_epoch,
            seq,
        }
    }
}

/// Result returned by atomic config writes, imports, undos, and rollbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWriteOutcome {
    pub config_rev: u64,
    pub batch_id: String,
    pub changed_keys: Vec<String>,
    pub no_op: bool,
    pub dry_run: bool,
    pub origin_client_id: Option<String>,
    pub notification: Option<ConfigChangeNotification>,
}

/// Single row in Genesis `config_history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigHistoryRow {
    pub id: i64,
    pub rev: u64,
    pub key: String,
    pub old_val: Option<Value>,
    pub new_val: Value,
    pub deleted: bool,
    pub actor_id: String,
    pub origin_client_id: Option<String>,
    pub batch_id: String,
    pub tag: Option<String>,
    pub ts_ms: u64,
    pub undone_by_rev: Option<u64>,
}

/// Query filter for [`ConfigStore::history`].
#[derive(Debug, Clone, Default)]
pub struct ConfigHistoryFilter {
    pub key: Option<String>,
    pub actor_id: Option<String>,
    pub batch_id: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<usize>,
}

/// Single-writer `owo.db` configuration engine (`config_kv` + Genesis `config_history`).
pub struct ConfigStore {
    conn: Connection,
    db_path: PathBuf,
    schema: ConfigSchemaRegistry,
}

impl ConfigStore {
    /// Opens `owo.db` with hardened defaults (`0600`, `WAL`, `fullfsync=ON`) and core schema.
    pub fn open(db_path: &Path) -> Result<Self, ConfigStoreError> {
        Self::open_with_schema(db_path, ConfigSchemaRegistry::with_core_defaults())
    }

    /// Opens `owo.db` with a caller-supplied [`ConfigSchemaRegistry`].
    pub fn open_with_schema(
        db_path: &Path,
        schema: ConfigSchemaRegistry,
    ) -> Result<Self, ConfigStoreError> {
        let (conn, _outcome) = open_owo_db(db_path)?;
        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
            schema,
        })
    }

    /// Mutable access to register plugin schemas dynamically at runtime.
    pub fn schema_mut(&mut self) -> &mut ConfigSchemaRegistry {
        &mut self.schema
    }

    /// Read-only access to the active [`ConfigSchemaRegistry`].
    #[must_use]
    pub fn schema(&self) -> &ConfigSchemaRegistry {
        &self.schema
    }

    /// Returns the underlying SQLite connection for diagnostics/health checks.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Returns the current persisted `config_rev: u64`.
    pub fn current_rev(&self) -> Result<u64, ConfigStoreError> {
        read_current_rev(&self.conn)
    }

    /// Reads a single key snapshot from `config_kv`.
    pub fn get(&self, key: &str) -> Result<Option<ConfigEntrySnapshot>, ConfigStoreError> {
        if !is_valid_config_key(key) {
            return Err(ConfigStoreError::InvalidParams(format!(
                "invalid config key '{key}'"
            )));
        }
        let row = self
            .conn
            .query_row(
                "SELECT key, value_json, rev, updated_ts_ms, actor_id, origin_client_id
                 FROM config_kv WHERE key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("query config_kv", err))?;

        match row {
            None => Ok(None),
            Some((k, val_json, rev, ts, actor_id, origin_client_id)) => {
                let value: Value = serde_json::from_str(&val_json)
                    .map_err(|err| ConfigStoreError::json("decode config_kv value", err))?;
                Ok(Some(ConfigEntrySnapshot {
                    key: k,
                    value,
                    rev: u64::try_from(rev).unwrap_or(0),
                    updated_ts_ms: u64::try_from(ts).unwrap_or(0),
                    actor_id,
                    origin_client_id,
                }))
            }
        }
    }

    /// Returns all current `config_kv` entries in deterministic key order.
    pub fn get_all(&self) -> Result<BTreeMap<String, Value>, ConfigStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value_json FROM config_kv ORDER BY key ASC")
            .map_err(|err| ConfigStoreError::sqlite("prepare get_all", err))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|err| ConfigStoreError::sqlite("query get_all", err))?;

        let mut out = BTreeMap::new();
        for row in rows {
            let (key, val_json) = row.map_err(|err| ConfigStoreError::sqlite("row get_all", err))?;
            let val: Value = serde_json::from_str(&val_json)
                .map_err(|err| ConfigStoreError::json("decode get_all value", err))?;
            out.insert(key, val);
        }
        Ok(out)
    }

    /// Exports all non-secret `config_kv` entries in deterministic key order (`config export`).
    pub fn export_non_secret(&self) -> Result<BTreeMap<String, Value>, ConfigStoreError> {
        let all = self.get_all()?;
        Ok(all
            .into_iter()
            .filter(|(k, _)| !self.schema.is_secret_key(k))
            .collect())
    }

    /// Atomically validates and applies a multi-key `config.set` batch under one `batch_id`
    /// and `config_rev`, honoring `expected_rev` optimistic concurrency and canonical no-ops.
    pub fn set_batch(
        &mut self,
        req: ConfigWriteRequest,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        validate_actor_and_client(&req.actor_id, req.origin_client_id.as_deref())?;
        if let Some(ref bid) = req.batch_id {
            if !is_valid_job_id(bid) {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "invalid batch_id '{bid}'"
                )));
            }
        }
        if let Some(ref tag) = req.tag {
            validate_tag(tag)?;
        }
        if req.entries.is_empty() {
            return Err(ConfigStoreError::InvalidParams(
                "config batch must contain at least one entry".into(),
            ));
        }
        if req.entries.len() > MAX_BATCH_ENTRIES {
            return Err(ConfigStoreError::InvalidParams(format!(
                "config batch exceeds maximum {MAX_BATCH_ENTRIES} entries"
            )));
        }

        // Validate every key, uniqueness, secret gate, and schema type before touching SQLite.
        let mut seen = HashSet::with_capacity(req.entries.len());
        for item in &req.entries {
            if !seen.insert(item.key.as_str()) {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "duplicate config key '{}' in batch",
                    item.key
                )));
            }
            self.schema.validate_entry(&item.key, &item.value)?;
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ConfigStoreError::sqlite("begin config.set tx", err))?;

        let current_rev = read_current_rev(&tx)?;
        if let Some(expected) = req.expected_rev {
            if expected != current_rev {
                return Err(ConfigStoreError::Conflict {
                    message: format!("expected config_rev {expected}, but current is {current_rev}"),
                    current_rev,
                    conflicting_keys: Vec::new(),
                });
            }
        }

        let mut pending_changes: Vec<(String, Option<String>, String)> = Vec::new();
        for item in &req.entries {
            let existing_raw: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM config_kv WHERE key = ?1",
                    [&item.key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| ConfigStoreError::sqlite("read existing config_kv", err))?;

            let is_unchanged = match existing_raw.as_deref() {
                Some(raw) => serde_json::from_str::<Value>(raw)
                    .map(|existing_val| existing_val == item.value)
                    .unwrap_or(false),
                None => false,
            };
            if !is_unchanged {
                let encoded = serde_json::to_string(&item.value)
                    .map_err(|err| ConfigStoreError::json("encode config_kv value", err))?;
                pending_changes.push((item.key.clone(), existing_raw, encoded));
            }
        }

        let ts_ms = now_unix_ms();
        let resolved_batch_id = req
            .batch_id
            .unwrap_or_else(|| format!("batch-{}-{ts_ms}", current_rev.saturating_add(1)));

        // Canonical no-op: equal values never bump `config_rev` or emit notifications.
        if pending_changes.is_empty() {
            return Ok(ConfigWriteOutcome {
                config_rev: current_rev,
                batch_id: resolved_batch_id,
                changed_keys: Vec::new(),
                no_op: true,
                dry_run: req.dry_run,
                origin_client_id: req.origin_client_id,
                notification: None,
            });
        }

        let changed_keys: Vec<String> = pending_changes.iter().map(|(k, _, _)| k.clone()).collect();
        if req.dry_run {
            return Ok(ConfigWriteOutcome {
                config_rev: current_rev,
                batch_id: resolved_batch_id,
                changed_keys,
                no_op: false,
                dry_run: true,
                origin_client_id: req.origin_client_id,
                notification: None,
            });
        }

        let next_rev = current_rev.checked_add(1).ok_or_else(|| {
            ConfigStoreError::InvalidParams("config_rev overflow".into())
        })?;
        let next_rev_i64 = i64::try_from(next_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("config_rev exceeds i64::MAX".into())
        })?;
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);

        tx.execute(
            "UPDATE config_meta SET current_rev = ?1 WHERE id = 1",
            [next_rev_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("bump config_rev", err))?;

        for (key, old_val, new_val) in &pending_changes {
            tx.execute(
                "INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                   value_json = excluded.value_json,
                   rev = excluded.rev,
                   updated_ts_ms = excluded.updated_ts_ms,
                   actor_id = excluded.actor_id,
                   origin_client_id = excluded.origin_client_id",
                params![
                    key,
                    new_val,
                    next_rev_i64,
                    ts_i64,
                    &req.actor_id,
                    req.origin_client_id.as_deref()
                ],
            )
            .map_err(|err| ConfigStoreError::sqlite("upsert config_kv", err))?;

            tx.execute(
                "INSERT INTO config_history
                    (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9)",
                params![
                    next_rev_i64,
                    key,
                    old_val.as_deref(),
                    new_val,
                    &req.actor_id,
                    req.origin_client_id.as_deref(),
                    &resolved_batch_id,
                    req.tag.as_deref(),
                    ts_i64
                ],
            )
            .map_err(|err| ConfigStoreError::sqlite("insert config_history", err))?;
        }

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit config.set tx", err))?;

        let notification = ConfigChangeNotification {
            config_rev: next_rev,
            batch_id: resolved_batch_id.clone(),
            changed_keys: changed_keys.clone(),
            origin_client_id: req.origin_client_id.clone(),
        };

        Ok(ConfigWriteOutcome {
            config_rev: next_rev,
            batch_id: resolved_batch_id,
            changed_keys,
            no_op: false,
            dry_run: false,
            origin_client_id: req.origin_client_id,
            notification: Some(notification),
        })
    }

    /// Convenience wrapper for atomic multi-key `config.import_batch`.
    pub fn import_batch(
        &mut self,
        entries: Vec<ConfigSetEntry>,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
        expected_rev: Option<u64>,
        batch_id: Option<String>,
        tag: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        self.set_batch(ConfigWriteRequest {
            entries,
            actor_id: actor_id.into(),
            origin_client_id,
            expected_rev,
            batch_id,
            tag,
            dry_run: false,
        })
    }

    /// Conflict-safe undo by `batch_id`: fails closed with [`ErrorCode::Conflict`] if any key
    /// in the batch has been modified by a newer revision or if the batch was already undone.
    pub fn undo_batch(
        &mut self,
        batch_id: &str,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        if !is_valid_job_id(batch_id) {
            return Err(ConfigStoreError::InvalidParams(format!(
                "invalid batch_id '{batch_id}'"
            )));
        }
        let target_rev: Option<i64> = self
            .conn
            .query_row(
                "SELECT rev FROM config_history WHERE batch_id = ?1 LIMIT 1",
                [batch_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("lookup batch_id rev", err))?;

        let Some(rev_raw) = target_rev else {
            return Err(ConfigStoreError::NotFound(format!(
                "config batch '{batch_id}' not found"
            )));
        };
        let rev = u64::try_from(rev_raw).unwrap_or(0);
        self.undo_rev(rev, actor_id, origin_client_id)
    }

    /// Conflict-safe undo of the most recent non-undone revision authored by `target_actor_id`
    /// (`owo undo --agent <id>`).
    pub fn undo_last_by_actor(
        &mut self,
        target_actor_id: &str,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        if target_actor_id.is_empty() || target_actor_id.len() > 128 {
            return Err(ConfigStoreError::InvalidParams(
                "target_actor_id length must be 1..=128".into(),
            ));
        }
        let rev_raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT rev FROM config_history
                 WHERE actor_id = ?1 AND undone_by_rev IS NULL
                 ORDER BY rev DESC LIMIT 1",
                [target_actor_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("lookup actor latest rev", err))?;

        let Some(raw) = rev_raw else {
            return Err(ConfigStoreError::NotFound(format!(
                "no undoable config revision found for actor '{target_actor_id}'"
            )));
        };
        self.undo_rev(u64::try_from(raw).unwrap_or(0), actor_id, origin_client_id)
    }

    /// Conflict-safe undo by revision number: fails closed with [`ErrorCode::Conflict`] when
    /// any key written in `target_rev` has been superseded by a newer revision.
    pub fn undo_rev(
        &mut self,
        target_rev: u64,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        let actor_id = actor_id.into();
        validate_actor_and_client(&actor_id, origin_client_id.as_deref())?;
        if target_rev == 0 {
            return Err(ConfigStoreError::InvalidParams(
                "cannot undo Genesis rev 0".into(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ConfigStoreError::sqlite("begin undo_rev tx", err))?;

        let current_rev = read_current_rev(&tx)?;
        let target_rev_i64 = i64::try_from(target_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("target_rev exceeds i64::MAX".into())
        })?;

        let rows: Vec<(String, Option<String>, Option<i64>)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT key, old_val, undone_by_rev
                     FROM config_history
                     WHERE rev = ?1
                     ORDER BY id ASC",
                )
                .map_err(|err| ConfigStoreError::sqlite("prepare undo lookup", err))?;
            let mapped = stmt
                .query_map([target_rev_i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })
                .map_err(|err| ConfigStoreError::sqlite("query undo lookup", err))?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(|err| ConfigStoreError::sqlite("read undo row", err))?);
            }
            out
        };

        if rows.is_empty() {
            return Err(ConfigStoreError::NotFound(format!(
                "config revision {target_rev} not found"
            )));
        }

        if rows.iter().any(|(_, _, undone)| undone.is_some()) {
            return Err(ConfigStoreError::Conflict {
                message: format!("config revision {target_rev} was already undone"),
                current_rev,
                conflicting_keys: rows.iter().map(|(k, _, _)| k.clone()).collect(),
            });
        }

        // Check if any key in `target_rev` has been touched by a newer revision (> target_rev).
        let mut conflicting_keys = Vec::new();
        for (key, _, _) in &rows {
            let latest_for_key: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(rev), 0) FROM config_history WHERE key = ?1",
                    [key],
                    |r| r.get(0),
                )
                .map_err(|err| ConfigStoreError::sqlite("check superseding edit", err))?;
            if latest_for_key > target_rev_i64 {
                conflicting_keys.push(key.clone());
            }
        }
        if !conflicting_keys.is_empty() {
            return Err(ConfigStoreError::Conflict {
                message: format!(
                    "cannot undo rev {target_rev}: one or more keys were superseded by a newer edit"
                ),
                current_rev,
                conflicting_keys,
            });
        }

        let next_rev = current_rev.checked_add(1).ok_or_else(|| {
            ConfigStoreError::InvalidParams("config_rev overflow".into())
        })?;
        let next_rev_i64 = i64::try_from(next_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("config_rev exceeds i64::MAX".into())
        })?;
        let ts_ms = now_unix_ms();
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
        let undo_batch_id = format!("undo-{target_rev}-{next_rev}");

        tx.execute(
            "UPDATE config_meta SET current_rev = ?1 WHERE id = 1",
            [next_rev_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("bump rev for undo", err))?;

        let mut changed_keys = Vec::with_capacity(rows.len());
        for (key, old_val, _) in &rows {
            let current_val: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM config_kv WHERE key = ?1",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| ConfigStoreError::sqlite("read current val for undo", err))?;

            if let Some(prev_json) = old_val {
                tx.execute(
                    "INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(key) DO UPDATE SET
                       value_json = excluded.value_json,
                       rev = excluded.rev,
                       updated_ts_ms = excluded.updated_ts_ms,
                       actor_id = excluded.actor_id,
                       origin_client_id = excluded.origin_client_id",
                    params![
                        key,
                        prev_json,
                        next_rev_i64,
                        ts_i64,
                        &actor_id,
                        origin_client_id.as_deref()
                    ],
                )
                .map_err(|err| ConfigStoreError::sqlite("restore previous config_kv", err))?;

                tx.execute(
                    "INSERT INTO config_history
                        (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, NULL, ?8)",
                    params![
                        next_rev_i64,
                        key,
                        current_val.as_deref(),
                        prev_json,
                        &actor_id,
                        origin_client_id.as_deref(),
                        &undo_batch_id,
                        ts_i64
                    ],
                )
                .map_err(|err| ConfigStoreError::sqlite("insert undo restore history", err))?;
            } else {
                tx.execute("DELETE FROM config_kv WHERE key = ?1", [key])
                    .map_err(|err| ConfigStoreError::sqlite("delete key for undo", err))?;

                tx.execute(
                    "INSERT INTO config_history
                        (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                     VALUES (?1, ?2, ?3, 'null', 1, ?4, ?5, ?6, NULL, ?7)",
                    params![
                        next_rev_i64,
                        key,
                        current_val.as_deref(),
                        &actor_id,
                        origin_client_id.as_deref(),
                        &undo_batch_id,
                        ts_i64
                    ],
                )
                .map_err(|err| ConfigStoreError::sqlite("insert undo delete history", err))?;
            }
            changed_keys.push(key.clone());
        }

        tx.execute(
            "UPDATE config_history SET undone_by_rev = ?1 WHERE rev = ?2",
            params![next_rev_i64, target_rev_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("mark history undone_by_rev", err))?;

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit undo_rev tx", err))?;

        let notification = ConfigChangeNotification {
            config_rev: next_rev,
            batch_id: undo_batch_id.clone(),
            changed_keys: changed_keys.clone(),
            origin_client_id: origin_client_id.clone(),
        };

        Ok(ConfigWriteOutcome {
            config_rev: next_rev,
            batch_id: undo_batch_id,
            changed_keys,
            no_op: false,
            dry_run: false,
            origin_client_id,
            notification: Some(notification),
        })
    }

    /// Attaches a named tag to `rev` (or the latest revision when `rev` is `None`).
    pub fn tag_rev(&mut self, rev: Option<u64>, tag: &str) -> Result<u64, ConfigStoreError> {
        validate_tag(tag)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ConfigStoreError::sqlite("begin tag_rev tx", err))?;

        let target_rev = match rev {
            Some(r) => r,
            None => read_current_rev(&tx)?,
        };
        if target_rev == 0 {
            return Err(ConfigStoreError::InvalidParams(
                "cannot tag empty Genesis rev 0".into(),
            ));
        }
        let target_rev_i64 = i64::try_from(target_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("rev exceeds i64::MAX".into())
        })?;
        let updated = tx
            .execute(
                "UPDATE config_history SET tag = ?1 WHERE rev = ?2",
                params![tag, target_rev_i64],
            )
            .map_err(|err| ConfigStoreError::sqlite("update config_history tag", err))?;
        if updated == 0 {
            return Err(ConfigStoreError::NotFound(format!(
                "config revision {target_rev} not found"
            )));
        }
        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit tag_rev tx", err))?;
        Ok(target_rev)
    }

    /// Rolls `config_kv` back to the exact state at a tagged revision by appending a new
    /// compensating revision (preserving full append-only Genesis history).
    pub fn rollback_to_tag(
        &mut self,
        tag: &str,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        validate_tag(tag)?;
        let rev_raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT rev FROM config_history WHERE tag = ?1 ORDER BY rev DESC LIMIT 1",
                [tag],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("lookup tag rev", err))?;
        let Some(raw) = rev_raw else {
            return Err(ConfigStoreError::NotFound(format!(
                "config tag '{tag}' not found"
            )));
        };
        self.rollback_to_rev(u64::try_from(raw).unwrap_or(0), actor_id, origin_client_id)
    }

    /// Rolls `config_kv` back to the exact state at `target_rev` (including `0` for empty Genesis)
    /// by appending a new compensating revision in `config_history`.
    pub fn rollback_to_rev(
        &mut self,
        target_rev: u64,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        let actor_id = actor_id.into();
        validate_actor_and_client(&actor_id, origin_client_id.as_deref())?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ConfigStoreError::sqlite("begin rollback_to_rev tx", err))?;

        let current_rev = read_current_rev(&tx)?;
        if target_rev > current_rev {
            return Err(ConfigStoreError::NotFound(format!(
                "target_rev {target_rev} exceeds current_rev {current_rev}"
            )));
        }

        let target_rev_i64 = i64::try_from(target_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("target_rev exceeds i64::MAX".into())
        })?;

        // Reconstruct exact state at `target_rev` by folding Genesis history.
        let mut target_state: BTreeMap<String, String> = BTreeMap::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT key, new_val, deleted
                     FROM config_history
                     WHERE rev <= ?1
                     ORDER BY id ASC",
                )
                .map_err(|err| ConfigStoreError::sqlite("prepare Genesis fold", err))?;
            let rows = stmt
                .query_map([target_rev_i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|err| ConfigStoreError::sqlite("query Genesis fold", err))?;
            for row in rows {
                let (key, new_val, deleted) =
                    row.map_err(|err| ConfigStoreError::sqlite("read Genesis fold row", err))?;
                if deleted != 0 {
                    target_state.remove(&key);
                } else {
                    target_state.insert(key, new_val);
                }
            }
        }

        // Load current live state from `config_kv`.
        let mut live_state: BTreeMap<String, String> = BTreeMap::new();
        {
            let mut stmt = tx
                .prepare("SELECT key, value_json FROM config_kv")
                .map_err(|err| ConfigStoreError::sqlite("prepare live state", err))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|err| ConfigStoreError::sqlite("query live state", err))?;
            for row in rows {
                let (k, v) = row.map_err(|err| ConfigStoreError::sqlite("read live row", err))?;
                live_state.insert(k, v);
            }
        }

        // Compute deterministic delta: upserts and deletes.
        let mut upserts: Vec<(String, Option<String>, String)> = Vec::new();
        let mut deletes: Vec<(String, String)> = Vec::new();
        for (k, desired_json) in &target_state {
            let unchanged = live_state.get(k).is_some_and(|cur| {
                serde_json::from_str::<Value>(cur).ok()
                    == serde_json::from_str::<Value>(desired_json).ok()
            });
            if !unchanged {
                upserts.push((k.clone(), live_state.get(k).cloned(), desired_json.clone()));
            }
        }
        for (k, cur_json) in &live_state {
            if !target_state.contains_key(k) {
                deletes.push((k.clone(), cur_json.clone()));
            }
        }

        let batch_id = format!("rollback-{target_rev}-{}", current_rev.saturating_add(1));
        if upserts.is_empty() && deletes.is_empty() {
            return Ok(ConfigWriteOutcome {
                config_rev: current_rev,
                batch_id,
                changed_keys: Vec::new(),
                no_op: true,
                dry_run: false,
                origin_client_id,
                notification: None,
            });
        }

        let next_rev = current_rev.checked_add(1).ok_or_else(|| {
            ConfigStoreError::InvalidParams("config_rev overflow".into())
        })?;
        let next_rev_i64 = i64::try_from(next_rev).map_err(|_| {
            ConfigStoreError::InvalidParams("config_rev exceeds i64::MAX".into())
        })?;
        let ts_ms = now_unix_ms();
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);

        tx.execute(
            "UPDATE config_meta SET current_rev = ?1 WHERE id = 1",
            [next_rev_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("bump rev for rollback", err))?;

        let mut changed_keys = Vec::with_capacity(upserts.len() + deletes.len());
        for (key, old_json, desired_json) in &upserts {
            tx.execute(
                "INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                   value_json = excluded.value_json,
                   rev = excluded.rev,
                   updated_ts_ms = excluded.updated_ts_ms,
                   actor_id = excluded.actor_id,
                   origin_client_id = excluded.origin_client_id",
                params![
                    key,
                    desired_json,
                    next_rev_i64,
                    ts_i64,
                    &actor_id,
                    origin_client_id.as_deref()
                ],
            )
            .map_err(|err| ConfigStoreError::sqlite("rollback upsert config_kv", err))?;

            tx.execute(
                "INSERT INTO config_history
                    (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, NULL, ?8)",
                params![
                    next_rev_i64,
                    key,
                    old_json.as_deref(),
                    desired_json,
                    &actor_id,
                    origin_client_id.as_deref(),
                    &batch_id,
                    ts_i64
                ],
            )
            .map_err(|err| ConfigStoreError::sqlite("rollback insert history", err))?;
            changed_keys.push(key.clone());
        }

        for (key, old_json) in &deletes {
            tx.execute("DELETE FROM config_kv WHERE key = ?1", [key])
                .map_err(|err| ConfigStoreError::sqlite("rollback delete config_kv", err))?;
            tx.execute(
                "INSERT INTO config_history
                    (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                 VALUES (?1, ?2, ?3, 'null', 1, ?4, ?5, ?6, NULL, ?7)",
                params![
                    next_rev_i64,
                    key,
                    old_json,
                    &actor_id,
                    origin_client_id.as_deref(),
                    &batch_id,
                    ts_i64
                ],
            )
            .map_err(|err| ConfigStoreError::sqlite("rollback delete history", err))?;
            changed_keys.push(key.clone());
        }

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit rollback_to_rev tx", err))?;

        let notification = ConfigChangeNotification {
            config_rev: next_rev,
            batch_id: batch_id.clone(),
            changed_keys: changed_keys.clone(),
            origin_client_id: origin_client_id.clone(),
        };

        Ok(ConfigWriteOutcome {
            config_rev: next_rev,
            batch_id,
            changed_keys,
            no_op: false,
            dry_run: false,
            origin_client_id,
            notification: Some(notification),
        })
    }

    /// Queries Genesis `config_history` in descending `(rev, id)` order.
    pub fn history(
        &self,
        filter: &ConfigHistoryFilter,
    ) -> Result<Vec<ConfigHistoryRow>, ConfigStoreError> {
        let limit = filter.limit.unwrap_or(500).clamp(1, 5_000);
        let limit_i64 = i64::try_from(limit).unwrap_or(500);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, rev, key, old_val, new_val, deleted, actor_id, origin_client_id,
                        batch_id, tag, ts_ms, undone_by_rev
                 FROM config_history
                 WHERE (?1 IS NULL OR key = ?1)
                   AND (?2 IS NULL OR actor_id = ?2)
                   AND (?3 IS NULL OR batch_id = ?3)
                   AND (?4 IS NULL OR tag = ?4)
                 ORDER BY id DESC
                 LIMIT ?5",
            )
            .map_err(|err| ConfigStoreError::sqlite("prepare history query", err))?;

        let rows = stmt
            .query_map(
                params![
                    filter.key.as_deref(),
                    filter.actor_id.as_deref(),
                    filter.batch_id.as_deref(),
                    filter.tag.as_deref(),
                    limit_i64
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, Option<i64>>(11)?,
                    ))
                },
            )
            .map_err(|err| ConfigStoreError::sqlite("query config_history", err))?;

        let mut out = Vec::new();
        for item in rows {
            let (
                id,
                rev,
                key,
                old_raw,
                new_raw,
                deleted,
                actor_id,
                origin_client_id,
                batch_id,
                tag,
                ts_ms,
                undone_by_rev,
            ) = item.map_err(|err| ConfigStoreError::sqlite("read history row", err))?;
            let old_val = match old_raw {
                Some(raw) => Some(
                    serde_json::from_str(&raw)
                        .map_err(|err| ConfigStoreError::json("decode history old_val", err))?,
                ),
                None => None,
            };
            let new_val: Value = serde_json::from_str(&new_raw)
                .map_err(|err| ConfigStoreError::json("decode history new_val", err))?;
            out.push(ConfigHistoryRow {
                id,
                rev: u64::try_from(rev).unwrap_or(0),
                key,
                old_val,
                new_val,
                deleted: deleted != 0,
                actor_id,
                origin_client_id,
                batch_id,
                tag,
                ts_ms: u64::try_from(ts_ms).unwrap_or(0),
                undone_by_rev: undone_by_rev.and_then(|v| u64::try_from(v).ok()),
            });
        }
        Ok(out)
    }

    /// Writes a verified `0600` `.lkg` last-known-good checkpoint of `owo.db`.
    pub fn write_lkg(&self) -> Result<PathBuf, ConfigStoreError> {
        Ok(write_lkg_checkpoint(&self.conn, &self.db_path)?)
    }
}

fn read_current_rev(conn: &Connection) -> Result<u64, ConfigStoreError> {
    let raw: i64 = conn
        .query_row(
            "SELECT current_rev FROM config_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|err| ConfigStoreError::sqlite("read config_meta.current_rev", err))?;
    u64::try_from(raw)
        .map_err(|_| ConfigStoreError::InvalidParams(format!("negative config_rev {raw}")))
}

fn validate_actor_and_client(
    actor_id: &str,
    origin_client_id: Option<&str>,
) -> Result<(), ConfigStoreError> {
    if actor_id.is_empty() || actor_id.len() > 128 {
        return Err(ConfigStoreError::InvalidParams(
            "actor_id length must be 1..=128".into(),
        ));
    }
    if let Some(cid) = origin_client_id {
        if cid.is_empty() || cid.len() > 128 {
            return Err(ConfigStoreError::InvalidParams(
                "origin_client_id length must be 1..=128".into(),
            ));
        }
    }
    Ok(())
}

fn validate_tag(tag: &str) -> Result<(), ConfigStoreError> {
    if tag.is_empty() || tag.len() > 64 {
        return Err(ConfigStoreError::InvalidParams(
            "tag length must be 1..=64".into(),
        ));
    }
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ConfigStoreError::InvalidParams(format!(
            "invalid tag '{tag}': allowed chars are [a-zA-Z0-9._-]"
        )));
    }
    Ok(())
}
