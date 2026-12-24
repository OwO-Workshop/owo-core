//! Single-writer `owo.db` configuration store (`config_kv` + Genesis `config_history`)
//! supporting atomic multi-key batches, `expected_rev` optimistic concurrency, conflict-safe undo,
//! schema validation with `secret` raw-value rejection, and `origin_client_id` echo suppression.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use owo_ctl::{
    is_valid_config_key, is_valid_host_id, is_valid_job_id, parse_legacy_owo_toml, ConfigSetEntry,
    ErrorCode, RejectedSecretKey, LEGACY_TOML_IMPORT_TAG, REDACTED, RESERVED_HOST_ALL,
    RESERVED_HOST_LOCAL,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db_migrations::{now_unix_ms, open_owo_db, write_lkg_checkpoint, DbError};
use crate::log_store::contains_raw_secret_str;

/// Maximum entries permitted in a single `config.set` / `import_batch` transaction.
pub const MAX_BATCH_ENTRIES: usize = 4_096;

/// Canonical default unified biome slug (Boring-by-default minimal clean theme).
pub const DEFAULT_BIOME_ID: &str = "slate-dark";

/// Default pixel biome slug used when migrating or aliasing `display.mode == "fun"` without a
/// persisted pixel biome.
pub const DEFAULT_PIXEL_BIOME_ID: &str = "ancient-temple";

/// Built-in minimal clean biome slugs shipped in `spec/packs/biomes/`.
pub const BUILTIN_MINIMAL_BIOME_IDS: &[&str] =
    &["slate-dark", "graphite", "paper-light", "nord-clean"];

const KEY_DISPLAY_BIOME: &str = "display.biome";
const KEY_DISPLAY_MODE: &str = "display.mode";
const KEY_DISPLAY_PALETTE: &str = "display.palette";

/// Returns `true` when `biome_id` identifies a built-in minimal clean biome or legacy Boring alias.
#[must_use]
pub fn is_minimal_biome_id(biome_id: &str) -> bool {
    let trimmed = biome_id.trim();
    BUILTIN_MINIMAL_BIOME_IDS.contains(&trimmed)
        || matches!(trimmed, "default" | "slate" | "slate-enterprise")
}

fn is_display_compat_key(key: &str) -> bool {
    matches!(key, KEY_DISPLAY_BIOME | KEY_DISPLAY_MODE | KEY_DISPLAY_PALETTE)
}

/// Derives the compatibility `display.mode` (`"boring"` | `"fun"`) from a biome slug without
/// importing `owo-packs` (keeping `owod` 100% display-blind).
#[must_use]
pub fn derive_display_mode_for_biome(biome_id: &str) -> &'static str {
    if is_minimal_biome_id(biome_id) {
        "boring"
    } else {
        "fun"
    }
}

fn normalize_minimal_biome_slug(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "default" | "slate") {
        DEFAULT_BIOME_ID
    } else {
        trimmed
    }
}

