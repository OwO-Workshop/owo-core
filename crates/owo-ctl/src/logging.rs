//! Lean, zero-new-dependency structured JSONL logger for OwO Rust products
//! (`policies/logging.md`, `ADR-0002`).
//!
//! Features:
//! - Canonical [`LogLevel`] (`Trace | Debug | Info | Warn | Error | Off`)
//! - Lock-free [`AtomicU8`] runtime level filter with hot-reload [`OwoLogger::set_level`]
//! - `OWO_LOG` environment override (`OWO_LOG=debug` or `OWO_LOG=mux=trace,owod=debug`)
//! - Hardened `0700` directory + `0600` `O_NOFOLLOW` JSONL files at
//!   `$OWO_HOME/global/logs/<service>.jsonl` (fallback `~/.owo/global/logs/<service>.jsonl`)
//!   with size-based rotation
//! - Built-in ANSI/VT escape stripping and `ADR-0002` key/value redaction

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::is_valid_service_id;

/// Replacement string emitted when `ADR-0002` redaction scrubs a field or value.
pub const REDACTED: &str = "[REDACTED]";

/// Default maximum size per active JSONL file in MiB (`policies/logging.md` §2.1).
pub const DEFAULT_MAX_FILE_MB: u64 = 10;

/// Minimum allowed `max_file_mb` (`schemas/v1/owo.schema.json`).
pub const MIN_MAX_FILE_MB: u64 = 1;

/// Maximum allowed `max_file_mb` (`schemas/v1/owo.schema.json`).
pub const MAX_MAX_FILE_MB: u64 = 256;

/// Default maximum number of rotated JSONL files retained per service.
pub const DEFAULT_MAX_ROTATED_FILES: usize = 5;

/// Minimum allowed `max_rotated_files` (`schemas/v1/owo.schema.json`).
pub const MIN_MAX_ROTATED_FILES: usize = 1;

/// Maximum allowed `max_rotated_files` (`schemas/v1/owo.schema.json`).
pub const MAX_MAX_ROTATED_FILES: usize = 32;

/// Canonical OwO structured logging levels (`policies/logging.md` §1).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    #[default]
    Info = 2,
    Warn = 3,
    Error = 4,
    Off = 5,
}

impl LogLevel {
    /// Canonical lowercase string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Off => "off",
        }
    }

    /// Convert a raw `u8` (from `AtomicU8`) back to a [`LogLevel`], defaulting to `Info`.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Trace,
            1 => Self::Debug,
            2 => Self::Info,
            3 => Self::Warn,
            4 => Self::Error,
            5 => Self::Off,
            _ => Self::Info,
        }
    }

    /// Returns `true` when a logger configured at `self` should emit a record at `record_level`.
    #[must_use]
    pub const fn allows(self, record_level: Self) -> bool {
        (self as u8) < (Self::Off as u8)
            && (record_level as u8) < (Self::Off as u8)
            && (record_level as u8) >= (self as u8)
    }
}

impl FromStr for LogLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "trace" => Ok(Self::Trace),
            "debug" => Ok(Self::Debug),
            "info" => Ok(Self::Info),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            "off" => Ok(Self::Off),
            other => Err(format!("invalid OwO log level: {other:?}")),
        }
    }
}

/// Configuration used to construct an [`OwoLogger`].
#[derive(Debug, Clone)]
pub struct LoggerConfig {
    /// Canonical service ID (`^[a-z0-9][a-z0-9_-]{0,31}$`).
    pub service: String,
    /// Initial configured level (from `owo.toml` `[logging]`; defaults to `Info`).
    pub level: LogLevel,
    /// Optional explicit log directory override (defaults to `$OWO_HOME/global/logs` or `~/.owo/global/logs`).
    pub log_dir: Option<PathBuf>,
    /// Maximum size in bytes before rotating `<service>.jsonl`.
    pub max_file_bytes: u64,
    /// Maximum number of rotated files retained (`1..=32`).
    pub max_rotated_files: usize,
    /// Optional `OWO_LOG` environment value override (defaults to reading `std::env::var("OWO_LOG")`).
    pub env_override: Option<LogLevel>,
}

impl LoggerConfig {
    /// Construct a default configuration for `service` reading `OWO_LOG` from the environment.
    #[must_use]
    pub fn for_service(service: impl Into<String>) -> Self {
        let service = service.into();
        let env_override = std::env::var("OWO_LOG")
            .ok()
            .and_then(|raw| parse_owo_log_env(&raw, &service));
        Self {
            service,
            level: LogLevel::Info,
            log_dir: None,
            max_file_bytes: DEFAULT_MAX_FILE_MB * 1024 * 1024,
            max_rotated_files: DEFAULT_MAX_ROTATED_FILES,
            env_override,
        }
    }

    /// Set the rotation threshold in MiB, clamped to `1..=256`.
    #[must_use]
    pub fn with_max_file_mb(mut self, mb: u64) -> Self {
        let clamped = mb.clamp(MIN_MAX_FILE_MB, MAX_MAX_FILE_MB);
        self.max_file_bytes = clamped * 1024 * 1024;
        self
    }

    /// Set the number of retained rotated files, clamped to `1..=32`.
    #[must_use]
    pub fn with_max_rotated_files(mut self, count: usize) -> Self {
        self.max_rotated_files = count.clamp(MIN_MAX_ROTATED_FILES, MAX_MAX_ROTATED_FILES);
        self
    }
}

/// Optional correlation IDs attached to a structured log record.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogContext<'a> {
    pub session_id: Option<&'a str>,
    pub request_id: Option<&'a str>,
}

#[derive(Serialize)]
struct LogRecord<'a> {
    ts: String,
    level: LogLevel,
    service: &'a str,
    target: Cow<'a, str>,
    event: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<Cow<'a, str>>,
    fields: Map<String, Value>,
}

/// Thread-safe, lock-free-filtered JSONL logger backed by `$OWO_HOME/global/logs/<service>.jsonl`.
pub struct OwoLogger {
    service: String,
    level: AtomicU8,
    env_override: Option<LogLevel>,
    log_dir: PathBuf,
    max_file_bytes: u64,
    max_rotated_files: usize,
    sink_lock: Mutex<()>,
}

static GLOBAL_LOGGER: OnceLock<OwoLogger> = OnceLock::new();

