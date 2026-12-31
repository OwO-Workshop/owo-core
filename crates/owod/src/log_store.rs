//! Isolated `owo-log.db` unified logging bus: non-blocking `notify` `log.emit` with edge
//! ANSI/secret scrubbing, zero-idle-CPU single-writer `50ms`/500-row batched WAL persistence,
//! FTS5 `log.query` with `<= 5s` bounded read snapshots (excluding `LogKind::Rpc` `payload_json`),
//! drop-oldest `log.subscribe` emitting `log.lagged`, and `64 MiB` storage cap enforcement with
//! `48 MiB` hysteresis (`auto_vacuum=INCREMENTAL`, cooldown-gated FTS5 `optimize`,
//! `incremental_vacuum`, `wal_checkpoint(TRUNCATE)`).

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_ctl::{
    redact_fields, strip_ansi, Clock, ErrorCode, EventLaggedParams, LogLevel, UptimeClock, REDACTED,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db_migrations::{
    now_unix_ms, open_hardened_connection, open_readonly_connection, update_db_versions_json,
    wal_checkpoint_truncate, wal_path, DbError, DbOpenOptions,
};

/// Default hard disk cap for `~/.owo/global/db/owo-log.db` (`64 MiB`, `CHARTER.md` §10.6).
pub const DEFAULT_LOG_DB_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Default batched writer flush interval in milliseconds (`50ms`).
pub const DEFAULT_BATCH_FLUSH_INTERVAL_MS: u64 = 50;

/// Default batched writer row flush threshold (`500` rows).
pub const DEFAULT_BATCH_MAX_ROWS: usize = 500;

/// Hard ceiling on `owo-log.db` read snapshot duration (`<= 5s`).
pub const DEFAULT_MAX_READ_SNAPSHOT_MS: u64 = 5_000;

/// Default per-subscriber drop-oldest ring buffer capacity.
pub const DEFAULT_SUBSCRIBER_RING_CAPACITY: usize = 256;

/// Default bounded pending write queue capacity between `log.emit` and the SQLite writer thread.
pub const DEFAULT_PENDING_QUEUE_CAPACITY: usize = 4_096;

/// Maximum rows returned by a single `log.query` call.
pub const MAX_LOG_QUERY_LIMIT: usize = 1_000;

/// Current `PRAGMA user_version` for `owo-log.db`.
pub const OWO_LOG_DB_SCHEMA_VERSION: u32 = 1;

/// SQLite VM instruction interval between `progress_handler` read-snapshot deadline checks.
const READ_SNAPSHOT_PROGRESS_STEP: i32 = 100;

/// Maximum compaction passes per flush cycle when enforcing `max_db_bytes`.
const MAX_COMPACTION_PASSES: usize = 16;

/// Minimum monotonic interval (`60s`) between consecutive `logs_fts('optimize')` passes during
/// storage-cap compaction unless [`FTS_OPTIMIZE_PRUNED_ROWS`] rows have been pruned.
const FTS_OPTIMIZE_COOLDOWN_MS: u64 = 60_000;

/// Cumulative pruned-row threshold (`10_000`) allowing an early `logs_fts('optimize')` run before
/// [`FTS_OPTIMIZE_COOLDOWN_MS`] elapses.
const FTS_OPTIMIZE_PRUNED_ROWS: u64 = 10_000;

/// Hysteresis low-water mark (`floor(3/4 * max_db_bytes)`, `48 MiB` at default `64 MiB` cap).
const fn low_water_bytes(max_db_bytes: u64) -> u64 {
    (max_db_bytes / 4) * 3
}

const LOG_DB_SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS logs (
    seq INTEGER PRIMARY KEY NOT NULL,
    ts_ms INTEGER NOT NULL,
    ts_mono_ns INTEGER NOT NULL DEFAULT 0,
    level TEXT NOT NULL,
    service TEXT NOT NULL,
    session_id TEXT,
    op_id TEXT,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    payload_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_logs_ts_ms ON logs(ts_ms);
CREATE INDEX IF NOT EXISTS idx_logs_service_kind ON logs(service, kind, seq);
CREATE INDEX IF NOT EXISTS idx_logs_session ON logs(session_id, seq);

CREATE TABLE IF NOT EXISTS owo_log_purges (
    name TEXT PRIMARY KEY NOT NULL
);
"#;

/// FTS5 external-content view, virtual table, and sync triggers.
///
/// Projecting `CASE WHEN kind = 'rpc' THEN '' ELSE payload_json END` through `logs_fts_src` keeps
/// `logs_fts('rebuild')` and `logs_fts('integrity-check', 1)` strictly consistent with the
/// triggers while omitting high-volume `LogKind::Rpc` JSON blobs from the inverted index (#461).
const LOG_FTS_SCHEMA_SQL: &str = r#"
CREATE VIEW IF NOT EXISTS logs_fts_src AS
    SELECT
        seq,
        service,
        COALESCE(session_id, '') AS session_id,
        kind,
        message,
        CASE WHEN kind = 'rpc' THEN '' ELSE payload_json END AS payload_json
    FROM logs;

CREATE VIRTUAL TABLE IF NOT EXISTS logs_fts USING fts5(
    service,
    session_id,
    kind,
    message,
    payload_json,
    content='logs_fts_src',
    content_rowid='seq',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS logs_ai AFTER INSERT ON logs BEGIN
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (
        new.seq,
        new.service,
        COALESCE(new.session_id, ''),
        new.kind,
        new.message,
        CASE WHEN new.kind = 'rpc' THEN '' ELSE new.payload_json END
    );
END;

CREATE TRIGGER IF NOT EXISTS logs_ad AFTER DELETE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES (
        'delete',
        old.seq,
        old.service,
        COALESCE(old.session_id, ''),
        old.kind,
        old.message,
        CASE WHEN old.kind = 'rpc' THEN '' ELSE old.payload_json END
    );
END;

CREATE TRIGGER IF NOT EXISTS logs_au AFTER UPDATE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES (
        'delete',
        old.seq,
        old.service,
        COALESCE(old.session_id, ''),
        old.kind,
        old.message,
        CASE WHEN old.kind = 'rpc' THEN '' ELSE old.payload_json END
    );
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (
        new.seq,
        new.service,
        COALESCE(new.session_id, ''),
        new.kind,
        new.message,
        CASE WHEN new.kind = 'rpc' THEN '' ELSE new.payload_json END
    );
END;
"#;

/// Unified fail-closed error type for [`LogStore`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LogStoreError {
    /// Underlying database hardening/open/downgrade error.
    Db(DbError),
    /// Invalid log record or query parameter.
    InvalidParams(String),
    /// Read snapshot exceeded the bounded `<= 5s` limit and was interrupted.
    ReadSnapshotTimeout { elapsed_ms: u64, limit_ms: u64 },
    /// Background batched writer thread encountered a persistence error.
    WriteFailed(String),
    /// Background batched writer thread has stopped.
    WriterStopped,
    /// Underlying SQLite error.
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    /// JSON encoding/decoding error.
    Json {
        context: String,
        source: serde_json::Error,
    },
    /// Internal synchronization lock poisoned.
    LockPoisoned,
}

impl LogStoreError {
    /// Maps this error to its canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::Db(err) => err.error_code(),
            Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::ReadSnapshotTimeout { .. } => ErrorCode::Timeout,
            Self::WriterStopped => ErrorCode::Unavailable,
            Self::WriteFailed(_) | Self::Sqlite { .. } | Self::Json { .. } | Self::LockPoisoned => {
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
}

impl From<DbError> for LogStoreError {
    fn from(value: DbError) -> Self {
        Self::Db(value)
    }
}

impl fmt::Display for LogStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "{err}"),
            Self::InvalidParams(msg) => write!(f, "INVALID_PARAMS: {msg}"),
            Self::ReadSnapshotTimeout {
                elapsed_ms,
                limit_ms,
            } => write!(
                f,
                "TIMEOUT: owo-log.db read snapshot exceeded {limit_ms}ms cap (elapsed {elapsed_ms}ms)"
            ),
            Self::WriteFailed(msg) => write!(f, "INTERNAL_ERROR (log writer): {msg}"),
            Self::WriterStopped => write!(f, "UNAVAILABLE: owo-log.db writer thread stopped"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
            Self::LockPoisoned => write!(f, "internal log store lock poisoned"),
        }
    }
}