/// Normalized sensitive key segments that classify an unregistered config key as secret-typed
/// (`CHARTER.md` §10.6, `ADR-0002`). Hyphens are normalized to underscores before matching.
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
    "authorization",
    "cookie",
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
    /// Optimistic concurrency mismatch (`expected_rev`), duplicate `batch_id`, or superseded undo.
    Conflict {
        message: String,
        current_rev: u64,
        conflicting_keys: Vec<String>,
    },
    /// Requested revision, batch ID, or tag does not exist.
    NotFound(String),
    /// Stored database row failed integer or JSON integrity validation.
    CorruptData(String),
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
            Self::CorruptData(_) | Self::Sqlite { .. } | Self::Json { .. } => {
                ErrorCode::InternalError
            }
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
            Self::CorruptData(msg) => write!(f, "INTERNAL_ERROR (corrupt config row): {msg}"),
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
    Integer {
        min: Option<i64>,
        max: Option<i64>,
    },
    Float {
        min: Option<f64>,
        max: Option<f64>,
    },
    Enum(Vec<String>),
    StringArray,
    Object,
    /// Keychain-only reference (`keychain://<service>/<account>` or `null`); raw values fail closed.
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
                key: KEY_DISPLAY_MODE.to_owned(),
                value_type: ConfigValueType::Enum(vec!["boring".to_owned(), "fun".to_owned()]),
                default_value: Some(Value::String("boring".to_owned())),
                description: "Deprecated compatibility alias for global display mode (boring | fun)"
                    .to_owned(),
            },
            ConfigSchemaField {
                key: KEY_DISPLAY_PALETTE.to_owned(),
                value_type: ConfigValueType::String,
                default_value: Some(Value::String(DEFAULT_BIOME_ID.to_owned())),
                description: "Deprecated compatibility alias for active minimal color palette slug"
                    .to_owned(),
            },
            ConfigSchemaField {
                key: KEY_DISPLAY_BIOME.to_owned(),
                value_type: ConfigValueType::String,
                default_value: Some(Value::String(DEFAULT_BIOME_ID.to_owned())),
                description: "Active unified biome slug (minimal clean theme or pixel biome)"
                    .to_owned(),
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

    /// Returns `true` if `key` is declared [`ConfigValueType::Secret`] or (for unregistered keys)
    /// matches sensitive secret key naming conventions.
    ///
    /// Explicit non-`Secret` schema registrations (e.g. `llm.max_tokens: Integer`) are respected
    /// while values still pass defense-in-depth credential scanning.
    #[must_use]
    pub fn is_secret_key(&self, key: &str) -> bool {
        if let Some(field) = self.fields.get(key) {
            return matches!(field.value_type, ConfigValueType::Secret);
        }
        is_secret_key_name(key)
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

        // Defense in depth: reject raw credential material even inside non-secret keys/objects.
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

fn is_secret_key_name(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    normalized.split('.').any(|seg| {
        SECRET_KEY_SEGMENTS
            .iter()
            .any(|needle| seg.contains(needle))
    })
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
    let Some((service, account)) = rest.split_once('/') else {
        return false;
    };
    if service.is_empty() || account.is_empty() || account.contains('/') {
        return false;
    }
    let is_seg_valid = |s: &str| {
        s != "."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    is_seg_valid(service) && is_seg_valid(account) && !contains_raw_secret_str(raw)
}

fn value_contains_raw_credential(value: &Value) -> bool {
    match value {
        Value::String(s) => s != REDACTED && contains_raw_secret_str(s),
        Value::Array(items) => items.iter().any(value_contains_raw_credential),
        Value::Object(map) => map.iter().any(|(k, v)| {
            if contains_raw_secret_str(k) {
                return true;
            }
            if is_secret_key_name(k) && validate_secret_value(k, v).is_err() {
                return true;
            }
            value_contains_raw_credential(v)
        }),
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

/// Outcome of importing a legacy v1 `owo.toml` document via [`ConfigStore::import_legacy_owo_toml`].
#[derive(Debug, Clone)]
pub struct LegacyTomlImportReport {
    pub outcome: Option<ConfigWriteOutcome>,
    pub imported_keys: Vec<String>,
    pub rejected_secrets: Vec<RejectedSecretKey>,
}

/// Parsed logical workspace URI (`<host>:<workspace>[/<rel>]`) rejecting `..` traversal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUri {
    pub host_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
}

impl WorkspaceUri {
    /// Canonical logical URI string (`<host>:<workspace>` or `<host>:<workspace>/<rel>`).
    #[must_use]
    pub fn canonical(&self) -> String {
        match &self.rel_path {
            Some(rel) => format!("{}:{}/{rel}", self.host_id, self.workspace_id),
            None => format!("{}:{}", self.host_id, self.workspace_id),
        }
    }
}

/// Persisted workspace mapping from `owo.db` (`workspaces` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub host_id: String,
    pub workspace_id: String,
    pub local_root_path: String,
    pub updated_ts_ms: u64,
}

/// Result of resolving a logical `<host>:<workspace>[/<rel>]` URI against `workspaces.local_root_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWorkspace {
    pub uri: WorkspaceUri,
    pub local_root_path: String,
    pub resolved_path: PathBuf,
}

/// Pure parser for logical workspace URIs (`<host>:<workspace>[/<rel>]`), rejecting `..`
/// traversal, empty segments, invalid `host_id`, and malformed syntax.
pub fn parse_workspace_uri(raw: &str) -> Result<WorkspaceUri, ConfigStoreError> {
    if raw.is_empty()
        || raw.len() > 512
        || raw.bytes().any(|b| b == 0 || b < 0x20 || b == b'\\')
        || raw.trim() != raw
    {
        return Err(ConfigStoreError::InvalidParams(format!(
            "invalid workspace URI '{raw}'"
        )));
    }
    let Some((host_id, rest)) = raw.split_once(':') else {
        return Err(ConfigStoreError::InvalidParams(format!(
            "workspace URI '{raw}' must have '<host>:<workspace>[/<rel>]' form"
        )));
    };
    validate_workspace_host_id(host_id)?;
    if rest.is_empty() || rest.starts_with('/') || rest.contains(':') {
        return Err(ConfigStoreError::InvalidParams(format!(
            "invalid workspace segment in URI '{raw}'"
        )));
    }

    let (workspace_id, rel_path) = match rest.split_once('/') {
        Some((ws, rel)) => {
            if rel.is_empty() || rel.ends_with('/') || rel.contains("//") {
                return Err(ConfigStoreError::InvalidParams(format!(
                    "invalid relative path in workspace URI '{raw}'"
                )));
            }
            for seg in rel.split('/') {
                if seg.is_empty() || seg == "." || seg == ".." {
                    return Err(ConfigStoreError::InvalidParams(format!(
                        "disallowed path segment '{seg}' in workspace URI '{raw}'"
                    )));
                }
            }
            (ws, Some(rel.to_owned()))
        }
        None => (rest, None),
    };

    validate_workspace_id(workspace_id)?;

    Ok(WorkspaceUri {
        host_id: host_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        rel_path,
    })
}

fn validate_workspace_host_id(host_id: &str) -> Result<(), ConfigStoreError> {
    if !is_valid_host_id(host_id) || host_id == RESERVED_HOST_ALL {
        return Err(ConfigStoreError::InvalidParams(format!(
            "invalid host_id '{host_id}'"
        )));
    }
    Ok(())
}

fn validate_workspace_id(workspace_id: &str) -> Result<(), ConfigStoreError> {
    if workspace_id.is_empty()
        || workspace_id.len() > 128
        || workspace_id == "."
        || workspace_id == ".."
        || !workspace_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ConfigStoreError::InvalidParams(format!(
            "invalid workspace_id '{workspace_id}'"
        )));
    }
    Ok(())
}