impl OwoLogger {
    /// Create a new [`OwoLogger`], validating the service ID and resolving the log directory.
    pub fn new(config: LoggerConfig) -> io::Result<Self> {
        if !is_valid_service_id(&config.service) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid OwO logging service ID: {:?}", config.service),
            ));
        }
        let log_dir = match config.log_dir {
            Some(dir) => dir,
            None => default_log_dir().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "unable to resolve OWO_HOME or HOME for ~/.owo/global/logs",
                )
            })?,
        };
        let max_file_bytes = config.max_file_bytes.max(1);
        let max_rotated_files = config
            .max_rotated_files
            .clamp(MIN_MAX_ROTATED_FILES, MAX_MAX_ROTATED_FILES);
        Ok(Self {
            service: config.service,
            level: AtomicU8::new(config.level as u8),
            env_override: config.env_override,
            log_dir,
            max_file_bytes,
            max_rotated_files,
            sink_lock: Mutex::new(()),
        })
    }

    /// Initialize the process-wide singleton logger (first call wins).
    pub fn init_global(config: LoggerConfig) -> io::Result<&'static Self> {
        let logger = Self::new(config)?;
        let _ = GLOBAL_LOGGER.set(logger);
        GLOBAL_LOGGER
            .get()
            .ok_or_else(|| io::Error::other("global OwO logger initialization failed unexpectedly"))
    }

    /// Access the process-wide singleton logger if initialized.
    #[must_use]
    pub fn global() -> Option<&'static Self> {
        GLOBAL_LOGGER.get()
    }

    /// Return the configured (hot-reloadable) log level.
    #[must_use]
    pub fn level(&self) -> LogLevel {
        LogLevel::from_u8(self.level.load(Ordering::Relaxed))
    }

    /// Return the effective log level (`OWO_LOG` override takes precedence over configured level).
    #[must_use]
    pub fn effective_level(&self) -> LogLevel {
        self.env_override.unwrap_or_else(|| self.level())
    }

    /// Atomically update the runtime log level (called on `owod` `config.changed` / `state.publish`
    /// or `owo-config-core` `kqueue` hot reload).
    pub fn set_level(&self, level: LogLevel) {
        self.level.store(level as u8, Ordering::Relaxed);
    }

    /// Return the canonical service ID owned by this logger.
    #[must_use]
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Return the active JSONL log file path (`<log_dir>/<service>.jsonl`).
    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.log_dir.join(format!("{}.jsonl", self.service))
    }

    /// Check whether a record at `record_level` would be emitted (lock-free fast path).
    #[must_use]
    pub fn is_enabled(&self, record_level: LogLevel) -> bool {
        self.effective_level().allows(record_level)
    }

    /// Emit a structured JSONL log record if `level` passes the active filter.
    ///
    /// Strips ANSI escape sequences and performs `ADR-0002` redaction before serialization.
    /// Never panics.
    pub fn emit(
        &self,
        level: LogLevel,
        target: &str,
        event: &str,
        ctx: LogContext<'_>,
        fields: Map<String, Value>,
    ) -> io::Result<()> {
        if !self.is_enabled(level) {
            return Ok(());
        }
        let line = format_record_line(
            SystemTime::now(),
            level,
            &self.service,
            target,
            event,
            ctx,
            fields,
        )?;
        self.write_line(line.as_bytes())
    }

    /// Convenience helper for emitting a record without correlation IDs.
    pub fn log(
        &self,
        level: LogLevel,
        target: &str,
        event: &str,
        fields: Map<String, Value>,
    ) -> io::Result<()> {
        self.emit(level, target, event, LogContext::default(), fields)
    }

    fn write_line(&self, line: &[u8]) -> io::Result<()> {
        let _guard = self
            .sink_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure_log_dir(&self.log_dir)?;
        let path = self.log_path();
        let mut file = open_log_file(&path)?;
        let current_len = file.metadata()?.len();
        if current_len > 0 && current_len.saturating_add(line.len() as u64) > self.max_file_bytes {
            drop(file);
            rotate_log_files(&path, self.max_rotated_files)?;
            file = open_log_file(&path)?;
        }
        file.write_all(line)?;
        file.flush()
    }
}

/// Resolve the canonical OwO log directory from explicit `OWO_HOME` / `HOME` values
/// (`$OWO_HOME/global/logs`, falling back to `$HOME/.owo/global/logs`).
#[must_use]
pub fn default_log_dir_with(owo_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let base = match owo_home.filter(|p| !p.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None => home.filter(|p| !p.as_os_str().is_empty())?.join(".owo"),
    };
    Some(base.join("global").join("logs"))
}

/// Resolve the default canonical OwO log directory (`$OWO_HOME/global/logs`, fallback
/// `$HOME/.owo/global/logs`).
#[must_use]
pub fn default_log_dir() -> Option<PathBuf> {
    let owo_home = std::env::var_os("OWO_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    default_log_dir_with(owo_home.as_deref(), home.as_deref())
}

/// Parse an `OWO_LOG` environment directive for `service`.
///
/// Accepts either a bare level (`"debug"`) or comma-separated directives
/// (`"info,mux=trace,owod=debug"`). An exact `<service>=<level>` directive takes
/// precedence over a bare fallback level.
#[must_use]
pub fn parse_owo_log_env(raw: &str, service: &str) -> Option<LogLevel> {
    let mut fallback: Option<LogLevel> = None;
    let mut specific: Option<LogLevel> = None;
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((svc, lvl)) = trimmed.split_once('=') {
            if svc.trim().eq_ignore_ascii_case(service)
                && let Ok(parsed) = LogLevel::from_str(lvl)
            {
                specific = Some(parsed);
            }
        } else if let Ok(parsed) = LogLevel::from_str(trimmed) {
            fallback = Some(parsed);
        }
    }
    specific.or(fallback)
}

/// ASCII Escape byte (`ESC`, `0x1b`) starting 7-bit ANSI/VT control sequences.
const ASCII_ESC: u8 = 0x1b;

/// ASCII Bell byte (`BEL`, `0x07`) terminating OSC/DCS/PM/APC string sequences.
const ASCII_BEL: u8 = 0x07;

/// UTF-8 leading byte for Unicode C1 control characters (`U+0080..=U+00BF`).
const UTF8_C1_LEAD: u8 = 0xc2;

/// Second UTF-8 byte for C1 DCS (`U+0090`).
const UTF8_C1_DCS: u8 = 0x90;

/// Second UTF-8 byte for C1 SOS (`U+0098`).
const UTF8_C1_SOS: u8 = 0x98;

/// Second UTF-8 byte for C1 CSI (`U+009B`).
const UTF8_C1_CSI: u8 = 0x9b;

/// Second UTF-8 byte for C1 ST (`U+009C`, String Terminator).
const UTF8_C1_ST: u8 = 0x9c;

/// Second UTF-8 byte for C1 OSC (`U+009D`).
const UTF8_C1_OSC: u8 = 0x9d;

/// Second UTF-8 byte for C1 PM (`U+009E`).
const UTF8_C1_PM: u8 = 0x9e;

/// Second UTF-8 byte for C1 APC (`U+009F`).
const UTF8_C1_APC: u8 = 0x9f;

/// AWS IAM long-term access key ID prefix.
const AWS_ACCESS_KEY_PREFIX: &str = "AKIA";

/// Minimum suffix length after `AKIA` to classify a token as an AWS access key ID
/// (real IAM keys have 16 `[A-Z0-9]` chars; 12 catches synthetic keys without false positives on prose).
const MIN_AWS_KEY_SUFFIX_LEN: usize = 12;

/// Base64url prefix of JSON-encoded JWT headers (`{"...`).
const JWT_HEADER_PREFIX: &str = "eyJ";

/// Minimum base64url length for the `eyJ`-prefixed JWT header segment (6 bytes decodes to 4 bytes,
/// the smallest non-empty JSON object `{"a"}` / compact synthetic headers like `eyJhbG`).
const MIN_JWT_HEADER_LEN: usize = 6;

/// Minimum base64url length for a JWT payload segment (4 bytes decodes to 3 bytes, covering
/// minimal JSON `{}` or compact synthetic payloads while rejecting 1–3 char fragments).
const MIN_JWT_PAYLOAD_LEN: usize = 4;

/// URL scheme-to-authority separator scanned for embedded `user:pass@` credentials.
const URL_SCHEME_SEPARATOR: &str = "://";

/// Minimum suffix length after generic `sk-` to classify a token as an API key
/// (avoids false positives on short hyphenated identifiers while catching real & synthetic keys).
const MIN_SK_SUFFIX_LEN: usize = 12;

/// Google API key prefix (`AIza` followed by 35 `[A-Za-z0-9_-]` chars; `>= 12` catches synthetic keys).
const GOOGLE_API_KEY_PREFIX: &str = "AIza";
const MIN_GOOGLE_KEY_SUFFIX_LEN: usize = 12;

/// Case-insensitive HTTP Bearer authorization scheme prefix (`RFC 6750` / `RFC 9110`).
const BEARER_SCHEME_PREFIX: &[u8] = b"bearer ";