impl std::error::Error for LogStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Canonical structured event kinds for `owo-log` (`v2-master.md` §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    PtyIn,
    PtyOut,
    State,
    Rpc,
    Event,
    Error,
}

impl LogKind {
    /// Canonical snake_case database representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PtyIn => "pty_in",
            Self::PtyOut => "pty_out",
            Self::State => "state",
            Self::Rpc => "rpc",
            Self::Event => "event",
            Self::Error => "error",
        }
    }

    fn from_db_str(raw: &str) -> Self {
        match raw {
            "pty_in" => Self::PtyIn,
            "pty_out" => Self::PtyOut,
            "state" => Self::State,
            "rpc" => Self::Rpc,
            "error" => Self::Error,
            _ => Self::Event,
        }
    }
}

/// Input payload accepted by non-blocking `notify` [`LogStore::emit`].
#[derive(Debug, Clone, Deserialize)]
pub struct LogEmitInput {
    #[serde(default)]
    pub ts_ms: Option<u64>,
    #[serde(default)]
    pub ts_mono_ns: Option<u64>,
    #[serde(default)]
    pub level: LogLevel,
    pub service: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub op_id: Option<String>,
    pub kind: LogKind,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub payload: Value,
}

/// Persisted and streamed structured log record (always ANSI-stripped and secret-scrubbed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub ts_mono_ns: u64,
    pub level: LogLevel,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    pub kind: LogKind,
    pub message: String,
    pub payload: Value,
}

/// Query filter for FTS5-backed [`LogStore::query`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogQueryFilter {
    pub fts_query: Option<String>,
    pub service: Option<String>,
    pub session_id: Option<String>,
    pub op_id: Option<String>,
    pub kind: Option<LogKind>,
    pub min_level: Option<LogLevel>,
    pub since_ts_ms: Option<u64>,
    pub until_ts_ms: Option<u64>,
    pub since_seq: Option<u64>,
    pub limit: usize,
    pub descending: bool,
}

impl Default for LogQueryFilter {
    fn default() -> Self {
        Self {
            fts_query: None,
            service: None,
            session_id: None,
            op_id: None,
            kind: None,
            min_level: None,
            since_ts_ms: None,
            until_ts_ms: None,
            since_seq: None,
            limit: 100,
            descending: false,
        }
    }
}

/// Filter and ring configuration for drop-oldest [`LogStore::subscribe`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogSubscribeFilter {
    pub service: Option<String>,
    /// Self-log suppression: excludes any records emitted by this service (`CHARTER.md` §6).
    pub exclude_service: Option<String>,
    pub session_id: Option<String>,
    pub op_id: Option<String>,
    pub kind: Option<LogKind>,
    pub min_level: Option<LogLevel>,
    pub ring_capacity: usize,
}

impl Default for LogSubscribeFilter {
    fn default() -> Self {
        Self {
            service: None,
            exclude_service: None,
            session_id: None,
            op_id: None,
            kind: None,
            min_level: None,
            ring_capacity: DEFAULT_SUBSCRIBER_RING_CAPACITY,
        }
    }
}

impl LogSubscribeFilter {
    fn matches(&self, rec: &LogRecord) -> bool {
        if self.exclude_service.as_deref() == Some(rec.service.as_str()) {
            return false;
        }
        if let Some(ref svc) = self.service {
            if rec.service != *svc {
                return false;
            }
        }
        if let Some(ref sid) = self.session_id {
            if rec.session_id.as_deref() != Some(sid.as_str()) {
                return false;
            }
        }
        if let Some(ref oid) = self.op_id {
            if rec.op_id.as_deref() != Some(oid.as_str()) {
                return false;
            }
        }
        if let Some(kind) = self.kind {
            if rec.kind != kind {
                return false;
            }
        }
        if let Some(min_level) = self.min_level {
            if !min_level.allows(rec.level) {
                return false;
            }
        }
        true
    }
}

/// Synthetic `log.lagged` notification emitted when a slow subscriber's ring drops oldest records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLaggedNotification {
    pub dropped: u64,
    pub first_missed_seq: u64,
    pub last_missed_seq: u64,
    pub next_seq: u64,
}

impl LogLaggedNotification {
    /// Converts this lag notification into an `owo-ctl` v2 wire [`EventLaggedParams`].
    #[must_use]
    pub const fn to_wire_event_lagged(&self) -> EventLaggedParams {
        EventLaggedParams {
            dropped_count: self.dropped,
            next_seq: self.next_seq,
            hub_epoch: None,
            seq: None,
        }
    }
}

/// Item yielded by [`LogSubscription`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSubscriptionItem {
    /// Subscriber fell behind; oldest records were evicted before newer records.
    Lagged(LogLaggedNotification),
    /// Scrubbed live log record.
    Record(LogRecord),
}

struct SubscriberRing {
    buffer: VecDeque<LogRecord>,
    capacity: usize,
    lagged_dropped: u64,
    lagged_first_seq: Option<u64>,
    lagged_last_seq: u64,
}

struct SubscriberInner {
    id: u64,
    filter: LogSubscribeFilter,
    ring: Mutex<SubscriberRing>,
    ready: Condvar,
    closed: AtomicBool,
}

impl SubscriberInner {
    fn push(&self, record: LogRecord) {
        if !self.filter.matches(&record) {
            return;
        }
        let Ok(mut guard) = self.ring.lock() else {
            return;
        };
        if guard.buffer.len() >= guard.capacity {
            if let Some(evicted) = guard.buffer.pop_front() {
                guard.lagged_dropped = guard.lagged_dropped.saturating_add(1);
                if guard.lagged_first_seq.is_none() {
                    guard.lagged_first_seq = Some(evicted.seq);
                }
                guard.lagged_last_seq = evicted.seq;
            }
        }
        guard.buffer.push_back(record);
        self.ready.notify_one();
    }

    fn pop_locked(guard: &mut SubscriberRing) -> Option<LogSubscriptionItem> {
        if guard.lagged_dropped > 0 {
            let dropped = guard.lagged_dropped;
            let first_missed_seq = guard.lagged_first_seq.unwrap_or(0);
            let last_missed_seq = guard.lagged_last_seq;
            let next_seq = guard
                .buffer
                .front()
                .map_or(last_missed_seq.saturating_add(1), |r| r.seq);
            guard.lagged_dropped = 0;
            guard.lagged_first_seq = None;
            guard.lagged_last_seq = 0;
            return Some(LogSubscriptionItem::Lagged(LogLaggedNotification {
                dropped,
                first_missed_seq,
                last_missed_seq,
                next_seq,
            }));
        }
        guard.buffer.pop_front().map(LogSubscriptionItem::Record)
    }
}

/// Live drop-oldest subscription handle returned by [`LogStore::subscribe`].
pub struct LogSubscription {
    inner: Arc<SubscriberInner>,
    subscribers: Arc<Mutex<Vec<Arc<SubscriberInner>>>>,
}

impl LogSubscription {
    /// Non-blocking pop from the subscriber ring (emits `Lagged` ahead of retained records).
    #[must_use]
    pub fn try_recv(&self) -> Option<LogSubscriptionItem> {
        let mut guard = self.inner.ring.lock().ok()?;
        SubscriberInner::pop_locked(&mut guard)
    }

    /// Blocks up to `timeout` waiting for a lag notification or matching log record,
    /// looping cleanly across spurious `Condvar` wakeups.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LogSubscriptionItem> {
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.inner.ring.lock().ok()?;
        loop {
            if let Some(item) = SubscriberInner::pop_locked(&mut guard) {
                return Some(item);
            }
            if self.inner.closed.load(Ordering::Acquire) {
                return None;
            }
            let remaining = match deadline {
                Some(dl) => dl.saturating_duration_since(Instant::now()),
                None => timeout,
            };
            if remaining.is_zero() {
                return None;
            }
            let (next_guard, wait_res) = self.inner.ready.wait_timeout(guard, remaining).ok()?;
            guard = next_guard;
            if wait_res.timed_out() {
                return SubscriberInner::pop_locked(&mut guard);
            }
        }
    }
}

impl Drop for LogSubscription {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::Release);
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.retain(|s| s.id != self.inner.id);
        }
    }
}