fn validate_local_root_path(raw: &str) -> Result<PathBuf, ConfigStoreError> {
    if raw.is_empty() || raw.len() > 1024 || has_control_bytes(raw) || raw.contains('\0') {
        return Err(ConfigStoreError::InvalidParams(
            "local_root_path must be a non-empty printable absolute path".into(),
        ));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(ConfigStoreError::InvalidParams(format!(
            "local_root_path '{raw}' must be an absolute path"
        )));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ConfigStoreError::InvalidParams(format!(
            "local_root_path '{raw}' must not contain '..' traversal"
        )));
    }
    Ok(path.to_path_buf())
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

struct WriteAuditCtx<'a> {
    rev: i64,
    ts_ms: i64,
    actor_id: &'a str,
    origin_client_id: Option<&'a str>,
    batch_id: &'a str,
    tag: Option<&'a str>,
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

    /// Mutable access to the underlying SQLite connection for transactional registry tables
    /// (`components`, `hosts`, `workspaces`) in `owod`.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Registers or updates a `(host_id, workspace_id) -> local_root_path` mapping in `owo.db`'s
    /// `workspaces` table (also ensuring a matching row exists in `hosts`).
    pub fn upsert_workspace(
        &mut self,
        host_id: &str,
        workspace_id: &str,
        local_root_path: &str,
    ) -> Result<WorkspaceRecord, ConfigStoreError> {
        validate_workspace_host_id(host_id)?;
        validate_workspace_id(workspace_id)?;
        let _ = validate_local_root_path(local_root_path)?;

        let ts_ms = now_unix_ms();
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
        let transport = if host_id == RESERVED_HOST_LOCAL {
            "local"
        } else {
            "ssh"
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ConfigStoreError::sqlite("begin workspace upsert tx", err))?;

        tx.execute(
            "INSERT OR IGNORE INTO hosts (host_id, transport, config_json, updated_ts_ms)
             VALUES (?1, ?2, '{}', ?3)",
            params![host_id, transport, ts_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("insert host for workspace", err))?;

        tx.execute(
            "INSERT INTO workspaces (host_id, workspace_id, local_root_path, updated_ts_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host_id, workspace_id) DO UPDATE SET
                 local_root_path = excluded.local_root_path,
                 updated_ts_ms = excluded.updated_ts_ms",
            params![host_id, workspace_id, local_root_path, ts_i64],
        )
        .map_err(|err| ConfigStoreError::sqlite("upsert workspace", err))?;

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit workspace upsert", err))?;

        Ok(WorkspaceRecord {
            host_id: host_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            local_root_path: local_root_path.to_owned(),
            updated_ts_ms: ts_ms,
        })
    }

    /// Looks up a single registered workspace record by `(host_id, workspace_id)`.
    pub fn get_workspace(
        &self,
        host_id: &str,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRecord>, ConfigStoreError> {
        validate_workspace_host_id(host_id)?;
        validate_workspace_id(workspace_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT host_id, workspace_id, local_root_path, updated_ts_ms
                 FROM workspaces WHERE host_id = ?1 AND workspace_id = ?2",
                params![host_id, workspace_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("query workspaces", err))?;

        Ok(row.map(|(h, w, root, ts)| WorkspaceRecord {
            host_id: h,
            workspace_id: w,
            local_root_path: root,
            updated_ts_ms: u64::try_from(ts).unwrap_or(0),
        }))
    }

    /// Lists registered workspaces from `owo.db`, optionally filtered by `host_id`.
    pub fn list_workspaces(
        &self,
        host_id: Option<&str>,
    ) -> Result<Vec<WorkspaceRecord>, ConfigStoreError> {
        let mut out = Vec::new();
        if let Some(host) = host_id {
            validate_workspace_host_id(host)?;
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT host_id, workspace_id, local_root_path, updated_ts_ms
                     FROM workspaces WHERE host_id = ?1
                     ORDER BY host_id ASC, workspace_id ASC",
                )
                .map_err(|err| ConfigStoreError::sqlite("prepare list_workspaces", err))?;
            let rows = stmt
                .query_map([host], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|err| ConfigStoreError::sqlite("query list_workspaces", err))?;
            for row in rows {
                let (h, w, root, ts) =
                    row.map_err(|err| ConfigStoreError::sqlite("read workspace row", err))?;
                out.push(WorkspaceRecord {
                    host_id: h,
                    workspace_id: w,
                    local_root_path: root,
                    updated_ts_ms: u64::try_from(ts).unwrap_or(0),
                });
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT host_id, workspace_id, local_root_path, updated_ts_ms
                     FROM workspaces
                     ORDER BY host_id ASC, workspace_id ASC",
                )
                .map_err(|err| ConfigStoreError::sqlite("prepare list_workspaces all", err))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|err| ConfigStoreError::sqlite("query list_workspaces all", err))?;
            for row in rows {
                let (h, w, root, ts) =
                    row.map_err(|err| ConfigStoreError::sqlite("read workspace row", err))?;
                out.push(WorkspaceRecord {
                    host_id: h,
                    workspace_id: w,
                    local_root_path: root,
                    updated_ts_ms: u64::try_from(ts).unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    /// Parses `<host>:<workspace>[/<rel>]` and resolves it against `workspaces.local_root_path`
    /// in `owo.db` without ever emitting raw OS paths into `owo-log`.
    pub fn resolve_workspace_uri(
        &self,
        raw_uri: &str,
    ) -> Result<ResolvedWorkspace, ConfigStoreError> {
        let parsed = parse_workspace_uri(raw_uri)?;
        let record = self
            .get_workspace(&parsed.host_id, &parsed.workspace_id)?
            .ok_or_else(|| {
                ConfigStoreError::NotFound(format!(
                    "workspace '{}:{}' is not registered in owo.db",
                    parsed.host_id, parsed.workspace_id
                ))
            })?;
        let mut resolved = validate_local_root_path(&record.local_root_path)?;
        if let Some(ref rel) = parsed.rel_path {
            for seg in rel.split('/') {
                resolved.push(seg);
            }
        }
        Ok(ResolvedWorkspace {
            uri: parsed,
            local_root_path: record.local_root_path,
            resolved_path: resolved,
        })
    }

    /// Returns the current persisted `config_rev: u64`.
    pub fn current_rev(&self) -> Result<u64, ConfigStoreError> {
        read_current_rev(&self.conn)
    }

    /// Reads a single key snapshot from `config_kv`, applying `config_kv.rev`-ordered read
    /// compatibility aliasing for `display.biome`, `display.mode`, and `display.palette`.
    pub fn get(&self, key: &str) -> Result<Option<ConfigEntrySnapshot>, ConfigStoreError> {
        if !is_valid_config_key(key) {
            return Err(ConfigStoreError::InvalidParams(format!(
                "invalid config key '{key}'"
            )));
        }
        if is_display_compat_key(key) {
            let raw = read_raw_display_entries(&self.conn)?;
            let resolved = resolve_display_compat(&raw);
            return Ok(resolved.take(key));
        }
        self.get_raw(key)
    }

    fn get_raw(&self, key: &str) -> Result<Option<ConfigEntrySnapshot>, ConfigStoreError> {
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
                decode_entry_snapshot(k, &val_json, rev, ts, actor_id, origin_client_id).map(Some)
            }
        }
    }

    /// Returns all current `config_kv` entries in deterministic key order, projecting derived
    /// display compatibility keys whenever any display key is persisted.
    pub fn get_all(&self) -> Result<BTreeMap<String, Value>, ConfigStoreError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT key, value_json, rev, updated_ts_ms, actor_id, origin_client_id
                 FROM config_kv
                 ORDER BY key ASC",
            )
            .map_err(|err| ConfigStoreError::sqlite("prepare get_all", err))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|err| ConfigStoreError::sqlite("query get_all", err))?;

        let mut out = BTreeMap::new();
        let mut raw = DisplayCompatEntries::default();
        for row in rows {
            let (key, val_json, rev, ts, actor_id, origin_client_id) =
                row.map_err(|err| ConfigStoreError::sqlite("row get_all", err))?;
            let snap = decode_entry_snapshot(key, &val_json, rev, ts, actor_id, origin_client_id)?;
            out.insert(snap.key.clone(), snap.value.clone());
            match snap.key.as_str() {
                KEY_DISPLAY_BIOME => raw.biome = Some(snap),
                KEY_DISPLAY_MODE => raw.mode = Some(snap),
                KEY_DISPLAY_PALETTE => raw.palette = Some(snap),
                _ => {}
            }
        }
        if raw.biome.is_some() || raw.mode.is_some() || raw.palette.is_some() {
            let resolved = resolve_display_compat(&raw);
            for entry in [resolved.biome, resolved.mode, resolved.palette]
                .into_iter()
                .flatten()
            {
                out.insert(entry.key, entry.value);
            }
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

    /// Atomically validates and applies a multi-key `config.set` batch under one unique `batch_id`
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
                    message: format!(
                        "expected config_rev {expected}, but current is {current_rev}"
                    ),
                    current_rev,
                    conflicting_keys: Vec::new(),
                });
            }
        }

        let ts_ms = now_unix_ms();
        let resolved_batch_id = req
            .batch_id
            .unwrap_or_else(|| format!("batch-{}-{ts_ms}", current_rev.saturating_add(1)));

        // Enforce unique batch_id across Genesis history so `undo_batch` is always deterministic.
        let batch_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM config_history WHERE batch_id = ?1 LIMIT 1",
                [&resolved_batch_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| ConfigStoreError::sqlite("check duplicate batch_id", err))?;
        if batch_exists.is_some() {
            return Err(ConfigStoreError::Conflict {
                message: format!("batch_id '{resolved_batch_id}' already exists"),
                current_rev,
                conflicting_keys: Vec::new(),
            });
        }

        let effective_display = if req.entries.iter().any(|e| is_display_compat_key(&e.key)) {
            Some(resolve_display_compat(&read_raw_display_entries(&tx)?))
        } else {
            None
        };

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

            let raw_unchanged = match existing_raw.as_deref() {
                Some(raw) => {
                    let existing_val: Value = serde_json::from_str(raw)
                        .map_err(|err| ConfigStoreError::json("decode existing config_kv", err))?;
                    existing_val == item.value
                }
                None => false,
            };
            // A stale display alias row superseded by a newer sibling display key must not be
            // dropped as a canonical no-op when a caller explicitly writes it back.
            let is_unchanged = if let Some(ref resolved) = effective_display {
                if is_display_compat_key(&item.key) {
                    raw_unchanged && resolved.value_for(&item.key) == Some(&item.value)
                } else {
                    raw_unchanged
                }
            } else {
                raw_unchanged
            };
            if !is_unchanged {
                let encoded = serde_json::to_string(&item.value)
                    .map_err(|err| ConfigStoreError::json("encode config_kv value", err))?;
                pending_changes.push((item.key.clone(), existing_raw, encoded));
            }
        }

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

        let (next_rev, next_rev_i64) = bump_rev(&tx, current_rev)?;
        let audit = WriteAuditCtx {
            rev: next_rev_i64,
            ts_ms: i64::try_from(ts_ms).unwrap_or(i64::MAX),
            actor_id: &req.actor_id,
            origin_client_id: req.origin_client_id.as_deref(),
            batch_id: &resolved_batch_id,
            tag: req.tag.as_deref(),
        };

        for (key, old_val, new_val) in &pending_changes {
            upsert_kv_and_history(&tx, &audit, key, old_val.as_deref(), new_val)?;
        }

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit config.set tx", err))?;

        Ok(committed_outcome(
            next_rev,
            resolved_batch_id,
            changed_keys,
            req.origin_client_id,
        ))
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

    /// Imports non-secret keys from a legacy v1 `owo.toml` document atomically under
    /// `tag: "legacy-owo-toml"`, separating secret-typed keys and raw credentials into
    /// `rejected_secrets` so plaintext secrets never enter `owo.db`.
    pub fn import_legacy_owo_toml(
        &mut self,
        toml_content: &str,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<LegacyTomlImportReport, ConfigStoreError> {
        let parsed =
            parse_legacy_owo_toml(toml_content).map_err(ConfigStoreError::InvalidParams)?;
        let mut accepted = Vec::with_capacity(parsed.entries.len());
        let mut rejected_secrets = parsed.rejected_secrets;

        for entry in parsed.entries {
            match self.schema.validate_entry(&entry.key, &entry.value) {
                Ok(()) => accepted.push(entry),
                Err(ConfigStoreError::SecretRejected { key, reason }) => {
                    rejected_secrets.push(RejectedSecretKey { key, reason });
                }
                Err(err) => return Err(err),
            }
        }

        let imported_keys: Vec<String> = accepted.iter().map(|e| e.key.clone()).collect();
        let outcome = if accepted.is_empty() {
            None
        } else {
            Some(self.import_batch(
                accepted,
                actor_id,
                origin_client_id,
                None,
                None,
                Some(LEGACY_TOML_IMPORT_TAG.to_owned()),
            )?)
        };

        Ok(LegacyTomlImportReport {
            outcome,
            imported_keys,
            rejected_secrets,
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
                "SELECT rev FROM config_history WHERE batch_id = ?1 ORDER BY rev DESC LIMIT 1",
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
        let rev = parse_nonneg_u64(rev_raw, "config_history.rev")?;
        self.undo_rev(rev, actor_id, origin_client_id)
    }

    /// Conflict-safe undo of the most recent non-undone edit authored by `target_actor_id`
    /// (`owo undo --agent <id>`), excluding synthetic undo batches.
    pub fn undo_last_by_actor(
        &mut self,
        target_actor_id: &str,
        actor_id: impl Into<String>,
        origin_client_id: Option<String>,
    ) -> Result<ConfigWriteOutcome, ConfigStoreError> {
        validate_actor_and_client(target_actor_id, None)?;
        let rev_raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT rev FROM config_history
                 WHERE actor_id = ?1 AND undone_by_rev IS NULL AND batch_id NOT LIKE 'undo-%'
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
        self.undo_rev(
            parse_nonneg_u64(raw, "config_history.rev")?,
            actor_id,
            origin_client_id,
        )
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
        let target_rev_i64 = i64::try_from(target_rev)
            .map_err(|_| ConfigStoreError::InvalidParams("target_rev exceeds i64::MAX".into()))?;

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

        // Reject undo if any key in `target_rev` was superseded by a newer revision.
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

        let (next_rev, next_rev_i64) = bump_rev(&tx, current_rev)?;
        let undo_batch_id = format!("undo-{target_rev}-{next_rev}");
        let audit = WriteAuditCtx {
            rev: next_rev_i64,
            ts_ms: i64::try_from(now_unix_ms()).unwrap_or(i64::MAX),
            actor_id: &actor_id,
            origin_client_id: origin_client_id.as_deref(),
            batch_id: &undo_batch_id,
            tag: None,
        };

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
                let kv_rev = if is_display_compat_key(key) {
                    historical_display_rev_before(&tx, key, target_rev_i64)?.unwrap_or(audit.rev)
                } else {
                    audit.rev
                };
                upsert_kv_and_history_with_kv_rev(
                    &tx,
                    &audit,
                    kv_rev,
                    key,
                    current_val.as_deref(),
                    prev_json,
                )?;
            } else {
                delete_kv_and_history(&tx, &audit, key, current_val.as_deref())?;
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

        Ok(committed_outcome(
            next_rev,
            undo_batch_id,
            changed_keys,
            origin_client_id,
        ))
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
        let target_rev_i64 = i64::try_from(target_rev)
            .map_err(|_| ConfigStoreError::InvalidParams("rev exceeds i64::MAX".into()))?;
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
        let rev = parse_nonneg_u64(raw, "config_history.rev")?;
        self.rollback_to_rev(rev, actor_id, origin_client_id)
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

        let target_rev_i64 = i64::try_from(target_rev)
            .map_err(|_| ConfigStoreError::InvalidParams("target_rev exceeds i64::MAX".into()))?;

        // Reconstruct exact state at `target_rev` by folding Genesis history.
        let mut target_state: BTreeMap<String, (String, i64)> = BTreeMap::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT key, new_val, deleted, rev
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
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|err| ConfigStoreError::sqlite("query Genesis fold", err))?;
            for row in rows {
                let (key, new_val, deleted, row_rev) =
                    row.map_err(|err| ConfigStoreError::sqlite("read Genesis fold row", err))?;
                if deleted != 0 {
                    target_state.remove(&key);
                } else {
                    target_state.insert(key, (new_val, row_rev));
                }
            }
        }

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

        let mut upserts: Vec<(String, Option<String>, String, i64)> = Vec::new();
        let mut deletes: Vec<(String, String)> = Vec::new();
        for (k, (desired_json, hist_rev)) in &target_state {
            let desired_val: Value = serde_json::from_str(desired_json)
                .map_err(|err| ConfigStoreError::json("decode history value in rollback", err))?;
            let unchanged = match live_state.get(k) {
                Some(cur) => {
                    let cur_val: Value = serde_json::from_str(cur).map_err(|err| {
                        ConfigStoreError::json("decode live value in rollback", err)
                    })?;
                    cur_val == desired_val
                }
                None => false,
            };
            if !unchanged {
                upserts.push((
                    k.clone(),
                    live_state.get(k).cloned(),
                    desired_json.clone(),
                    *hist_rev,
                ));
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

        let (next_rev, next_rev_i64) = bump_rev(&tx, current_rev)?;
        let audit = WriteAuditCtx {
            rev: next_rev_i64,
            ts_ms: i64::try_from(now_unix_ms()).unwrap_or(i64::MAX),
            actor_id: &actor_id,
            origin_client_id: origin_client_id.as_deref(),
            batch_id: &batch_id,
            tag: None,
        };

        let mut changed_keys = Vec::with_capacity(upserts.len() + deletes.len());
        for (key, old_json, desired_json, hist_rev) in &upserts {
            let kv_rev = if is_display_compat_key(key) {
                *hist_rev
            } else {
                audit.rev
            };
            upsert_kv_and_history_with_kv_rev(
                &tx,
                &audit,
                kv_rev,
                key,
                old_json.as_deref(),
                desired_json,
            )?;
            changed_keys.push(key.clone());
        }
        for (key, old_json) in &deletes {
            delete_kv_and_history(&tx, &audit, key, Some(old_json.as_str()))?;
            changed_keys.push(key.clone());
        }

        tx.commit()
            .map_err(|err| ConfigStoreError::sqlite("commit rollback_to_rev tx", err))?;

        Ok(committed_outcome(
            next_rev,
            batch_id,
            changed_keys,
            origin_client_id,
        ))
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
            let undone = match undone_by_rev {
                Some(v) => Some(parse_nonneg_u64(v, "config_history.undone_by_rev")?),
                None => None,
            };
            out.push(ConfigHistoryRow {
                id,
                rev: parse_nonneg_u64(rev, "config_history.rev")?,
                key,
                old_val,
                new_val,
                deleted: deleted != 0,
                actor_id,
                origin_client_id,
                batch_id,
                tag,
                ts_ms: parse_nonneg_u64(ts_ms, "config_history.ts_ms")?,
                undone_by_rev: undone,
            });
        }
        Ok(out)
    }

    /// Writes a verified `0600` `.lkg` last-known-good checkpoint of `owo.db`.
    pub fn write_lkg(&self) -> Result<PathBuf, ConfigStoreError> {
        Ok(write_lkg_checkpoint(&self.conn, &self.db_path)?)
    }
}

#[derive(Default)]
struct DisplayCompatEntries {
    biome: Option<ConfigEntrySnapshot>,
    mode: Option<ConfigEntrySnapshot>,
    palette: Option<ConfigEntrySnapshot>,
}

impl DisplayCompatEntries {
    fn take(self, key: &str) -> Option<ConfigEntrySnapshot> {
        match key {
            KEY_DISPLAY_BIOME => self.biome,
            KEY_DISPLAY_MODE => self.mode,
            KEY_DISPLAY_PALETTE => self.palette,
            _ => None,
        }
    }

    fn value_for(&self, key: &str) -> Option<&Value> {
        match key {
            KEY_DISPLAY_BIOME => self.biome.as_ref().map(|e| &e.value),
            KEY_DISPLAY_MODE => self.mode.as_ref().map(|e| &e.value),
            KEY_DISPLAY_PALETTE => self.palette.as_ref().map(|e| &e.value),
            _ => None,
        }
    }
}

fn read_raw_display_entries(conn: &Connection) -> Result<DisplayCompatEntries, ConfigStoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT key, value_json, rev, updated_ts_ms, actor_id, origin_client_id
             FROM config_kv
             WHERE key IN ('display.biome', 'display.mode', 'display.palette')",
        )
        .map_err(|err| ConfigStoreError::sqlite("prepare read_raw_display_entries", err))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|err| ConfigStoreError::sqlite("query read_raw_display_entries", err))?;

    let mut raw = DisplayCompatEntries::default();
    for row in rows {
        let (k, val_json, rev, ts, actor_id, origin_client_id) =
            row.map_err(|err| ConfigStoreError::sqlite("row read_raw_display_entries", err))?;
        let snap = decode_entry_snapshot(k, &val_json, rev, ts, actor_id, origin_client_id)?;
        match snap.key.as_str() {
            KEY_DISPLAY_BIOME => raw.biome = Some(snap),
            KEY_DISPLAY_MODE => raw.mode = Some(snap),
            KEY_DISPLAY_PALETTE => raw.palette = Some(snap),
            _ => {}
        }
    }
    Ok(raw)
}