/// Strip ANSI/VT escape sequences (7-bit CSI, OSC, DCS/SOS/PM/APC, 2-byte ESC, and 8-bit C1
/// CSI/DCS/SOS/OSC/PM/APC) from `input` without panicking.
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    strip_ansi_cow(input).into_owned()
}

fn is_c1_st_introducer(second_byte: u8) -> bool {
    matches!(
        second_byte,
        UTF8_C1_DCS | UTF8_C1_SOS | UTF8_C1_OSC | UTF8_C1_PM | UTF8_C1_APC
    )
}

fn strip_ansi_cow(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !has_ansi_lead(bytes) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chunk_start = 0usize;
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == ASCII_ESC {
            if let Some(seg) = input.get(chunk_start..i) {
                out.push_str(seg);
            }
            i = skip_esc_sequence(bytes, i);
            chunk_start = i;
        } else if b == UTF8_C1_LEAD
            && let Some(&next_b) = bytes.get(i + 1)
            && (next_b == UTF8_C1_CSI || is_c1_st_introducer(next_b))
        {
            if let Some(seg) = input.get(chunk_start..i) {
                out.push_str(seg);
            }
            i = if next_b == UTF8_C1_CSI {
                skip_csi_body(bytes, i + 2)
            } else {
                skip_st_terminated(bytes, i + 2)
            };
            chunk_start = i;
        } else {
            i += 1;
        }
    }
    if let Some(tail) = input.get(chunk_start..) {
        out.push_str(tail);
    }
    Cow::Owned(out)
}

fn has_ansi_lead(bytes: &[u8]) -> bool {
    bytes.iter().enumerate().any(|(idx, &b)| {
        b == ASCII_ESC
            || (b == UTF8_C1_LEAD
                && bytes
                    .get(idx + 1)
                    .is_some_and(|&n| n == UTF8_C1_CSI || is_c1_st_introducer(n)))
    })
}

fn skip_esc_sequence(bytes: &[u8], esc_pos: usize) -> usize {
    let next = esc_pos + 1;
    let Some(&lead) = bytes.get(next) else {
        return next;
    };
    match lead {
        b'[' => skip_csi_body(bytes, next + 1),
        b']' | b'P' | b'X' | b'^' | b'_' => skip_st_terminated(bytes, next + 1),
        // ECMA-48 nF sequence: intermediate bytes (0x20..=0x2f) + final byte (0x30..=0x7e).
        0x20..=0x2f => {
            let mut i = next + 1;
            while matches!(bytes.get(i), Some(0x20..=0x2f)) {
                i += 1;
            }
            if matches!(bytes.get(i), Some(0x30..=0x7e)) {
                i + 1
            } else {
                i
            }
        }
        // ECMA-48 2-byte Fe/Fp/Fs sequence: final byte (0x30..=0x7e).
        0x30..=0x7e => next + 1,
        _ => next,
    }
}

fn skip_csi_body(bytes: &[u8], mut i: usize) -> usize {
    // ECMA-48 CSI: parameter bytes (0x30..=0x3f), intermediates (0x20..=0x2f), final (0x40..=0x7e).
    while matches!(bytes.get(i), Some(0x30..=0x3f)) {
        i += 1;
    }
    while matches!(bytes.get(i), Some(0x20..=0x2f)) {
        i += 1;
    }
    if matches!(bytes.get(i), Some(0x40..=0x7e)) {
        i + 1
    } else {
        i
    }
}