/// Configuration for [`LogStore`].
#[derive(Debug, Clone)]
pub struct LogStoreConfig {
    pub db_path: PathBuf,
    pub flush_interval: Duration,
    pub batch_max_rows: usize,
    pub max_db_bytes: u64,
    /// Bounded read snapshot ceiling; clamped to `<= 5_000 ms` (`DEFAULT_MAX_READ_SNAPSHOT_MS`).
    pub max_read_snapshot_ms: u64,
    pub pending_queue_capacity: usize,
}

impl LogStoreConfig {
    /// Creates a hardened default config for `db_path` (`50ms` / `500` rows, `64 MiB` cap, `5s` read cap).
    #[must_use]
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            flush_interval: Duration::from_millis(DEFAULT_BATCH_FLUSH_INTERVAL_MS),
            batch_max_rows: DEFAULT_BATCH_MAX_ROWS,
            max_db_bytes: DEFAULT_LOG_DB_MAX_BYTES,
            max_read_snapshot_ms: DEFAULT_MAX_READ_SNAPSHOT_MS,
            pending_queue_capacity: DEFAULT_PENDING_QUEUE_CAPACITY,
        }
    }
}

/// Runtime telemetry counters for [`LogStore`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStoreStats {
    pub flushed_batches: u64,
    pub flushed_rows: u64,
    pub failed_batches: u64,
    pub dropped_pending_rows: u64,
    pub pruned_rows: u64,
    pub fts_optimize_runs: u64,
    pub incremental_vacuum_runs: u64,
    pub wal_truncate_runs: u64,
    pub checkpoint_busy_skips: u64,
    pub last_db_bytes: u64,
    /// `true` when the batched writer thread has exited or marked itself dead.
    #[serde(default)]
    pub writer_dead: bool,
    /// Last writer error observed by the batched writer, if any.
    #[serde(default)]
    pub last_write_error: Option<String>,
}

struct PendingQueue {
    entries: VecDeque<LogRecord>,
    next_seq: u64,
    shutdown: bool,
    flush_requested: u64,
    flush_completed: u64,
    writer_dead: bool,
    last_write_error: Option<String>,
}

struct SharedLogState {
    queue: Mutex<PendingQueue>,
    queue_cv: Condvar,
    subscribers: Arc<Mutex<Vec<Arc<SubscriberInner>>>>,
    stats: Mutex<LogStoreStats>,
    next_sub_id: AtomicU64,
    clock: Arc<dyn Clock + Send + Sync>,
    batch_max_rows: usize,
    pending_queue_capacity: usize,
    max_read_snapshot_ms: u64,
}

/// Isolated `owo-log.db` unified logging engine with zero-idle-CPU batched single-writer thread,
/// FTS5 search, drop-oldest subscriptions, and `64 MiB` disk cap enforcement.
pub struct LogStore {
    db_path: PathBuf,
    shared: Arc<SharedLogState>,
    writer: Mutex<Option<JoinHandle<()>>>,
    _writer_lock: owo_sqlite::DbLock,
}

impl LogStore {
    /// Opens `owo-log.db` using the production `CLOCK_UPTIME_RAW` [`UptimeClock`].
    pub fn open(config: LogStoreConfig) -> Result<Self, LogStoreError> {
        Self::open_with_clock(config, Arc::new(UptimeClock::new()))
    }