fn historical_display_rev_before(
    tx: &Transaction<'_>,
    key: &str,
    before_rev: i64,
) -> Result<Option<i64>, ConfigStoreError> {
    tx.query_row(
        "SELECT rev FROM config_history
         WHERE key = ?1 AND rev < ?2 AND deleted = 0 AND undone_by_rev IS NULL
         ORDER BY id DESC LIMIT 1",
        params![key, before_rev],
        |r| r.get(0),
    )
    .optional()
    .map_err(|err| ConfigStoreError::sqlite("lookup historical display rev", err))
}

fn synth_display_entry(
    key: &str,
    value: &str,
    src: &ConfigEntrySnapshot,
) -> ConfigEntrySnapshot {
    ConfigEntrySnapshot {
        key: key.to_owned(),
        value: Value::String(value.to_owned()),
        rev: src.rev,
        updated_ts_ms: src.updated_ts_ms,
        actor_id: src.actor_id.clone(),
        origin_client_id: src.origin_client_id.clone(),
    }
}

fn resolve_display_compat(raw: &DisplayCompatEntries) -> DisplayCompatEntries {
    let biome = raw.biome.as_ref();
    let mode = raw.mode.as_ref();
    let palette = raw.palette.as_ref();
    if biome.is_none() && mode.is_none() && palette.is_none() {
        return DisplayCompatEntries::default();
    }

    let resolved_mode = match (biome, mode) {
        (Some(b), Some(m)) if b.rev > m.rev => b
            .value
            .as_str()
            .map(|bs| synth_display_entry(KEY_DISPLAY_MODE, derive_display_mode_for_biome(bs), b))
            .or_else(|| Some(m.clone())),
        (Some(b), None) => b
            .value
            .as_str()
            .map(|bs| synth_display_entry(KEY_DISPLAY_MODE, derive_display_mode_for_biome(bs), b)),
        (_, Some(m)) => Some(m.clone()),
        (None, None) => palette.map(|p| synth_display_entry(KEY_DISPLAY_MODE, "boring", p)),
    };

    let resolved_palette = match (biome, palette) {
        (Some(b), p_opt)
            if p_opt.is_none_or(|p| b.rev > p.rev)
                && b.value.as_str().is_some_and(is_minimal_biome_id) =>
        {
            let derived = b
                .value
                .as_str()
                .map(normalize_minimal_biome_slug)
                .unwrap_or(DEFAULT_BIOME_ID);
            Some(synth_display_entry(KEY_DISPLAY_PALETTE, derived, b))
        }
        (_, p_opt) => p_opt.cloned(),
    };

    let effective_mode_is_boring = resolved_mode
        .as_ref()
        .and_then(|m| m.value.as_str())
        != Some("fun");

    let resolved_biome = if let Some(m) = mode.filter(|m| biome.is_none_or(|b| m.rev > b.rev)) {
        match m.value.as_str() {
            Some("boring") => {
                let derived = resolved_palette
                    .as_ref()
                    .and_then(|p| p.value.as_str())
                    .map(normalize_minimal_biome_slug)
                    .unwrap_or(DEFAULT_BIOME_ID);
                let src = resolved_palette
                    .as_ref()
                    .filter(|p| p.rev > m.rev)
                    .unwrap_or(m);
                Some(synth_display_entry(KEY_DISPLAY_BIOME, derived, src))
            }
            Some("fun") => match biome.filter(|b| {
                b.value
                    .as_str()
                    .map(str::trim)
                    .is_some_and(|bs| !bs.is_empty() && !is_minimal_biome_id(bs))
            }) {
                Some(b) => Some(b.clone()),
                None => Some(synth_display_entry(
                    KEY_DISPLAY_BIOME,
                    DEFAULT_PIXEL_BIOME_ID,
                    m,
                )),
            },
            _ => biome.cloned(),
        }
    } else if let Some(p) = palette
        .filter(|p| effective_mode_is_boring && biome.is_none_or(|b| p.rev > b.rev))
    {
        let derived = p
            .value
            .as_str()
            .map(normalize_minimal_biome_slug)
            .unwrap_or(DEFAULT_BIOME_ID);
        Some(synth_display_entry(KEY_DISPLAY_BIOME, derived, p))
    } else {
        biome.cloned()
    };

    DisplayCompatEntries {
        biome: resolved_biome,
        mode: resolved_mode,
        palette: resolved_palette,
    }
}