fn skip_st_terminated(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if b == ASCII_BEL {
            return i + 1;
        }
        if b == ASCII_ESC && bytes.get(i + 1) == Some(&b'\\') {
            return i + 2;
        }
        if b == UTF8_C1_LEAD && bytes.get(i + 1) == Some(&UTF8_C1_ST) {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

/// Strip ANSI escapes and redact sensitive keys and values recursively per `ADR-0002`
/// (`policies/logging.md` §4).
#[must_use]
pub fn redact_fields(fields: Map<String, Value>) -> Map<String, Value> {
    fields
        .into_iter()
        .map(|(k, v)| {
            let clean_key = strip_ansi_cow(&k).into_owned();
            if is_sensitive_value(&clean_key) {
                (REDACTED.to_owned(), Value::String(REDACTED.to_owned()))
            } else if is_sensitive_key(&clean_key) {
                (clean_key, Value::String(REDACTED.to_owned()))
            } else {
                (clean_key, redact_value(v))
            }
        })
        .collect()
}

fn redact_value(val: Value) -> Value {
    match val {
        Value::String(s) => {
            let clean = strip_ansi_cow(&s);
            if is_sensitive_value(&clean) {
                Value::String(REDACTED.to_owned())
            } else {
                match clean {
                    Cow::Borrowed(_) => Value::String(s),
                    Cow::Owned(stripped) => Value::String(stripped),
                }
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        Value::Object(map) => Value::Object(redact_fields(map)),
        other => other,
    }
}

fn sanitize_metadata(val: &str) -> Cow<'_, str> {
    let clean = strip_ansi_cow(val);
    if is_sensitive_value(&clean) {
        Cow::Borrowed(REDACTED)
    } else {
        clean
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    const SENSITIVE_KEYS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "authorization",
        "api_key",
        "apikey",
        "access_code",
        "clipboard",
        "transcript",
        "raw_text",
        "characters",
        "private_key",
        "cookie",
    ];
    SENSITIVE_KEYS.iter().any(|needle| lower.contains(needle))
}

pub(crate) fn is_sensitive_value(val: &str) -> bool {
    contains_raw_secret_clean(val)
}

/// Returns `true` if `input` (after stripping ANSI escapes) contains any raw secret token:
/// PEM private key blocks, JWT `eyJ...`, `sk-ant-`, `sk-proj-`, generic `sk-`, `github_pat_`,
/// `ghp_`, `gho_`, `xox[baprs]-`, `tskey-`, `AIza`, AWS `AKIA`, `Bearer <token>`, or URL
/// userinfo credentials (`scheme://user:pass@host`).
#[must_use]
pub fn contains_raw_secret(input: &str) -> bool {
    let clean = strip_ansi_cow(input);
    contains_raw_secret_clean(&clean)
}

/// Strips ANSI escape sequences and redacts inline secrets in free-form text while preserving
/// surrounding non-secret prose and whitespace. Fails closed (`!contains_raw_secret(&out)`).
#[must_use]
pub fn redact_text(input: &str) -> String {
    let clean = strip_ansi_cow(input);
    if !contains_raw_secret_clean(&clean) {
        return clean.into_owned();
    }

    let after_pem = redact_pem_blocks(&clean);
    if !contains_raw_secret_clean(&after_pem) {
        return after_pem;
    }

    let mut out = String::with_capacity(after_pem.len());
    let bytes = after_pem.as_bytes();
    let mut i = 0usize;
    let mut expect_bearer_token = false;
    let mut pending_ws: Option<&str> = None;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(ws) = after_pem.get(ws_start..i) {
                if expect_bearer_token {
                    if ws.contains('\n') || ws.contains('\r') {
                        // Do not swallow tokens across line breaks.
                        expect_bearer_token = false;
                        out.push_str(ws);
                    } else {
                        pending_ws = Some(ws);
                    }
                } else {
                    out.push_str(ws);
                }
            }
            continue;
        }

        let tok_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(token) = after_pem.get(tok_start..i) else {
            continue;
        };

        if expect_bearer_token {
            expect_bearer_token = false;
            pending_ws = None;
            // Already emitted `[REDACTED]` for the `Bearer <token>` pair.
            continue;
        }

        if ends_with_bearer_keyword(token) && has_same_line_following_token(bytes, i) {
            let split_at = token.len().saturating_sub(6);
            let prefix = &token[..split_at];
            let keyword = &token[split_at..];
            if contains_raw_secret_clean(prefix) {
                out.push_str(REDACTED);
            } else {
                out.push_str(prefix);
                out.push_str(keyword);
                out.push(' ');
                out.push_str(REDACTED);
            }
            expect_bearer_token = true;
            continue;
        }

        let candidate = if has_url_credentials(token) {
            Cow::Owned(redact_url_credentials_in_token(token))
        } else {
            Cow::Borrowed(token)
        };

        if contains_raw_secret_clean(&candidate) {
            if let Some((lhs, rhs)) = candidate.split_once('=')
                && !lhs.is_empty()
                && !contains_raw_secret_clean(lhs)
                && contains_raw_secret_clean(rhs)
            {
                out.push_str(lhs);
                out.push('=');
                out.push_str(REDACTED);
            } else {
                out.push_str(REDACTED);
            }
        } else {
            out.push_str(&candidate);
        }
    }

    if let Some(ws) = pending_ws {
        out.push_str(ws);
    }

    // Final fail-closed backstop guarantees no secret survives tokenization edge cases.
    if contains_raw_secret_clean(&out) {
        REDACTED.to_owned()
    } else {
        out
    }
}

fn ends_with_bearer_keyword(token: &str) -> bool {
    const BEARER: &[u8] = b"bearer";
    let bytes = token.as_bytes();
    if bytes.len() < BEARER.len() {
        return false;
    }
    let start = bytes.len() - BEARER.len();
    let prev_is_alnum = start
        .checked_sub(1)
        .and_then(|idx| bytes.get(idx))
        .is_some_and(u8::is_ascii_alphanumeric);
    !prev_is_alnum && bytes[start..].eq_ignore_ascii_case(BEARER)
}

fn has_same_line_following_token(bytes: &[u8], mut idx: usize) -> bool {
    let mut saw_space = false;
    while let Some(&b) = bytes.get(idx) {
        if b == b' ' || b == b'\t' {
            saw_space = true;
            idx += 1;
        } else {
            return saw_space && b != b'\n' && b != b'\r';
        }
    }
    false
}

fn redact_pem_blocks(input: &str) -> String {
    const BEGIN_MARKER: &str = "-----BEGIN ";
    const END_MARKER: &str = "-----END ";
    const DASHES: &str = "-----";

    if !input.contains(BEGIN_MARKER) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input.get(cursor..).and_then(|s| s.find(BEGIN_MARKER)) {
        let start = cursor + rel;
        if let Some(prefix) = input.get(cursor..start) {
            out.push_str(prefix);
        }
        out.push_str(REDACTED);
        let search_from = start + BEGIN_MARKER.len();
        if let Some(end_rel) = input.get(search_from..).and_then(|s| s.find(END_MARKER)) {
            let end_start = search_from + end_rel + END_MARKER.len();
            if let Some(close_rel) = input.get(end_start..).and_then(|s| s.find(DASHES)) {
                cursor = end_start + close_rel + DASHES.len();
                continue;
            }
        }
        // Unterminated PEM block: redact to end of input fail-closed.
        cursor = input.len();
        break;
    }
    if let Some(tail) = input.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn redact_url_credentials_in_token(token: &str) -> String {
    let bytes = token.as_bytes();
    let sep_len = URL_SCHEME_SEPARATOR.len();
    let mut out = String::with_capacity(token.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = token
        .get(search..)
        .and_then(|s| s.find(URL_SCHEME_SEPARATOR))
    {
        let sep = search + rel;
        let has_scheme = sep
            .checked_sub(1)
            .and_then(|idx| bytes.get(idx))
            .is_some_and(|&b| is_url_scheme_char(b));
        let auth_start = sep + sep_len;
        if has_scheme && let Some(after_scheme) = token.get(auth_start..) {
            let auth_end_rel = after_scheme
                .bytes()
                .position(is_authority_terminator)
                .unwrap_or(after_scheme.len());
            if let Some(authority) = after_scheme.get(..auth_end_rel)
                && let Some((userinfo, host)) = authority.rsplit_once('@')
                && !host.is_empty()
                && let Some((_user, pass)) = userinfo.split_once(':')
                && !pass.is_empty()
            {
                if let Some(prefix) = token.get(cursor..auth_start) {
                    out.push_str(prefix);
                }
                out.push_str(REDACTED);
                out.push('@');
                out.push_str(host);
                cursor = auth_start + auth_end_rel;
                search = cursor;
                continue;
            }
        }
        search = auth_start;
    }
    if let Some(tail) = token.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn contains_raw_secret_clean(val: &str) -> bool {
    const SENSITIVE_PREFIXES: &[&str] = &[
        "-----BEGIN ",
        "ghp_",
        "gho_",
        "github_pat_",
        "sk-ant-",
        "sk-proj-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "tskey-",
    ];
    SENSITIVE_PREFIXES.iter().any(|needle| val.contains(needle))
        || contains_bearer_secret(val)
        || contains_sk_secret(val)
        || contains_google_api_key(val)
        || contains_aws_access_key(val)
        || contains_jwt(val)
        || has_url_credentials(val)
}

fn contains_bearer_secret(val: &str) -> bool {
    let bytes = val.as_bytes();
    let needle = BEARER_SCHEME_PREFIX;
    if bytes.len() <= needle.len() {
        return false;
    }
    for start in 0..=(bytes.len() - needle.len()) {
        if let Some(window) = bytes.get(start..start + needle.len())
            && window.eq_ignore_ascii_case(needle)
        {
            let prev_is_alnum = start
                .checked_sub(1)
                .and_then(|idx| bytes.get(idx))
                .is_some_and(u8::is_ascii_alphanumeric);
            if prev_is_alnum {
                continue;
            }
            if let Some(rest) = val.get(start + needle.len()..) {
                let tok = rest.trim_start_matches([' ', '\t']);
                let tok_end = tok
                    .find(char::is_whitespace)
                    .unwrap_or(tok.len());
                let token = &tok[..tok_end];
                if !token.is_empty() && token != REDACTED {
                    return true;
                }
            }
        }
    }
    false
}

fn contains_sk_secret(val: &str) -> bool {
    let bytes = val.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = val.get(offset..).and_then(|s| s.find("sk-")) {
        let start = offset + rel;
        let prev_is_alnum = start
            .checked_sub(1)
            .and_then(|idx| bytes.get(idx))
            .is_some_and(u8::is_ascii_alphanumeric);
        if !prev_is_alnum {
            let suffix_len = bytes.get(start + 3..).map_or(0, |tail| {
                tail.iter()
                    .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    .count()
            });
            if suffix_len >= MIN_SK_SUFFIX_LEN {
                return true;
            }
        }
        offset = start + 3;
    }
    false
}

fn contains_google_api_key(val: &str) -> bool {
    let bytes = val.as_bytes();
    let prefix_len = GOOGLE_API_KEY_PREFIX.len();
    let mut offset = 0usize;
    while let Some(rel) = val
        .get(offset..)
        .and_then(|s| s.find(GOOGLE_API_KEY_PREFIX))
    {
        let start = offset + rel;
        let prev_is_alnum = start
            .checked_sub(1)
            .and_then(|idx| bytes.get(idx))
            .is_some_and(u8::is_ascii_alphanumeric);
        if !prev_is_alnum {
            let suffix_len = bytes.get(start + prefix_len..).map_or(0, |tail| {
                tail.iter()
                    .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    .count()
            });
            if suffix_len >= MIN_GOOGLE_KEY_SUFFIX_LEN {
                return true;
            }
        }
        offset = start + prefix_len;
    }
    false
}

fn contains_aws_access_key(val: &str) -> bool {
    let bytes = val.as_bytes();
    let prefix_len = AWS_ACCESS_KEY_PREFIX.len();
    let mut offset = 0;
    while let Some(rel) = val
        .get(offset..)
        .and_then(|s| s.find(AWS_ACCESS_KEY_PREFIX))
    {
        let start = offset + rel;
        let prev_is_alnum = start
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(u8::is_ascii_alphanumeric);
        if !prev_is_alnum {
            let suffix_len = bytes.get(start + prefix_len..).map_or(0, |tail| {
                tail.iter()
                    .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    .count()
            });
            if suffix_len >= MIN_AWS_KEY_SUFFIX_LEN {
                return true;
            }
        }
        offset = start + prefix_len;
    }
    false
}

fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn contains_jwt(val: &str) -> bool {
    let bytes = val.as_bytes();
    let prefix_len = JWT_HEADER_PREFIX.len();
    let mut offset = 0;
    while let Some(rel) = val.get(offset..).and_then(|s| s.find(JWT_HEADER_PREFIX)) {
        let start = offset + rel;
        let prev_is_alnum = start
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(u8::is_ascii_alphanumeric);
        if !prev_is_alnum && let Some(tail) = bytes.get(start..) {
            let h_len = tail.iter().take_while(|&&b| is_base64url_byte(b)).count();
            let h_pad = tail
                .get(h_len..)
                .map_or(0, |r| r.iter().take_while(|&&b| b == b'=').count());
            if h_len >= MIN_JWT_HEADER_LEN && tail.get(h_len + h_pad) == Some(&b'.') {
                let after_h = tail.get(h_len + h_pad + 1..).unwrap_or_default();
                let p_len = after_h
                    .iter()
                    .take_while(|&&b| is_base64url_byte(b))
                    .count();
                let p_pad = after_h
                    .get(p_len..)
                    .map_or(0, |r| r.iter().take_while(|&&b| b == b'=').count());
                if p_len >= MIN_JWT_PAYLOAD_LEN && after_h.get(p_len + p_pad) == Some(&b'.') {
                    let after_p = after_h.get(p_len + p_pad + 1..).unwrap_or_default();
                    let s_len = after_p
                        .iter()
                        .take_while(|&&b| is_base64url_byte(b))
                        .count();
                    let payload_is_json_b64 =
                        after_h.starts_with(b"eyJ") || after_h.starts_with(b"eyI");
                    if s_len >= 1 || payload_is_json_b64 {
                        return true;
                    }
                }
            }
        }
        offset = start + prefix_len;
    }
    false
}

fn is_url_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

fn is_authority_terminator(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'/' | b'?' | b'#' | b'"' | b'<' | b'>' | b';' | b'{' | b'}' | b'|' | b'\\'
        )
}

fn has_url_credentials(val: &str) -> bool {
    let bytes = val.as_bytes();
    let sep_len = URL_SCHEME_SEPARATOR.len();
    let mut offset = 0;
    while let Some(rel) = val.get(offset..).and_then(|s| s.find(URL_SCHEME_SEPARATOR)) {
        let sep = offset + rel;
        let has_scheme = sep
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(|&b| is_url_scheme_char(b));
        if has_scheme && let Some(after_scheme) = val.get(sep + sep_len..) {
            let auth_end = after_scheme
                .bytes()
                .position(is_authority_terminator)
                .unwrap_or(after_scheme.len());
            if let Some(authority) = after_scheme.get(..auth_end)
                && let Some((userinfo, host)) = authority.rsplit_once('@')
                && !host.is_empty()
                && let Some((_user, pass)) = userinfo.split_once(':')
                && !pass.is_empty()
            {
                return true;
            }
        }
        offset = sep + sep_len;
    }
    false
}

fn format_record_line(
    now: SystemTime,
    level: LogLevel,
    service: &str,
    target: &str,
    event: &str,
    ctx: LogContext<'_>,
    fields: Map<String, Value>,
) -> io::Result<String> {
    let record = LogRecord {
        ts: format_rfc3339_utc(now),
        level,
        service,
        target: sanitize_metadata(target),
        event: sanitize_metadata(event),
        session_id: ctx.session_id.map(sanitize_metadata),
        request_id: ctx.request_id.map(sanitize_metadata),
        fields: redact_fields(fields),
    };
    let mut json = serde_json::to_string(&record)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    json.push('\n');
    Ok(json)
}

/// Format a [`SystemTime`] as an RFC 3339 UTC timestamp with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`) without external date crates.
#[must_use]
pub fn format_rfc3339_utc(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> `(Y, M, D)`).
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn current_euid() -> u32 {
    // SAFETY: `geteuid()` is a standard, thread-safe POSIX syscall with no preconditions.
    unsafe { libc::geteuid() }
}

fn ensure_log_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink log directory: {}", dir.display()),
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("log path is not a directory: {}", dir.display()),
                ));
            }
            if meta.uid() != current_euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("log directory not owned by current user: {}", dir.display()),
                ));
            }
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing group/world-writable log directory '{}' (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                        dir.display(),
                        dir.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn open_log_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("log target is not a regular file: {}", path.display()),
        ));
    }
    if meta.uid() != current_euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("log file not owned by current user: {}", path.display()),
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing group/world-writable log file '{}' (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                path.display(),
                path.display()
            ),
        ));
    }
    if mode & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