    /// Opens `owo-log.db` with an explicit [`Clock`] seam for deterministic read-snapshot testing.
    pub fn open_with_clock(
        config: LogStoreConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, LogStoreError> {
        let writer_lock = owo_sqlite::DbLock::acquire(&config.db_path)?;
        let mut conn = open_hardened_connection(&config.db_path, DbOpenOptions::owo_log())?;
        initialize_log_schema(&mut conn, &config.db_path)?;

        let max_existing_seq: i64 = conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM logs", [], |r| r.get(0))
            .map_err(|err| LogStoreError::sqlite("query max log seq", err))?;
        let start_seq = u64::try_from(max_existing_seq)
            .unwrap_or(0)
            .saturating_add(1);

        let batch_max_rows = config.batch_max_rows.max(1);
        let pending_queue_capacity = config.pending_queue_capacity.max(batch_max_rows);
        let max_read_snapshot_ms = config
            .max_read_snapshot_ms
            .clamp(1, DEFAULT_MAX_READ_SNAPSHOT_MS);
        let flush_interval = if config.flush_interval.is_zero() {
            Duration::from_millis(1)
        } else {
            config.flush_interval
        };
        let max_db_bytes = config.max_db_bytes.max(64 * 1024);

        let shared = Arc::new(SharedLogState {
            queue: Mutex::new(PendingQueue {
                entries: VecDeque::with_capacity(batch_max_rows.min(1_024)),
                next_seq: start_seq,
                shutdown: false,
                flush_requested: 0,
                flush_completed: 0,
                writer_dead: false,
                last_write_error: None,
            }),
            queue_cv: Condvar::new(),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            stats: Mutex::new(LogStoreStats {
                last_db_bytes: measure_db_footprint(&config.db_path),
                ..LogStoreStats::default()
            }),
            next_sub_id: AtomicU64::new(1),
            clock,
            batch_max_rows,
            pending_queue_capacity,
            max_read_snapshot_ms,
        });

        let writer_shared = Arc::clone(&shared);
        let writer_db_path = config.db_path.clone();
        let handle = thread::Builder::new()
            .name("owod-log-writer".to_owned())
            .spawn(move || {
                if let Err(err) = owo_ctl::set_current_thread_qos(owo_ctl::ThreadQos::Utility) {
                    eprintln!("owod: failed to set Utility QoS on owod-log-writer: {err}");
                }
                run_writer_loop(
                    conn,
                    &writer_db_path,
                    &writer_shared,
                    flush_interval,
                    max_db_bytes,
                );
            })
            .map_err(|err| LogStoreError::Db(DbError::io("spawn owo-log writer thread", err)))?;

        Ok(Self {
            db_path: config.db_path,
            shared,
            writer: Mutex::new(Some(handle)),
            _writer_lock: writer_lock,
        })
    }

    /// Non-blocking `notify` `log.emit`: strips ANSI, scrubs secrets at the edge, assigns monotonic
    /// `seq` under the queue lock, fans out to drop-oldest subscribers, and enqueues for the
    /// `50ms`/500-row batched writer.
    pub fn emit(&self, input: LogEmitInput) -> Result<u64, LogStoreError> {
        self.emit_inner(input, false)
    }

    /// Non-blocking internal journal append (for HFT wire replay `LogKind::Rpc` and periodic
    /// `StateTable` checkpoints): persists identically via the bounded MPSC queue and fans out
    /// only to live subscribers that explicitly filtered for `input.kind` so default `log.subscribe`
    /// streams are never flooded by internal control-plane traffic.
    pub fn emit_journal(&self, input: LogEmitInput) -> Result<u64, LogStoreError> {
        self.emit_inner(input, true)
    }

    fn emit_inner(
        &self,
        input: LogEmitInput,
        require_explicit_kind_sub: bool,
    ) -> Result<u64, LogStoreError> {
        // Keystrokes carry passwords typed at no-echo prompts, so no producer may log them in
        // the message or the payload (#314).
        if input.kind == LogKind::PtyIn {
            return Err(LogStoreError::InvalidParams(
                "log.emit kind pty_in is refused; PTY input is never logged".into(),
            ));
        }
        let service = scrub_text(&input.service).trim().to_owned();
        if service.is_empty() || service.len() > 64 {
            return Err(LogStoreError::InvalidParams(
                "log.emit service length must be 1..=64".into(),
            ));
        }

        let ts_ms = input.ts_ms.unwrap_or_else(now_unix_ms);
        let ts_mono_ns = input
            .ts_mono_ns
            .unwrap_or_else(|| self.shared.clock.now_ms().saturating_mul(1_000_000));

        let mut record = LogRecord {
            seq: 0,
            ts_ms,
            ts_mono_ns,
            level: input.level,
            service,
            session_id: input.session_id.map(|s| scrub_text(&s)),
            op_id: input.op_id.map(|s| scrub_text(&s)),
            kind: input.kind,
            message: scrub_text(&input.message),
            payload: scrub_value(input.payload),
        };

        // Assign monotonic `seq`, enqueue, and fan out strictly in `seq` order after shutdown gate.
        let mut dropped_one = false;
        let seq = {
            let mut guard = self
                .shared
                .queue
                .lock()
                .map_err(|_| LogStoreError::LockPoisoned)?;
            if guard.shutdown || guard.writer_dead {
                return Err(LogStoreError::WriterStopped);
            }
            let seq = guard.next_seq;
            guard.next_seq = seq.saturating_add(1);
            record.seq = seq;

            if guard.entries.len() >= self.shared.pending_queue_capacity {
                let _ = guard.entries.pop_front();
                dropped_one = true;
            }
            let was_empty = guard.entries.is_empty();
            guard.entries.push_back(record.clone());
            // Wake idle writer on 0->1 transition (to arm 50ms flush window) or batch threshold.
            if was_empty || guard.entries.len() >= self.shared.batch_max_rows {
                self.shared.queue_cv.notify_all();
            }

            if let Ok(subs) = self.shared.subscribers.lock() {
                for sub in subs.iter() {
                    if require_explicit_kind_sub && sub.filter.kind != Some(record.kind) {
                        continue;
                    }
                    sub.push(record.clone());
                }
            }
            seq
        };

        if dropped_one {
            if let Ok(mut st) = self.shared.stats.lock() {
                st.dropped_pending_rows = st.dropped_pending_rows.saturating_add(1);
            }
        }

        Ok(seq)
    }

    /// Signals the batched writer thread and waits until all records queued before this call have
    /// been committed and cap-checked in `owo-log.db`.
    pub fn flush(&self) -> Result<(), LogStoreError> {
        let mut guard = self
            .shared
            .queue
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?;
        if guard.writer_dead {
            return Err(LogStoreError::WriterStopped);
        }
        guard.flush_requested = guard.flush_requested.saturating_add(1);
        let target = guard.flush_requested;
        self.shared.queue_cv.notify_all();

        while guard.flush_completed < target && !guard.writer_dead {
            guard = self
                .shared
                .queue_cv
                .wait(guard)
                .map_err(|_| LogStoreError::LockPoisoned)?;
        }
        if let Some(err_msg) = guard.last_write_error.take() {
            return Err(LogStoreError::WriteFailed(err_msg));
        }
        if guard.flush_completed < target && guard.writer_dead {
            return Err(LogStoreError::WriterStopped);
        }
        Ok(())
    }

    /// Registers a drop-oldest live subscriber with optional filter and self-log suppression.
    pub fn subscribe(
        &self,
        mut filter: LogSubscribeFilter,
    ) -> Result<LogSubscription, LogStoreError> {
        let capacity = filter.ring_capacity.max(1);
        filter.ring_capacity = capacity;
        let id = self.shared.next_sub_id.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::new(SubscriberInner {
            id,
            filter,
            ring: Mutex::new(SubscriberRing {
                buffer: VecDeque::with_capacity(capacity.min(1_024)),
                capacity,
                lagged_dropped: 0,
                lagged_first_seq: None,
                lagged_last_seq: 0,
            }),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        let mut subs = self
            .shared
            .subscribers
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?;
        subs.push(Arc::clone(&inner));
        Ok(LogSubscription {
            inner,
            subscribers: Arc::clone(&self.shared.subscribers),
        })
    }

    /// Executes an FTS5/filtered `log.query` inside a short-lived read-only snapshot bounded
    /// strictly to `<= 5s` via SQLite `progress_handler` and monotonic [`Clock`].
    pub fn query(&self, filter: &LogQueryFilter) -> Result<Vec<LogRecord>, LogStoreError> {
        if filter.min_level == Some(LogLevel::Off) {
            return Ok(Vec::new());
        }
        let limit = filter.limit.clamp(1, MAX_LOG_QUERY_LIMIT);
        let limit_ms = self.shared.max_read_snapshot_ms;
        let busy_ms = u32::try_from(limit_ms.min(1_000)).unwrap_or(1_000);
        let mut conn = open_readonly_connection(&self.db_path, busy_ms)?;
        let started_ms = self.shared.clock.now_ms();

        // Arm SQLite progress_handler so queries abort via SQLITE_INTERRUPT at <= 5s.
        let handler_clock = Arc::clone(&self.shared.clock);
        conn.progress_handler(
            READ_SNAPSHOT_PROGRESS_STEP,
            Some(move || handler_clock.now_ms().saturating_sub(started_ms) > limit_ms),
        )
        .map_err(|err| LogStoreError::sqlite("install read snapshot progress_handler", err))?;

        let mut sql = String::from(
            "SELECT l.seq, l.ts_ms, l.ts_mono_ns, l.level, l.service, l.session_id, l.op_id, l.kind, l.message, l.payload_json FROM logs l",
        );
        let mut clauses: Vec<String> = Vec::new();
        let mut bind_params: Vec<SqlValue> = Vec::new();

        if let Some(ref fts_raw) = filter.fts_query {
            let trimmed = fts_raw.trim();
            if !trimmed.is_empty() {
                sql.push_str(" JOIN logs_fts ON logs_fts.rowid = l.seq");
                let formatted = format_fts5_query(trimmed)?;
                clauses.push(format!("logs_fts MATCH ?{}", bind_params.len() + 1));
                bind_params.push(SqlValue::Text(formatted));
            }
        }
        if let Some(ref svc) = filter.service {
            clauses.push(format!("l.service = ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Text(svc.clone()));
        }
        if let Some(ref sid) = filter.session_id {
            clauses.push(format!("l.session_id = ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Text(sid.clone()));
        }
        if let Some(ref oid) = filter.op_id {
            clauses.push(format!("l.op_id = ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Text(oid.clone()));
        }
        if let Some(kind) = filter.kind {
            clauses.push(format!("l.kind = ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Text(kind.as_str().to_owned()));
        }
        if let Some(min_level) = filter.min_level {
            // Push min_level into SQL WHERE before LIMIT so lower-level rows never starve results.
            let allowed_levels = allowed_level_strings(min_level);
            let mut placeholders = Vec::with_capacity(allowed_levels.len());
            for lvl in allowed_levels {
                placeholders.push(format!("?{}", bind_params.len() + 1));
                bind_params.push(SqlValue::Text((*lvl).to_owned()));
            }
            clauses.push(format!("l.level IN ({})", placeholders.join(", ")));
        }
        if let Some(since_ts) = filter.since_ts_ms {
            clauses.push(format!("l.ts_ms >= ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Integer(
                i64::try_from(since_ts).unwrap_or(i64::MAX),
            ));
        }
        if let Some(until_ts) = filter.until_ts_ms {
            clauses.push(format!("l.ts_ms <= ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Integer(
                i64::try_from(until_ts).unwrap_or(i64::MAX),
            ));
        }
        if let Some(since_seq) = filter.since_seq {
            clauses.push(format!("l.seq > ?{}", bind_params.len() + 1));
            bind_params.push(SqlValue::Integer(
                i64::try_from(since_seq).unwrap_or(i64::MAX),
            ));
        }

        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        if filter.descending {
            sql.push_str(" ORDER BY l.seq DESC");
        } else {
            sql.push_str(" ORDER BY l.seq ASC");
        }
        sql.push_str(&format!(" LIMIT ?{}", bind_params.len() + 1));
        bind_params.push(SqlValue::Integer(i64::try_from(limit).unwrap_or(100)));

        let map_sql_err = |context: &str, err: rusqlite::Error| -> LogStoreError {
            if matches!(
                err,
                rusqlite::Error::SqliteFailure(ref f, _)
                    if f.code == rusqlite::ErrorCode::OperationInterrupted
            ) {
                let elapsed_ms = self.shared.clock.now_ms().saturating_sub(started_ms);
                return LogStoreError::ReadSnapshotTimeout {
                    elapsed_ms,
                    limit_ms,
                };
            }
            if let rusqlite::Error::SqliteFailure(_, Some(ref msg)) = err {
                if msg.contains("fts5: syntax error") {
                    return LogStoreError::InvalidParams(format!("invalid FTS5 query: {msg}"));
                }
            }
            LogStoreError::sqlite(context, err)
        };

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| map_sql_err("prepare log.query", err))?;
        let rows = stmt
            .query_map(params_from_iter(bind_params.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                ))
            })
            .map_err(|err| map_sql_err("execute log.query", err))?;

        let mut results = Vec::new();
        for row in rows {
            let (
                seq,
                ts_ms,
                ts_mono_ns,
                level_raw,
                service,
                session_id,
                op_id,
                kind_raw,
                message,
                payload_raw,
            ) = row.map_err(|err| map_sql_err("read log.query row", err))?;

            let elapsed = self.shared.clock.now_ms().saturating_sub(started_ms);
            if elapsed > limit_ms {
                return Err(LogStoreError::ReadSnapshotTimeout {
                    elapsed_ms: elapsed,
                    limit_ms,
                });
            }

            let level = level_raw.parse::<LogLevel>().unwrap_or(LogLevel::Info);
            let payload: Value =
                serde_json::from_str(&payload_raw).map_err(|source| LogStoreError::Json {
                    context: "decode log payload_json".into(),
                    source,
                })?;
            results.push(LogRecord {
                seq: u64::try_from(seq).unwrap_or(0),
                ts_ms: u64::try_from(ts_ms).unwrap_or(0),
                ts_mono_ns: u64::try_from(ts_mono_ns).unwrap_or(0),
                level,
                service,
                session_id,
                op_id,
                kind: LogKind::from_db_str(&kind_raw),
                message,
                payload,
            });
        }

        let total_elapsed = self.shared.clock.now_ms().saturating_sub(started_ms);
        if total_elapsed > limit_ms {
            return Err(LogStoreError::ReadSnapshotTimeout {
                elapsed_ms: total_elapsed,
                limit_ms,
            });
        }

        Ok(results)
    }

    /// Returns a snapshot of writer and compaction telemetry counters.
    ///
    /// Reads stored counters and the writer-queue flags; it does not wait on the writer thread,
    /// so a hung or dead writer cannot stall this check (`PROG-013`).
    pub fn stats(&self) -> Result<LogStoreStats, LogStoreError> {
        let mut stats = self
            .shared
            .stats
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?
            .clone();
        let queue = self
            .shared
            .queue
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?;
        stats.writer_dead = queue.writer_dead;
        stats.last_write_error = queue.last_write_error.clone();
        Ok(stats)
    }

    /// Marks the writer dead and records `message` so hub health can observe a broken log pipeline.
    ///
    /// Used by isolated tests and monitor self-checks; production writer death uses the same flags.
    pub fn inject_writer_fault(&self, message: impl Into<String>) -> Result<(), LogStoreError> {
        let mut queue = self
            .shared
            .queue
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?;
        queue.writer_dead = true;
        queue.last_write_error = Some(message.into());
        if let Ok(mut stats) = self.shared.stats.lock() {
            stats.failed_batches = stats.failed_batches.saturating_add(1);
        }
        self.shared.queue_cv.notify_all();
        Ok(())
    }

    /// Returns total on-disk bytes for `owo-log.db` plus its `-wal` sidecar.
    pub fn db_footprint_bytes(&self) -> Result<u64, LogStoreError> {
        Ok(measure_db_footprint(&self.db_path))
    }

    /// Flushes all pending records and joins the batched writer thread cleanly.
    pub fn shutdown(self) -> Result<(), LogStoreError> {
        self.stop_writer_inner()
    }

    fn stop_writer_inner(&self) -> Result<(), LogStoreError> {
        if let Ok(mut guard) = self.shared.queue.lock() {
            guard.shutdown = true;
            self.shared.queue_cv.notify_all();
        }
        if let Ok(subs) = self.shared.subscribers.lock() {
            for sub in subs.iter() {
                sub.closed.store(true, Ordering::Release);
                sub.ready.notify_all();
            }
        }
        if let Ok(mut handle_slot) = self.writer.lock() {
            if let Some(handle) = handle_slot.take() {
                if handle.join().is_err() {
                    return Err(LogStoreError::WriteFailed(
                        "owo-log writer thread terminated unexpectedly".into(),
                    ));
                }
            }
        }
        if let Ok(mut guard) = self.shared.queue.lock() {
            if let Some(err_msg) = guard.last_write_error.take() {
                return Err(LogStoreError::WriteFailed(err_msg));
            }
        }
        Ok(())
    }
}

impl Drop for LogStore {
    fn drop(&mut self) {
        let _ = self.stop_writer_inner();
    }
}

fn allowed_level_strings(min_level: LogLevel) -> &'static [&'static str] {
    match min_level {
        LogLevel::Trace => &["trace", "debug", "info", "warn", "error"],
        LogLevel::Debug => &["debug", "info", "warn", "error"],
        LogLevel::Info => &["info", "warn", "error"],
        LogLevel::Warn => &["warn", "error"],
        LogLevel::Error => &["error"],
        LogLevel::Off => &[],
    }
}

fn initialize_log_schema(conn: &mut Connection, db_path: &Path) -> Result<(), LogStoreError> {
    let ver_raw: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| LogStoreError::sqlite("query owo-log user_version", err))?;
    let ver = u32::try_from(ver_raw).map_err(|_| {
        LogStoreError::Db(DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!("negative owo-log user_version {ver_raw}"),
        })
    })?;
    if ver > OWO_LOG_DB_SCHEMA_VERSION {
        return Err(LogStoreError::Db(DbError::SchemaDowngrade {
            db_path: db_path.to_path_buf(),
            current_version: ver,
            supported_version: OWO_LOG_DB_SCHEMA_VERSION,
        }));
    }
    if ver == 0 {
        // Preflight db-versions.json before creating schema so a tampered/corrupt ledger
        // cannot leave owo-log.db initialized at v1 without its version ledger record.
        owo_sqlite::preflight_db_versions_json(db_path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| LogStoreError::sqlite("begin owo-log schema v1", err))?;
        tx.execute_batch(LOG_DB_SCHEMA_V1)
            .map_err(|err| LogStoreError::sqlite("init owo-log schema v1", err))?;
        tx.execute_batch(LOG_FTS_SCHEMA_SQL)
            .map_err(|err| LogStoreError::sqlite("init owo-log FTS schema v1", err))?;
        tx.execute(
            "INSERT OR IGNORE INTO owo_log_purges(name) VALUES (?1)",
            [RPC_FTS_DROP_MARKER],
        )
        .map_err(|err| LogStoreError::sqlite("seed rpc FTS marker on fresh db", err))?;
        tx.pragma_update(None, "user_version", OWO_LOG_DB_SCHEMA_VERSION)
            .map_err(|err| LogStoreError::sqlite("set owo-log user_version", err))?;
        tx.commit()
            .map_err(|err| LogStoreError::sqlite("commit owo-log schema v1", err))?;
        if !wal_checkpoint_truncate(conn)? {
            return Err(LogStoreError::Db(DbError::IntegrityCheckFailed {
                path: db_path.to_path_buf(),
                details: "initial owo-log wal_checkpoint(TRUNCATE) was busy".into(),
            }));
        }
        update_db_versions_json(db_path, OWO_LOG_DB_SCHEMA_VERSION, None)?;
    } else {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS owo_log_purges (name TEXT PRIMARY KEY NOT NULL);",
        )
        .map_err(|err| LogStoreError::sqlite("ensure owo-log purge marker table", err))?;
    }
    // Upgrade `logs_fts` to exclude RPC payloads before any keystroke purge rebuild/VACUUM.
    drop_rpc_payload_from_fts_once(conn)?;
    purge_logged_keystrokes_once(conn, db_path)
}

/// Marker recording that [`purge_logged_keystrokes_once`] finished on this database.
const KEYSTROKE_PURGE_MARKER: &str = "issue-314-keystroke-purge";

/// Marker recording that [`drop_rpc_payload_from_fts_once`] upgraded `logs_fts` and triggers.
const RPC_FTS_DROP_MARKER: &str = "issue-461-rpc-fts-drop";

/// One-time purge of keystrokes logged before #314, as `pty_in` rows and as `rpc` journal rows
/// of ptyd `session_send`. A marker table records completion instead of a `user_version` bump,
/// so an older owod can still open the database after a rollback.
fn purge_logged_keystrokes_once(
    conn: &mut Connection,
    db_path: &Path,
) -> Result<(), LogStoreError> {
    let done: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM owo_log_purges WHERE name = ?1)",
            [KEYSTROKE_PURGE_MARKER],
            |r| r.get(0),
        )
        .map_err(|err| LogStoreError::sqlite("query owo-log purge marker", err))?;
    if done {
        return Ok(());
    }
    // `rebuild` regenerates the FTS index from the surviving rows, so no stale token survives even
    // if an earlier `logs_ad` delete failed to match.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| LogStoreError::sqlite("begin owo-log keystroke purge", err))?;
    tx.execute_batch(
        "DELETE FROM logs WHERE kind = 'pty_in';
         DELETE FROM logs WHERE kind = 'rpc' AND CASE WHEN json_valid(payload_json) THEN
             json_extract(payload_json, '$.params_redacted.service_id') = 'ptyd'
             AND json_extract(payload_json, '$.params_redacted.action') = 'session_send' END;
         INSERT INTO logs_fts(logs_fts) VALUES('rebuild');",
    )
    .map_err(|err| LogStoreError::sqlite("purge owo-log keystroke rows", err))?;
    tx.commit()
        .map_err(|err| LogStoreError::sqlite("commit owo-log keystroke purge", err))?;
    // A full VACUUM rebuilds every page from live rows; `secure_delete` plus `incremental_vacuum`
    // leaves deleted cell bytes in the slack of pages that stay in use.
    if let Err(err) = vacuum_and_truncate_wal(conn, db_path) {
        // The rows are already gone; keep owod booting and retry the byte scrub on the next open
        // (e.g. no disk space for VACUUM's scratch copy, or a busy reader).
        eprintln!("owod: owo-log keystroke scrub deferred to next start: {err}");
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO owo_log_purges(name) VALUES (?1)",
        [KEYSTROKE_PURGE_MARKER],
    )
    .map_err(|err| LogStoreError::sqlite("record owo-log purge marker", err))?;
    Ok(())
}

/// One-time rollback-safe upgrade (#461): recreates `logs_fts_src`, `logs_fts`, and sync triggers
/// so `LogKind::Rpc` rows no longer index `payload_json` into FTS5, then rebuilds `logs_fts`.
/// Keeps `user_version = 1` so older `owod` binaries can still open the database after a rollback,
/// and leaves page reclamation to the background writer so boot stays within health-probe budgets.
fn drop_rpc_payload_from_fts_once(conn: &mut Connection) -> Result<(), LogStoreError> {
    let done: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM owo_log_purges WHERE name = ?1)",
            [RPC_FTS_DROP_MARKER],
            |r| r.get(0),
        )
        .map_err(|err| LogStoreError::sqlite("query rpc FTS upgrade marker", err))?;
    if done {
        return Ok(());
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| LogStoreError::sqlite("begin rpc FTS upgrade", err))?;
    let done_in_tx: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM owo_log_purges WHERE name = ?1)",
            [RPC_FTS_DROP_MARKER],
            |r| r.get(0),
        )
        .map_err(|err| LogStoreError::sqlite("recheck rpc FTS upgrade marker", err))?;
    if done_in_tx {
        return Ok(());
    }
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS logs_ai;
         DROP TRIGGER IF EXISTS logs_ad;
         DROP TRIGGER IF EXISTS logs_au;
         DROP TABLE IF EXISTS logs_fts;
         DROP VIEW IF EXISTS logs_fts_src;",
    )
    .map_err(|err| LogStoreError::sqlite("drop legacy logs_fts objects", err))?;
    tx.execute_batch(LOG_FTS_SCHEMA_SQL)
        .map_err(|err| LogStoreError::sqlite("recreate logs_fts without rpc payload", err))?;
    tx.execute_batch("INSERT INTO logs_fts(logs_fts) VALUES('rebuild');")
        .map_err(|err| LogStoreError::sqlite("rebuild logs_fts without rpc payload", err))?;
    tx.execute(
        "INSERT OR IGNORE INTO owo_log_purges(name) VALUES (?1)",
        [RPC_FTS_DROP_MARKER],
    )
    .map_err(|err| LogStoreError::sqlite("record rpc FTS upgrade marker", err))?;
    tx.commit()
        .map_err(|err| LogStoreError::sqlite("commit rpc FTS upgrade", err))?;
    Ok(())
}