fn decode_entry_snapshot(
    key: String,
    val_json: &str,
    rev: i64,
    ts: i64,
    actor_id: String,
    origin_client_id: Option<String>,
) -> Result<ConfigEntrySnapshot, ConfigStoreError> {
    let value: Value = serde_json::from_str(val_json)
        .map_err(|err| ConfigStoreError::json("decode config_kv value", err))?;
    Ok(ConfigEntrySnapshot {
        key,
        value,
        rev: parse_nonneg_u64(rev, "config_kv.rev")?,
        updated_ts_ms: parse_nonneg_u64(ts, "config_kv.updated_ts_ms")?,
        actor_id,
        origin_client_id,
    })
}

fn parse_nonneg_u64(raw: i64, column: &str) -> Result<u64, ConfigStoreError> {
    u64::try_from(raw)
        .map_err(|_| ConfigStoreError::CorruptData(format!("negative {column}: {raw}")))
}

fn read_current_rev(conn: &Connection) -> Result<u64, ConfigStoreError> {
    let raw: i64 = conn
        .query_row(
            "SELECT current_rev FROM config_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|err| ConfigStoreError::sqlite("read config_meta.current_rev", err))?;
    parse_nonneg_u64(raw, "config_meta.current_rev")
}

fn bump_rev(tx: &Transaction<'_>, current_rev: u64) -> Result<(u64, i64), ConfigStoreError> {
    let next_rev = current_rev
        .checked_add(1)
        .ok_or_else(|| ConfigStoreError::InvalidParams("config_rev overflow".into()))?;
    let next_rev_i64 = i64::try_from(next_rev)
        .map_err(|_| ConfigStoreError::InvalidParams("config_rev exceeds i64::MAX".into()))?;
    tx.execute(
        "UPDATE config_meta SET current_rev = ?1 WHERE id = 1",
        [next_rev_i64],
    )
    .map_err(|err| ConfigStoreError::sqlite("bump config_meta.current_rev", err))?;
    Ok((next_rev, next_rev_i64))
}

fn upsert_kv_and_history(
    tx: &Transaction<'_>,
    audit: &WriteAuditCtx<'_>,
    key: &str,
    old_val: Option<&str>,
    new_val: &str,
) -> Result<(), ConfigStoreError> {
    upsert_kv_and_history_with_kv_rev(tx, audit, audit.rev, key, old_val, new_val)
}

fn upsert_kv_and_history_with_kv_rev(
    tx: &Transaction<'_>,
    audit: &WriteAuditCtx<'_>,
    kv_rev: i64,
    key: &str,
    old_val: Option<&str>,
    new_val: &str,
) -> Result<(), ConfigStoreError> {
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
            kv_rev,
            audit.ts_ms,
            audit.actor_id,
            audit.origin_client_id
        ],
    )
    .map_err(|err| ConfigStoreError::sqlite("upsert config_kv", err))?;

    tx.execute(
        "INSERT INTO config_history
            (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9)",
        params![
            audit.rev,
            key,
            old_val,
            new_val,
            audit.actor_id,
            audit.origin_client_id,
            audit.batch_id,
            audit.tag,
            audit.ts_ms
        ],
    )
    .map_err(|err| ConfigStoreError::sqlite("insert config_history", err))?;
    Ok(())
}