fn rotate_log_files(base: &Path, max_rotated_files: usize) -> io::Result<()> {
    let oldest = rotated_path(base, max_rotated_files);
    if oldest.exists() {
        fs::remove_file(&oldest)?;
    }
    for idx in (1..max_rotated_files).rev() {
        let src = rotated_path(base, idx);
        let dst = rotated_path(base, idx + 1);
        if src.exists() {
            fs::rename(&src, &dst)?;
        }
    }
    let first = rotated_path(base, 1);
    if base.exists() {
        fs::rename(base, &first)?;
        let _ = fs::set_permissions(&first, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    fn temp_test_dir(tag: &str) -> io::Result<PathBuf> {
        let root = std::env::var_os("OWO_TEST_TMPDIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let uniq = format!(
            "owo-ctl-log-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = root.join(uniq);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(dir)
    }

    #[test]
    fn log_level_ordering_and_filtering() {
        assert!(LogLevel::Trace.allows(LogLevel::Trace));
        assert!(LogLevel::Info.allows(LogLevel::Info));
        assert!(LogLevel::Info.allows(LogLevel::Warn));
        assert!(LogLevel::Info.allows(LogLevel::Error));
        assert!(!LogLevel::Info.allows(LogLevel::Debug));
        assert!(!LogLevel::Info.allows(LogLevel::Trace));
        assert!(!LogLevel::Off.allows(LogLevel::Error));
        assert!(!LogLevel::Trace.allows(LogLevel::Off));
        assert_eq!(LogLevel::from_str("DEBUG"), Ok(LogLevel::Debug));
        assert!(LogLevel::from_str("verbose").is_err());
    }

    #[test]
    fn parse_owo_log_env_precedence() {
        assert_eq!(parse_owo_log_env("debug", "mux"), Some(LogLevel::Debug));
        assert_eq!(
            parse_owo_log_env("info,mux=trace,owod=warn", "mux"),
            Some(LogLevel::Trace)
        );
        assert_eq!(
            parse_owo_log_env("info,mux=trace,owod=warn", "speak"),
            Some(LogLevel::Info)
        );
        assert_eq!(parse_owo_log_env("mux=debug", "speak"), None);
    }

    #[test]
    fn rfc3339_epoch_and_known_date() {
        assert_eq!(format_rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2026-12-10T17:00:00.123Z == 1796922000s + 123ms
        let ts = UNIX_EPOCH + Duration::from_secs(1_796_922_000) + Duration::from_millis(123);
        assert_eq!(format_rfc3339_utc(ts), "2026-12-10T17:00:00.123Z");
    }

    #[test]
    fn redacts_sensitive_keys_and_values() {
        let mut fields = Map::new();
        fields.insert("focused_pane".into(), Value::String("pane_1".into()));
        fields.insert("api_key".into(), Value::String("plain".into()));
        fields.insert("clipboard_text".into(), Value::String("copied".into()));
        fields.insert("transcript".into(), Value::String("hello world".into()));
        fields.insert("characters".into(), Value::String("a".into()));
        let fake_tok = ["ghp", "_12345678901234567890abcd"].concat();
        fields.insert("note".into(), Value::String(fake_tok));

        let redacted = redact_fields(fields);
        assert_eq!(
            redacted.get("focused_pane").and_then(Value::as_str),
            Some("pane_1")
        );
        for key in [
            "api_key",
            "clipboard_text",
            "transcript",
            "characters",
            "note",
        ] {
            assert_eq!(
                redacted.get(key).and_then(Value::as_str),
                Some(REDACTED),
                "expected {key} to be redacted"
            );
        }
    }

    #[test]
    fn writes_jsonl_respects_hot_reload_and_rotates() -> io::Result<()> {
        let dir = temp_test_dir("rotate")?;
        let log_dir = dir.join("logs");
        let logger = OwoLogger::new(LoggerConfig {
            service: "mux".into(),
            level: LogLevel::Info,
            log_dir: Some(log_dir.clone()),
            max_file_bytes: 200,
            max_rotated_files: 2,
            env_override: None,
        })?;

        // Filtered out at Info level
        logger.log(LogLevel::Debug, "mux::input", "input.key_drop", Map::new())?;
        assert!(!logger.log_path().exists());

        // Hot-reload to Debug
        logger.set_level(LogLevel::Debug);
        for idx in 0..4 {
            let mut fields = Map::new();
            fields.insert("focused_pane".into(), Value::String(format!("pane_{idx}")));
            fields.insert("key_kind".into(), Value::String("printable".into()));
            fields.insert("ime_composing".into(), Value::Bool(false));
            fields.insert("handled".into(), Value::Bool(true));
            logger.emit(
                LogLevel::Debug,
                "mux::input::ime",
                "input.key_event",
                LogContext {
                    session_id: Some("sess_1"),
                    request_id: None,
                },
                fields,
            )?;
        }

        let dir_mode = fs::metadata(&log_dir)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(logger.log_path())?.permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        let rotated_1 = rotated_path(&logger.log_path(), 1);
        assert!(
            rotated_1.exists(),
            "expected size-based rotation to create .1"
        );
        let rotated_3 = rotated_path(&logger.log_path(), 3);
        assert!(!rotated_3.exists(), "must not exceed max_rotated_files");

        let content = fs::read_to_string(logger.log_path())?;
        for line in content.lines() {
            let parsed: Value = serde_json::from_str(line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            assert_eq!(parsed["service"], "mux");
            assert_eq!(parsed["level"], "debug");
            assert_eq!(parsed["target"], "mux::input::ime");
            assert_eq!(parsed["event"], "input.key_event");
            assert_eq!(parsed["session_id"], "sess_1");
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn rejects_symlink_log_file_and_group_writable_dir() -> io::Result<()> {
        let dir = temp_test_dir("hardening")?;
        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched")?;

        let log_dir = dir.join("logs");
        fs::DirBuilder::new().mode(0o700).create(&log_dir)?;
        symlink(&victim, log_dir.join("mux.jsonl"))?;

        let logger = OwoLogger::new(LoggerConfig {
            service: "mux".into(),
            level: LogLevel::Info,
            log_dir: Some(log_dir.clone()),
            max_file_bytes: 1024,
            max_rotated_files: 2,
            env_override: None,
        })?;
        assert!(
            logger
                .log(LogLevel::Info, "mux", "test.symlink", Map::new())
                .is_err()
        );
        assert_eq!(fs::read_to_string(&victim)?, "untouched");

        fs::remove_file(log_dir.join("mux.jsonl"))?;
        fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o770))?;
        assert!(
            logger
                .log(LogLevel::Info, "mux", "test.perms", Map::new())
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn strips_ansi_escape_sequences_before_jsonl_serialization() -> io::Result<()> {
        assert_eq!(strip_ansi("plain text 🐱"), "plain text 🐱");
        assert_eq!(strip_ansi("\x1b[31;1merror\x1b[0m: done"), "error: done");
        assert_eq!(strip_ansi("\x1b[38;2;255;0;0mrgb\x1b[0m"), "rgb");
        assert_eq!(strip_ansi("\x1b]0;Window Title 🐱\x07ok"), "ok");
        assert_eq!(
            strip_ansi("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi("\x1bP1$r0m\x1b\\after_dcs"), "after_dcs");
        assert_eq!(strip_ansi("\x1b(Bascii\x1b7\x1b8"), "ascii");
        assert_eq!(strip_ansi("trailing\x1b"), "trailing");
        assert_eq!(strip_ansi("\u{009b}31mc1_csi\u{009b}0m"), "c1_csi");
        assert_eq!(strip_ansi("\u{009d}0;c1_title\u{009c}c1_osc"), "c1_osc");

        let dir = temp_test_dir("ansi-jsonl")?;
        let logger = OwoLogger::new(LoggerConfig {
            service: "mux".into(),
            level: LogLevel::Info,
            log_dir: Some(dir.join("logs")),
            max_file_bytes: 4096,
            max_rotated_files: 1,
            env_override: None,
        })?;

        let mut nested_obj = Map::new();
        nested_obj.insert("inner".into(), Value::String("\x1b[34mblue\x1b[0m".into()));
        let mut fields = Map::new();
        fields.insert(
            "\x1b[32mstatus\x1b[0m".into(),
            Value::String("\x1b[31mfailed\x1b[0m".into()),
        );
        fields.insert(
            "nested".into(),
            Value::Array(vec![Value::String("\x1b]0;title\x07clean".into())]),
        );
        fields.insert("obj".into(), Value::Object(nested_obj));
        logger.emit(
            LogLevel::Warn,
            "\x1b[33mmux::tty\x1b[0m",
            "\x1b[1mpty.output\x1b[0m",
            LogContext {
                session_id: Some("\x1b[36mses_1\x1b[0m"),
                request_id: Some("\x1b[35mreq_1\x1b[0m"),
            },
            fields,
        )?;
        let line = fs::read_to_string(logger.log_path())?;
        assert!(!line.contains('\x1b'), "raw ESC leaked into JSONL: {line}");
        assert!(
            !line.contains('\u{009b}'),
            "raw C1 CSI leaked into JSONL: {line}"
        );
        let parsed: Value = serde_json::from_str(line.trim())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        assert_eq!(parsed["target"], "mux::tty");
        assert_eq!(parsed["event"], "pty.output");
        assert_eq!(parsed["session_id"], "ses_1");
        assert_eq!(parsed["request_id"], "req_1");
        assert_eq!(parsed["fields"]["status"], "failed");
        assert_eq!(parsed["fields"]["nested"][0], "clean");
        assert_eq!(parsed["fields"]["obj"]["inner"], "blue");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn redacts_github_pat_akia_jwt_and_url_credentials() -> io::Result<()> {
        let pat = ["github", "_pat_11ABCDEF0123456789_secret"].concat();
        let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let aws_min_bound = ["AKIA", "0123456789AB"].concat();
        let aws_embedded = format!("aws_id={}", ["AKIA", "0123456789ABCDEF"].concat());
        let jwt = [
            "eyJ",
            "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ]
        .concat();
        let jwt_embedded = format!("bearer failed: {jwt}");
        let jwt_delim_underscore = format!("token_{jwt}");
        let jwt_delim_dash = format!("jwt-{jwt}");
        let jwt_min_bound = ["eyJ", "abc.", "abcd.", "s"].concat();
        let jwt_unsigned = ["eyJ", "hbGciOiJub25lIn0.", "eyJzdWIiOiIxIn0."].concat();
        let bearer_lower = ["bearer", " opaque-token-xyz"].concat();
        let url_https = ["https://", "alice", ":", "s3cr3t", "@api.example.com/v1"].concat();
        let url_subdelims = [
            "postgres://",
            "admin",
            ":",
            "p,a's)s",
            "@db.internal:5432/app",
        ]
        .concat();
        let url_redis = ["redis://", ":topsecret", "@127.0.0.1:6379/0"].concat();
        let url_ipv6 = ["https://", "u", ":", "p", "@[::1]:8080/health"].concat();
        let url_multi = format!(
            "redirect https://safe.example.com -> {}",
            ["postgres://", "admin", ":", "p@ss", "@db.internal:5432/app"].concat()
        );
        let ansi_wrapped_secret =
            format!("\x1b[31m{}\x1b[0m", ["github", "_pat_ansi9999"].concat());
        let ansi_split_secret = ["github", "\x1b[0m_pat_split1234"].concat();
        let c1_split_secret = ["github", "\u{009d}0;\u{009c}_pat_c1split"].concat();
        let ansi_sensitive_key = "\x1b[31mapi_key\x1b[0m";
        let secret_map_key = ["https://", "u", ":", "pw", "@db.local/x"].concat();

        let mut fields = Map::new();
        fields.insert("pat".into(), Value::String(pat));
        fields.insert("aws".into(), Value::String(aws));
        fields.insert("aws_min_bound".into(), Value::String(aws_min_bound));
        fields.insert("aws_embedded".into(), Value::String(aws_embedded));
        fields.insert("jwt".into(), Value::String(jwt.clone()));
        fields.insert("jwt_embedded".into(), Value::String(jwt_embedded));
        fields.insert("jwt_underscore".into(), Value::String(jwt_delim_underscore));
        fields.insert("jwt_dash".into(), Value::String(jwt_delim_dash));
        fields.insert("jwt_min_bound".into(), Value::String(jwt_min_bound));
        fields.insert("jwt_unsigned".into(), Value::String(jwt_unsigned));
        fields.insert("bearer_lower".into(), Value::String(bearer_lower));
        fields.insert("url_https".into(), Value::String(url_https));
        fields.insert("url_subdelims".into(), Value::String(url_subdelims));
        fields.insert("url_redis".into(), Value::String(url_redis));
        fields.insert("url_ipv6".into(), Value::String(url_ipv6));
        fields.insert("url_multi".into(), Value::String(url_multi));
        fields.insert("ansi_wrapped".into(), Value::String(ansi_wrapped_secret));
        fields.insert("ansi_split".into(), Value::String(ansi_split_secret));
        fields.insert("c1_split".into(), Value::String(c1_split_secret));
        fields.insert(ansi_sensitive_key.into(), Value::String("plain".into()));
        fields.insert(secret_map_key, Value::String("ok".into()));

        // Benign values and below-threshold boundaries that MUST NOT be falsely redacted.
        fields.insert("country".into(), Value::String("SLOVAKIA".into()));
        fields.insert("akia_doc".into(), Value::String("check AKIA prefix".into()));
        fields.insert("akia_short".into(), Value::String("AKIA0123456789A".into()));
        fields.insert(
            "akia_camel".into(),
            Value::String("AKIAValidationError".into()),
        );
        fields.insert("eyj_word".into(), Value::String("hello eyJ world".into()));
        fields.insert("eyj_one_dot".into(), Value::String("eyJfoo.bar".into()));
        fields.insert("eyj_short_hdr".into(), Value::String("eyJab.abcd.s".into()));
        fields.insert("eyj_short_pay".into(), Value::String("eyJabc.abc.s".into()));
        fields.insert(
            "mailto".into(),
            Value::String("mailto:alice@example.com".into()),
        );
        fields.insert(
            "plain_url".into(),
            Value::String("https://example.com:8443/path?email=alice@example.com".into()),
        );
        fields.insert(
            "header_pair".into(),
            Value::String("Origin=http://127.0.0.1:3000;From=dev@example.com".into()),
        );
        fields.insert(
            "path_colon_at".into(),
            Value::String("https://example.com/a:b@c".into()),
        );
        fields.insert(
            "ssh_user_only".into(),
            Value::String("ssh://git@example.com/org/repo.git".into()),
        );

        let redacted = redact_fields(fields);

        for field_name in [
            "pat",
            "aws",
            "aws_min_bound",
            "aws_embedded",
            "jwt",
            "jwt_embedded",
            "jwt_underscore",
            "jwt_dash",
            "jwt_min_bound",
            "jwt_unsigned",
            "bearer_lower",
            "url_https",
            "url_subdelims",
            "url_redis",
            "url_ipv6",
            "url_multi",
            "ansi_wrapped",
            "ansi_split",
            "c1_split",
            "api_key",
            REDACTED,
        ] {
            assert_eq!(
                redacted.get(field_name).and_then(Value::as_str),
                Some(REDACTED),
                "expected field {field_name} to be redacted"
            );
        }

        for (benign_key, expected) in [
            ("country", "SLOVAKIA"),
            ("akia_doc", "check AKIA prefix"),
            ("akia_short", "AKIA0123456789A"),
            ("akia_camel", "AKIAValidationError"),
            ("eyj_word", "hello eyJ world"),
            ("eyj_one_dot", "eyJfoo.bar"),
            ("eyj_short_hdr", "eyJab.abcd.s"),
            ("eyj_short_pay", "eyJabc.abc.s"),
            ("mailto", "mailto:alice@example.com"),
            (
                "plain_url",
                "https://example.com:8443/path?email=alice@example.com",
            ),
            (
                "header_pair",
                "Origin=http://127.0.0.1:3000;From=dev@example.com",
            ),
            ("path_colon_at", "https://example.com/a:b@c"),
            ("ssh_user_only", "ssh://git@example.com/org/repo.git"),
        ] {
            assert_eq!(
                redacted.get(benign_key).and_then(Value::as_str),
                Some(expected),
                "expected {benign_key} to remain unredacted"
            );
        }

        // Metadata fields (target/event/session_id/request_id) also redact embedded secrets.
        let line = format_record_line(
            UNIX_EPOCH,
            LogLevel::Info,
            "mux",
            "mux::auth",
            "auth.check",
            LogContext {
                session_id: Some(&jwt),
                request_id: Some("req_ok"),
            },
            Map::new(),
        )?;
        let parsed: Value = serde_json::from_str(line.trim())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        assert_eq!(parsed["session_id"], REDACTED);
        assert_eq!(parsed["request_id"], "req_ok");
        Ok(())
    }

    #[test]
    fn open_log_file_fails_closed_on_group_or_world_writable_files() -> io::Result<()> {
        let dir = temp_test_dir("writable-log-file")?;
        let log_dir = dir.join("logs");
        fs::DirBuilder::new().mode(0o700).create(&log_dir)?;
        let log_file = log_dir.join("mux.jsonl");
        fs::write(&log_file, "")?;

        let logger = OwoLogger::new(LoggerConfig {
            service: "mux".into(),
            level: LogLevel::Info,
            log_dir: Some(log_dir.clone()),
            max_file_bytes: 4096,
            max_rotated_files: 2,
            env_override: None,
        })?;

        for bad_mode in [0o666_u32, 0o660_u32] {
            fs::set_permissions(&log_file, fs::Permissions::from_mode(bad_mode))?;
            let err = match logger.log(LogLevel::Info, "mux", "test.writable", Map::new()) {
                Ok(()) => {
                    return Err(io::Error::other(format!(
                        "expected PermissionDenied for {bad_mode:04o} log file"
                    )));
                }
                Err(e) => e,
            };
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            let msg = err.to_string();
            assert!(
                msg.contains(&log_file.display().to_string()),
                "missing path in: {msg}"
            );
            assert!(
                msg.contains(&format!("{bad_mode:04o}")),
                "missing octal mode in: {msg}"
            );
            assert!(
                msg.contains("chmod 0600"),
                "missing chmod guidance in: {msg}"
            );
            assert_eq!(
                fs::symlink_metadata(&log_file)?.permissions().mode() & 0o777,
                bad_mode,
                "log file mode must remain untouched on fail-closed"
            );
        }

        // Safe auto-heal regression: read-excessive 0644 log file still tightens to 0600.
        fs::set_permissions(&log_file, fs::Permissions::from_mode(0o644))?;
        logger.log(LogLevel::Info, "mux", "test.safe_heal", Map::new())?;
        assert_eq!(
            fs::symlink_metadata(&log_file)?.permissions().mode() & 0o777,
            0o600
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn default_log_dir_resolves_inside_owo_home_and_never_library_logs() {
        let with_owo_home = default_log_dir_with(
            Some(Path::new("/tmp/custom-owo")),
            Some(Path::new("/tmp/fake-home")),
        );
        assert_eq!(
            with_owo_home,
            Some(PathBuf::from("/tmp/custom-owo/global/logs"))
        );

        let fallback_home = default_log_dir_with(None, Some(Path::new("/tmp/fake-home")));
        assert_eq!(
            fallback_home,
            Some(PathBuf::from("/tmp/fake-home/.owo/global/logs"))
        );

        let empty_owo_home =
            default_log_dir_with(Some(Path::new("")), Some(Path::new("/tmp/fake-home")));
        assert_eq!(
            empty_owo_home,
            Some(PathBuf::from("/tmp/fake-home/.owo/global/logs"))
        );

        assert_eq!(default_log_dir_with(None, None), None);

        if let Some(resolved) = default_log_dir() {
            let text = resolved.display().to_string();
            assert!(
                text.ends_with("/global/logs"),
                "default_log_dir must end with /global/logs, got {text}"
            );
            assert!(
                !text.contains("Library/Logs/OwO"),
                "default_log_dir must never resolve to Library/Logs/OwO, got {text}"
            );
        }
    }

    #[test]
    fn canonical_redact_text_and_contains_raw_secret_cover_all_families() {
        let pem = [
            "before\n-----BEGIN ",
            "RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAtest\n-----END ",
            "RSA PRIVATE KEY-----\nafter",
        ]
        .concat();
        assert!(contains_raw_secret(&pem));
        let pem_redacted = redact_text(&pem);
        assert_eq!(pem_redacted, format!("before\n{REDACTED}\nafter"));
        assert!(!contains_raw_secret(&pem_redacted));

        let unclosed_pem = ["prefix -----BEGIN ", "PRIVATE KEY-----\nMIIEsecret"].concat();
        assert_eq!(redact_text(&unclosed_pem), format!("prefix {REDACTED}"));
        assert!(!contains_raw_secret(&redact_text(&unclosed_pem)));

        let cases: Vec<(String, &str)> = vec![
            (["sk-ant-", "api03-secret123456"].concat(), "sk-ant-"),
            (["sk-proj-", "projectSecret987654"].concat(), "sk-proj-"),
            (["sk-", "live1234567890abcdef"].concat(), "sk-"),
            (["github", "_pat_11ABCDEF0123456789_secret"].concat(), "github_pat_"),
            (["ghp", "_12345678901234567890abcd"].concat(), "ghp_"),
            (["gho", "_12345678901234567890abcd"].concat(), "gho_"),
            (["xoxb-", "1234-5678-secret"].concat(), "xoxb-"),
            (["xoxa-", "1234-5678-secret"].concat(), "xoxa-"),
            (["xoxp-", "1234-5678-secret"].concat(), "xoxp-"),
            (["xoxr-", "1234-5678-secret"].concat(), "xoxr-"),
            (["xoxs-", "1234-5678-secret"].concat(), "xoxs-"),
            (["tskey-", "auth-k1234567890abcdef"].concat(), "tskey-"),
            (["AIza", "SyAbCdEfGhIjKlMnOpQrStUvWx"].concat(), "AIza"),
            (["AKIA", "IOSFODNN7EXAMPLE"].concat(), "AKIA"),
            (
                [
                    "eyJ",
                    "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.",
                    "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
                    "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                ]
                .concat(),
                "jwt",
            ),
            (["Bearer", " super-secret-token-42"].concat(), "bearer"),
            (["https://", "alice", ":", "s3cr3t", "@api.example.com/v1"].concat(), "url"),
        ];

        for (secret, label) in cases {
            assert!(
                contains_raw_secret(&secret),
                "contains_raw_secret missed {label}"
            );
            let wrapped = format!("prefix {secret} suffix");
            let redacted = redact_text(&wrapped);
            assert!(
                !contains_raw_secret(&redacted),
                "redact_text left raw secret for {label}: {redacted}"
            );
            assert!(
                redacted.starts_with("prefix ") && redacted.ends_with(" suffix"),
                "redact_text must preserve surrounding prose for {label}: {redacted}"
            );
            assert!(
                redacted.contains(REDACTED),
                "redact_text must emit {REDACTED} for {label}: {redacted}"
            );
        }

        // Attached KEY=secret preserves key name while scrubbing secret value.
        let env_line = format!("OPENAI_API_KEY={} ok", ["sk-", "live1234567890abcdef"].concat());
        assert_eq!(redact_text(&env_line), format!("OPENAI_API_KEY={REDACTED} ok"));

        // Quoted/attached `Bearer <val>` preserves surrounding prose while scrubbing value.
        let quoted_bearer = format!("─── auth='Bearer {}' done", ["opaque", "-val-99"].concat());
        let quoted_redacted = redact_text(&quoted_bearer);
        assert!(quoted_redacted.contains("───"));
        assert!(quoted_redacted.contains("Bearer [REDACTED]"));
        assert!(quoted_redacted.ends_with(" done"));
        assert!(!contains_raw_secret(&quoted_redacted));

        // URL userinfo redaction preserves scheme + host while scrubbing user:pass.
        let url_line = format!(
            "db={}",
            ["postgres://", "admin", ":", "p@ss", "@db.internal:5432/app"].concat()
        );
        let url_redacted = redact_text(&url_line);
        assert_eq!(url_redacted, format!("db=postgres://{REDACTED}@db.internal:5432/app"));
        assert!(!contains_raw_secret(&url_redacted));

        // ANSI-split secret is caught by both contains_raw_secret and redact_text.
        let ansi_split = ["\x1b[31mghp", "\x1b[0m_secretToken999999"].concat();
        assert!(contains_raw_secret(&ansi_split));
        assert_eq!(redact_text(&ansi_split), REDACTED);

        // Benign strings MUST NOT trigger false positives.
        for benign in [
            "hello world",
            "disk-usage-report-1234567890",
            "task-1234567890abcdef",
            "sk-short",
            "AIzaShort",
            "SLOVAKIA",
            "ssh://git@example.com/org/repo.git",
            "https://example.com:8443/path?email=alice@example.com",
            "Bearer [REDACTED]",
        ] {
            assert!(
                !contains_raw_secret(benign),
                "false positive on benign text: {benign}"
            );
            assert_eq!(redact_text(benign), benign);
        }
    }
}