/// Runs `VACUUM` and `wal_checkpoint(TRUNCATE)` without waiting on other connections, so a
/// contended scrub is deferred instead of stalling owod's boot.
fn vacuum_and_truncate_wal(conn: &Connection, db_path: &Path) -> Result<(), LogStoreError> {
    conn.busy_timeout(Duration::ZERO)
        .map_err(|err| LogStoreError::sqlite("owo-log scrub busy_timeout", err))?;
    let scrub = conn
        .execute_batch("VACUUM;")
        .map_err(|err| LogStoreError::sqlite("owo-log keystroke scrub VACUUM", err))
        .and_then(|()| wal_checkpoint_truncate(conn).map_err(LogStoreError::from))
        .and_then(|done| {
            if done {
                Ok(())
            } else {
                Err(LogStoreError::Db(DbError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: "owo-log keystroke scrub wal_checkpoint(TRUNCATE) was busy".into(),
                }))
            }
        });
    conn.busy_timeout(Duration::from_millis(u64::from(
        crate::db_migrations::DEFAULT_BUSY_TIMEOUT_MS,
    )))
    .map_err(|err| LogStoreError::sqlite("restore owo-log busy_timeout", err))?;
    scrub
}

#[derive(Debug, Default)]
struct FtsOptimizeState {
    last_optimize_ms: Option<u64>,
    pruned_since_optimize: u64,
}