fn delete_kv_and_history(
    tx: &Transaction<'_>,
    audit: &WriteAuditCtx<'_>,
    key: &str,
    old_val: Option<&str>,
) -> Result<(), ConfigStoreError> {
    tx.execute("DELETE FROM config_kv WHERE key = ?1", [key])
        .map_err(|err| ConfigStoreError::sqlite("delete config_kv", err))?;

    tx.execute(
        "INSERT INTO config_history
            (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
         VALUES (?1, ?2, ?3, 'null', 1, ?4, ?5, ?6, ?7, ?8)",
        params![
            audit.rev,
            key,
            old_val,
            audit.actor_id,
            audit.origin_client_id,
            audit.batch_id,
            audit.tag,
            audit.ts_ms
        ],
    )
    .map_err(|err| ConfigStoreError::sqlite("insert config_history delete", err))?;
    Ok(())
}

fn committed_outcome(
    config_rev: u64,
    batch_id: String,
    changed_keys: Vec<String>,
    origin_client_id: Option<String>,
) -> ConfigWriteOutcome {
    let notification = ConfigChangeNotification {
        config_rev,
        batch_id: batch_id.clone(),
        changed_keys: changed_keys.clone(),
        origin_client_id: origin_client_id.clone(),
    };
    ConfigWriteOutcome {
        config_rev,
        batch_id,
        changed_keys,
        no_op: false,
        dry_run: false,
        origin_client_id,
        notification: Some(notification),
    }
}

fn validate_actor_and_client(
    actor_id: &str,
    origin_client_id: Option<&str>,
) -> Result<(), ConfigStoreError> {
    if actor_id.is_empty() || actor_id.len() > 128 || has_control_bytes(actor_id) {
        return Err(ConfigStoreError::InvalidParams(
            "actor_id must be 1..=128 printable bytes".into(),
        ));
    }
    if let Some(cid) = origin_client_id {
        if cid.is_empty() || cid.len() > 128 || has_control_bytes(cid) {
            return Err(ConfigStoreError::InvalidParams(
                "origin_client_id must be 1..=128 printable bytes".into(),
            ));
        }
    }
    Ok(())
}

fn has_control_bytes(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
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