impl FtsOptimizeState {
    fn should_optimize(&self, now_ms: u64, pending_pruned: u64) -> bool {
        match self.last_optimize_ms {
            None => true,
            Some(last_ms) => {
                now_ms.saturating_sub(last_ms) >= FTS_OPTIMIZE_COOLDOWN_MS
                    || self.pruned_since_optimize.saturating_add(pending_pruned)
                        >= FTS_OPTIMIZE_PRUNED_ROWS
            }
        }
    }

    fn record_prune(&mut self, pruned: u64, optimized: bool, now_ms: u64) {
        if optimized {
            self.last_optimize_ms = Some(now_ms);
            self.pruned_since_optimize = 0;
        } else {
            self.pruned_since_optimize = self.pruned_since_optimize.saturating_add(pruned);
        }
    }
}

fn run_writer_loop(
    mut conn: Connection,
    db_path: &Path,
    shared: &SharedLogState,
    flush_interval: Duration,
    max_db_bytes: u64,
) {
    let mut fts_opt = FtsOptimizeState::default();
    loop {
        let (batch, target_flush, flush_was_pending, should_exit) = {
            let Ok(mut guard) = shared.queue.lock() else {
                break;
            };
            // Sleep indefinitely (`0.0%` idle CPU) when empty; arm 50ms timer only when non-empty.
            loop {
                let flush_pending = guard.flush_requested > guard.flush_completed;
                if guard.shutdown || flush_pending || guard.entries.len() >= shared.batch_max_rows {
                    break;
                }
                if guard.entries.is_empty() {
                    guard = match shared.queue_cv.wait(guard) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                } else {
                    let wait_res = shared.queue_cv.wait_timeout(guard, flush_interval);
                    let (g, timeout_res) = match wait_res {
                        Ok(pair) => pair,
                        Err(_) => return,
                    };
                    guard = g;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
            }

            let target = guard.flush_requested;
            let flush_pending = target > guard.flush_completed;
            let drain_all = flush_pending || guard.shutdown;
            let drain_count = if drain_all {
                guard.entries.len()
            } else {
                guard.entries.len().min(shared.batch_max_rows)
            };
            let mut drained = Vec::with_capacity(drain_count);
            for _ in 0..drain_count {
                if let Some(item) = guard.entries.pop_front() {
                    drained.push(item);
                }
            }
            let exit_now = guard.shutdown && guard.entries.is_empty();
            (drained, target, flush_pending, exit_now)
        };

        let mut write_error: Option<String> = None;
        if !batch.is_empty() {
            match flush_batch_to_sqlite(&mut conn, &batch) {
                Ok(()) => {
                    if let Ok(mut st) = shared.stats.lock() {
                        st.flushed_batches = st.flushed_batches.saturating_add(1);
                        st.flushed_rows = st.flushed_rows.saturating_add(batch.len() as u64);
                    }
                    enforce_storage_cap(
                        &mut conn,
                        db_path,
                        max_db_bytes,
                        &shared.stats,
                        &*shared.clock,
                        &mut fts_opt,
                    );
                }
                Err(err) => {
                    write_error = Some(err.to_string());
                    if let Ok(mut st) = shared.stats.lock() {
                        st.failed_batches = st.failed_batches.saturating_add(1);
                    }
                }
            }
        } else if flush_was_pending {
            enforce_storage_cap(
                &mut conn,
                db_path,
                max_db_bytes,
                &shared.stats,
                &*shared.clock,
                &mut fts_opt,
            );
        }

        if let Ok(mut guard) = shared.queue.lock() {
            if let Some(err_msg) = write_error {
                guard.last_write_error = Some(err_msg);
            }
            // Advance `flush_completed` unconditionally for the snapshotted `target_flush` so
            // concurrent `emit()` calls can never livelock `flush()`.
            if flush_was_pending && target_flush > guard.flush_completed {
                guard.flush_completed = target_flush;
                shared.queue_cv.notify_all();
            }
            if should_exit && guard.entries.is_empty() {
                if let Err(err) = wal_checkpoint_truncate(&conn) {
                    guard
                        .last_write_error
                        .get_or_insert_with(|| err.to_string());
                }
                guard.flush_completed = guard.flush_requested;
                guard.writer_dead = true;
                shared.queue_cv.notify_all();
                break;
            }
        } else {
            break;
        }
    }

    if let Ok(mut guard) = shared.queue.lock() {
        guard.writer_dead = true;
        shared.queue_cv.notify_all();
    }
}

fn flush_batch_to_sqlite(conn: &mut Connection, batch: &[LogRecord]) -> Result<(), LogStoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| LogStoreError::sqlite("begin log batch tx", err))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO logs (seq, ts_ms, ts_mono_ns, level, service, session_id, op_id, kind, message, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .map_err(|err| LogStoreError::sqlite("prepare log insert", err))?;
        for rec in batch {
            let payload_json =
                serde_json::to_string(&rec.payload).map_err(|source| LogStoreError::Json {
                    context: "encode log payload_json".into(),
                    source,
                })?;
            stmt.execute(rusqlite::params![
                i64::try_from(rec.seq).unwrap_or(i64::MAX),
                i64::try_from(rec.ts_ms).unwrap_or(i64::MAX),
                i64::try_from(rec.ts_mono_ns).unwrap_or(i64::MAX),
                rec.level.as_str(),
                &rec.service,
                rec.session_id.as_deref(),
                rec.op_id.as_deref(),
                rec.kind.as_str(),
                &rec.message,
                payload_json
            ])
            .map_err(|err| LogStoreError::sqlite("insert log row", err))?;
        }
    }
    tx.commit()
        .map_err(|err| LogStoreError::sqlite("commit log batch tx", err))?;
    Ok(())
}

/// Steps all freelist pages via `PRAGMA incremental_vacuum` and runs a non-stalling
/// `PRAGMA wal_checkpoint(TRUNCATE)` (`busy_timeout = 0` so active readers never stall the writer).
/// Returns `(vacuum_ok, checkpoint_completed_without_busy)`.
fn run_incremental_vacuum_and_truncate(conn: &Connection) -> (bool, bool) {
    // `PRAGMA incremental_vacuum` yields one row per freed page; step until SQLITE_DONE.
    let vac_ok = conn
        .pragma_query(None, "incremental_vacuum", |_| Ok(()))
        .is_ok();
    let _ = conn.busy_timeout(Duration::ZERO);
    let ckpt_unblocked = matches!(wal_checkpoint_truncate(conn), Ok(true));
    let _ = conn.busy_timeout(Duration::from_millis(u64::from(
        crate::db_migrations::DEFAULT_BUSY_TIMEOUT_MS,
    )));
    (vac_ok, ckpt_unblocked)
}

fn record_vacuum_stats(
    stats: &Mutex<LogStoreStats>,
    vac_ok: bool,
    ckpt_ok: bool,
    footprint: u64,
    pruned: u64,
    optimized: bool,
) {
    if let Ok(mut st) = stats.lock() {
        st.pruned_rows = st.pruned_rows.saturating_add(pruned);
        if optimized {
            st.fts_optimize_runs = st.fts_optimize_runs.saturating_add(1);
        }
        if vac_ok {
            st.incremental_vacuum_runs = st.incremental_vacuum_runs.saturating_add(1);
        }
        if ckpt_ok {
            st.wal_truncate_runs = st.wal_truncate_runs.saturating_add(1);
        } else {
            st.checkpoint_busy_skips = st.checkpoint_busy_skips.saturating_add(1);
        }
        st.last_db_bytes = footprint;
    }
}

fn enforce_storage_cap(
    conn: &mut Connection,
    db_path: &Path,
    max_db_bytes: u64,
    stats: &Mutex<LogStoreStats>,
    clock: &dyn Clock,
    fts_opt: &mut FtsOptimizeState,
) {
    let mut footprint = measure_db_footprint(db_path);
    if footprint <= max_db_bytes {
        if let Ok(mut st) = stats.lock() {
            st.last_db_bytes = footprint;
        }
        return;
    }

    // Hysteresis low-water mark (3/4 of cap, 48 MiB at default 64 MiB cap) so steady-state
    // 50ms flushes stop thrashing once compacted (#461).
    let low_water = low_water_bytes(max_db_bytes);

    // First try reclaiming WAL + existing freelist pages without deleting rows.
    let (vac_ok, ckpt_ok) = run_incremental_vacuum_and_truncate(conn);
    footprint = measure_db_footprint(db_path);
    record_vacuum_stats(stats, vac_ok, ckpt_ok, footprint, 0, false);
    if footprint <= low_water || !ckpt_ok {
        // Back off if an active reader prevented WAL truncation (never wipe logs while WAL is pinned).
        return;
    }

    let mut optimized_this_cycle = false;
    let mut prev_stalled = false;
    for pass in 0..MAX_COMPACTION_PASSES {
        let Ok(row_count) = conn.query_row("SELECT COUNT(*) FROM logs", [], |r| r.get::<_, i64>(0))
        else {
            break;
        };
        if row_count <= 1 {
            let mut optimized = false;
            if footprint > max_db_bytes && !optimized_this_cycle {
                let now_ms = clock.now_ms();
                if conn
                    .execute("INSERT INTO logs_fts(logs_fts) VALUES('optimize')", [])
                    .is_ok()
                {
                    fts_opt.record_prune(0, true, now_ms);
                    optimized = true;
                }
            }
            let (vac_ok, ckpt_ok) = run_incremental_vacuum_and_truncate(conn);
            footprint = measure_db_footprint(db_path);
            record_vacuum_stats(stats, vac_ok, ckpt_ok, footprint, 0, optimized);
            break;
        }

        let divisor = if pass < 3 { 4 } else { 2 };
        let delete_count = (row_count / divisor).max(1).min(row_count - 1);
        let Ok(cutoff) = conn.query_row(
            "SELECT seq FROM logs ORDER BY seq ASC LIMIT 1 OFFSET ?1",
            [delete_count - 1],
            |r| r.get::<_, i64>(0),
        ) else {
            break;
        };

        let prev_footprint = footprint;
        let now_ms = clock.now_ms();
        // Safety valve: if unmerged FTS5 tombstones keep footprint above the hard cap after deep
        // pruning during cooldown, run one fallback optimize instead of wiping recent logs.
        let force_optimize =
            !optimized_this_cycle && footprint > max_db_bytes && pass >= 4 && prev_stalled;
        let tx_res = (|| -> Result<(u64, bool), rusqlite::Error> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let n = tx.execute("DELETE FROM logs WHERE seq <= ?1", [cutoff])? as u64;
            let should_opt = n > 0 && (force_optimize || fts_opt.should_optimize(now_ms, n));
            if should_opt {
                tx.execute("INSERT INTO logs_fts(logs_fts) VALUES('optimize')", [])?;
            }
            tx.commit()?;
            Ok((n, should_opt))
        })();
        let (deleted_rows, optimized) = match tx_res {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("owod: owo-log cap compaction pass {pass} aborted: {err}");
                break;
            }
        };
        fts_opt.record_prune(deleted_rows, optimized, now_ms);
        if optimized {
            optimized_this_cycle = true;
        }

        let (vac_ok, ckpt_ok) = run_incremental_vacuum_and_truncate(conn);
        footprint = measure_db_footprint(db_path);
        record_vacuum_stats(stats, vac_ok, ckpt_ok, footprint, deleted_rows, optimized);
        prev_stalled = !optimized && footprint >= prev_footprint;
        if footprint <= low_water
            || !ckpt_ok
            || (!optimized_this_cycle && footprint <= max_db_bytes && (prev_stalled || pass >= 2))
        {
            break;
        }
    }
}

fn measure_db_footprint(db_path: &Path) -> u64 {
    let main_len = fs::metadata(db_path).map_or(0, |m| m.len());
    let wal_len = fs::metadata(wal_path(db_path)).map_or(0, |m| m.len());
    main_len.saturating_add(wal_len)
}

/// Safely formats user search input for SQLite FTS5 `MATCH`:
/// - preserves quoted phrases (`"deploy failed"`)
/// - allows valid prefix wildcards (`word*` with non-empty alphanumeric prefix)
/// - allows binary `AND`/`OR`/`NOT` only when bounded by operands
/// - quotes hyphenated/dotted/reserved tokens (`cap-entry-399`, `NEAR`, `*`) so FTS5 never throws
///   syntax errors on ordinary search strings.
fn format_fts5_query(raw: &str) -> Result<String, LogStoreError> {
    enum Token {
        Term(String),
        Op(&'static str),
    }

    let mut parsed: Vec<Token> = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let phrase: String = chars[start..i].iter().collect();
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            let trimmed = phrase.trim();
            if !trimmed.is_empty() {
                let escaped = trimmed.replace('"', "\"\"");
                parsed.push(Token::Term(format!("\"{escaped}\"")));
            }
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            match word.as_str() {
                "AND" => parsed.push(Token::Op("AND")),
                "OR" => parsed.push(Token::Op("OR")),
                "NOT" => parsed.push(Token::Op("NOT")),
                _ => {
                    let valid_prefix = word.strip_suffix('*').is_some_and(|prefix| {
                        !prefix.is_empty()
                            && prefix != "NEAR"
                            && prefix
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    });
                    if valid_prefix {
                        parsed.push(Token::Term(word));
                    } else {
                        let escaped = word.replace('"', "\"\"");
                        parsed.push(Token::Term(format!("\"{escaped}\"")));
                    }
                }
            }
        }
    }

    // Build valid FTS5 expression: convert dangling/leading/consecutive operators into quoted terms.
    let mut out: Vec<String> = Vec::with_capacity(parsed.len());
    let mut prev_was_term = false;
    for idx in 0..parsed.len() {
        match &parsed[idx] {
            Token::Term(t) => {
                out.push(t.clone());
                prev_was_term = true;
            }
            Token::Op(op) => {
                let next_is_term = matches!(parsed.get(idx + 1), Some(Token::Term(_)));
                if prev_was_term && next_is_term {
                    out.push((*op).to_owned());
                    prev_was_term = false;
                } else {
                    out.push(format!("\"{op}\""));
                    prev_was_term = true;
                }
            }
        }
    }

    if out.is_empty() {
        return Err(LogStoreError::InvalidParams(
            "FTS5 search query contains no searchable terms".into(),
        ));
    }
    Ok(out.join(" "))
}

/// Shared fail-closed secret detector reused by both `log_store` and `config_store` (`RULE-027`).
///
/// Combines `owo_ctl::redact_fields` (PEM, `ghp_`, `gho_`, `github_pat_`, `sk-ant-`, `sk-proj-`,
/// `xox*-`, `Bearer `, AWS `AKIA`, JWT `eyJ...`, `scheme://user:pass@host`) with substring
/// detection for generic `sk-<16+ token chars>` credentials (including attached `KEY=sk-...`).
pub(crate) fn contains_raw_secret_str(input: &str) -> bool {
    if contains_sk_secret(input) {
        return true;
    }
    let mut probe = Map::with_capacity(1);
    probe.insert("v".to_owned(), Value::String(input.to_owned()));
    let checked = redact_fields(probe);
    checked.get("v").and_then(Value::as_str) == Some(REDACTED)
}

fn contains_sk_secret(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = input.get(offset..).and_then(|s| s.find("sk-")) {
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
            if suffix_len >= 16 {
                return true;
            }
        }
        offset = start + 3;
    }
    false
}

/// Strips ANSI escapes and scrubs secrets inline while preserving newlines, tabs, and surrounding
/// searchable prose. Takes a zero-extra-allocation fast path when no secret is present.
fn scrub_text(input: &str) -> String {
    let clean = strip_ansi(input);
    if !contains_raw_secret_str(&clean) {
        return clean;
    }
    if clean.contains("-----BEGIN ") {
        return REDACTED.to_owned();
    }

    // Slow path (secret detected): preserve exact whitespace delimiters while redacting tokens.
    let mut out = String::with_capacity(clean.len());
    let mut prev_was_bearer = false;
    let mut i = 0usize;
    let bytes = clean.as_bytes();

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(ws) = clean.get(ws_start..i) {
                out.push_str(ws);
            }
            continue;
        }
        let tok_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(token) = clean.get(tok_start..i) else {
            continue;
        };

        if prev_was_bearer {
            out.push_str(REDACTED);
            prev_was_bearer = false;
            continue;
        }
        if token.eq_ignore_ascii_case("bearer") {
            out.push_str(REDACTED);
            prev_was_bearer = true;
            continue;
        }

        if contains_raw_secret_str(token) {
            out.push_str(REDACTED);
        } else {
            out.push_str(token);
        }
    }

    // Final fail-closed backstop.
    if contains_raw_secret_str(&out) {
        REDACTED.to_owned()
    } else {
        out
    }
}

/// Strips ANSI escapes and recursively scrubs sensitive keys/values from a JSON payload.
/// Runs `owo_ctl::redact_fields` once at the top level and applies `scrub_text` + `signing_key`
/// enforcement across nested strings and keys.
fn scrub_value(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(scrub_object_post_redact(redact_fields(map))),
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_value).collect()),
        Value::String(s) => Value::String(scrub_text(&s)),
        other => other,
    }
}

fn scrub_object_post_redact(map: Map<String, Value>) -> Map<String, Value> {
    map.into_iter()
        .map(|(k, v)| {
            let clean_key = scrub_text(&k);
            let lower = clean_key.to_ascii_lowercase().replace('-', "_");
            if clean_key == REDACTED || lower.contains("signing_key") {
                (clean_key, Value::String(REDACTED.to_owned()))
            } else {
                let clean_val = match v {
                    Value::Object(inner) => Value::Object(scrub_object_post_redact(inner)),
                    Value::Array(items) => {
                        Value::Array(items.into_iter().map(scrub_post_redact_value).collect())
                    }
                    Value::String(s) => Value::String(scrub_text(&s)),
                    other => other,
                };
                (clean_key, clean_val)
            }
        })
        .collect()
}

fn scrub_post_redact_value(v: Value) -> Value {
    match v {
        Value::Object(inner) => Value::Object(scrub_object_post_redact(inner)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(scrub_post_redact_value).collect())
        }
        Value::String(s) => Value::String(scrub_text(&s)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        low_water_bytes, FtsOptimizeState, DEFAULT_LOG_DB_MAX_BYTES, FTS_OPTIMIZE_COOLDOWN_MS,
        FTS_OPTIMIZE_PRUNED_ROWS,
    };

    #[test]
    fn low_water_bytes_matches_three_quarters_without_overflow() {
        assert_eq!(low_water_bytes(DEFAULT_LOG_DB_MAX_BYTES), 48 * 1024 * 1024);
        assert_eq!(low_water_bytes(256 * 1024), 192 * 1024);
        assert_eq!(low_water_bytes(u64::MAX), (u64::MAX / 4) * 3);
    }

    #[test]
    fn fts_optimize_state_enforces_exact_time_and_row_boundaries() {
        let mut state = FtsOptimizeState::default();
        // Initial compaction always qualifies.
        assert!(state.should_optimize(1_000, 1));
        state.record_prune(50, true, 1_000);

        // Strictly below both 60s cooldown and 10_000 pruned rows.
        assert!(!state.should_optimize(1_000 + FTS_OPTIMIZE_COOLDOWN_MS - 1, 9_999));
        // Exact 60s boundary qualifies.
        assert!(state.should_optimize(1_000 + FTS_OPTIMIZE_COOLDOWN_MS, 1));
        // Exact 10_000 cumulative pruned rows qualifies even at 0ms elapsed.
        state.record_prune(6_000, false, 1_500);
        assert!(!state.should_optimize(1_500, FTS_OPTIMIZE_PRUNED_ROWS - 6_001));
        assert!(state.should_optimize(1_500, FTS_OPTIMIZE_PRUNED_ROWS - 6_000));

        // Optimizing resets cumulative row counter and updates timestamp.
        state.record_prune(4_000, true, 2_000);
        assert!(!state.should_optimize(2_000, 1));
        assert!(!state.should_optimize(1_000, 1)); // saturating_sub on non-advancing clock
    }
}
