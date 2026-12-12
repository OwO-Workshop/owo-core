//! Isolated `owo-log.db` unified logging bus: non-blocking `notify` `log.emit` with edge
//! ANSI/secret scrubbing, single-writer `50ms`/500-row batched WAL persistence, FTS5 `log.query`
//! with `<= 5s` bounded read snapshots, drop-oldest `log.subscribe` emitting `log.lagged`, and
//! `64 MiB` storage cap enforcement (`auto_vacuum=INCREMENTAL`, FTS5 `optimize`,
//! `incremental_vacuum`, `wal_checkpoint(TRUNCATE)`).

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_ctl::{
    Clock, ErrorCode, EventLaggedParams, LogLevel, REDACTED, UptimeClock, redact_fields, strip_ansi,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, TransactionBehavior, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db_migrations::{
    DbError, DbOpenOptions, now_unix_ms, open_hardened_connection, open_readonly_connection,
    wal_path,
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

CREATE VIRTUAL TABLE IF NOT EXISTS logs_fts USING fts5(
    service,
    session_id,
    kind,
    message,
    payload_json,
    content='logs',
    content_rowid='seq',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS logs_ai AFTER INSERT ON logs BEGIN
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (new.seq, new.service, COALESCE(new.session_id, ''), new.kind, new.message, new.payload_json);
END;

CREATE TRIGGER IF NOT EXISTS logs_ad AFTER DELETE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES ('delete', old.seq, old.service, COALESCE(old.session_id, ''), old.kind, old.message, old.payload_json);
END;

CREATE TRIGGER IF NOT EXISTS logs_au AFTER UPDATE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES ('delete', old.seq, old.service, COALESCE(old.session_id, ''), old.kind, old.message, old.payload_json);
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (new.seq, new.service, COALESCE(new.session_id, ''), new.kind, new.message, new.payload_json);
END;
"#;

/// Unified fail-closed error type for [`LogStore`].
#[derive(Debug)]
#[non_exhaustive]
pub enum LogStoreError {
    /// Underlying database hardening/open error.
    Db(DbError),
    /// Invalid log record or query parameter.
    InvalidParams(String),
    /// Read snapshot exceeded the bounded `<= 5s` limit and was interrupted.
    ReadSnapshotTimeout { elapsed_ms: u64, limit_ms: u64 },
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
            Self::Sqlite { .. } | Self::Json { .. } | Self::LockPoisoned => {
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
#[derive(Debug, Clone)]
pub struct LogEmitInput {
    pub ts_ms: Option<u64>,
    pub ts_mono_ns: Option<u64>,
    pub level: LogLevel,
    pub service: String,
    pub session_id: Option<String>,
    pub op_id: Option<String>,
    pub kind: LogKind,
    pub message: String,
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
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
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

    /// Blocks up to `timeout` waiting for a lag notification or matching log record.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LogSubscriptionItem> {
        let mut guard = self.inner.ring.lock().ok()?;
        if let Some(item) = SubscriberInner::pop_locked(&mut guard) {
            return Some(item);
        }
        if self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let (mut guard, _) = self.inner.ready.wait_timeout(guard, timeout).ok()?;
        SubscriberInner::pop_locked(&mut guard)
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
    pub dropped_pending_rows: u64,
    pub pruned_rows: u64,
    pub fts_optimize_runs: u64,
    pub incremental_vacuum_runs: u64,
    pub wal_truncate_runs: u64,
    pub last_db_bytes: u64,
}

struct PendingQueue {
    entries: VecDeque<LogRecord>,
    shutdown: bool,
    flush_requested: u64,
    flush_completed: u64,
    writer_dead: bool,
}

struct SharedLogState {
    queue: Mutex<PendingQueue>,
    queue_cv: Condvar,
    subscribers: Arc<Mutex<Vec<Arc<SubscriberInner>>>>,
    stats: Mutex<LogStoreStats>,
    next_seq: AtomicU64,
    next_sub_id: AtomicU64,
    clock: Arc<dyn Clock + Send + Sync>,
    batch_max_rows: usize,
    pending_queue_capacity: usize,
    max_read_snapshot_ms: u64,
}

/// Isolated `owo-log.db` unified logging engine with batched single-writer thread, FTS5 search,
/// drop-oldest subscriptions, and `64 MiB` disk cap enforcement.
pub struct LogStore {
    db_path: PathBuf,
    shared: Arc<SharedLogState>,
    writer: Mutex<Option<JoinHandle<()>>>,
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
        let conn = open_hardened_connection(&config.db_path, DbOpenOptions::owo_log())?;
        initialize_log_schema(&conn)?;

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
                shutdown: false,
                flush_requested: 0,
                flush_completed: 0,
                writer_dead: false,
            }),
            queue_cv: Condvar::new(),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            stats: Mutex::new(LogStoreStats {
                last_db_bytes: measure_db_footprint(&config.db_path),
                ..LogStoreStats::default()
            }),
            next_seq: AtomicU64::new(start_seq),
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
        })
    }

    /// Non-blocking `notify` `log.emit`: strips ANSI, scrubs secrets at the edge, fans out to
    /// live drop-oldest subscribers, and enqueues for the `50ms`/500-row batched writer.
    pub fn emit(&self, input: LogEmitInput) -> Result<u64, LogStoreError> {
        let service = scrub_text(&input.service).trim().to_owned();
        if service.is_empty() || service.len() > 64 {
            return Err(LogStoreError::InvalidParams(
                "log.emit service length must be 1..=64".into(),
            ));
        }

        let seq = self.shared.next_seq.fetch_add(1, Ordering::Relaxed);
        let ts_ms = input.ts_ms.unwrap_or_else(now_unix_ms);
        let ts_mono_ns = input
            .ts_mono_ns
            .unwrap_or_else(|| self.shared.clock.now_ms().saturating_mul(1_000_000));

        let record = LogRecord {
            seq,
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

        // Fan out immediately to live subscribers (drop-oldest per subscriber ring).
        if let Ok(subs) = self.shared.subscribers.lock() {
            for sub in subs.iter() {
                sub.push(record.clone());
            }
        }

        // Enqueue into bounded pending write queue (never blocks caller on disk I/O).
        let mut dropped_one = false;
        {
            let mut guard = self
                .shared
                .queue
                .lock()
                .map_err(|_| LogStoreError::LockPoisoned)?;
            if guard.shutdown || guard.writer_dead {
                return Err(LogStoreError::WriterStopped);
            }
            if guard.entries.len() >= self.shared.pending_queue_capacity {
                let _ = guard.entries.pop_front();
                dropped_one = true;
            }
            guard.entries.push_back(record);
            if guard.entries.len() >= self.shared.batch_max_rows {
                self.shared.queue_cv.notify_all();
            }
        }
        if dropped_one {
            if let Ok(mut st) = self.shared.stats.lock() {
                st.dropped_pending_rows = st.dropped_pending_rows.saturating_add(1);
            }
        }

        Ok(seq)
    }

    /// Signals the batched writer thread and waits until all currently queued rows are committed
    /// and cap-checked in `owo-log.db`.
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
        let limit = filter.limit.clamp(1, MAX_LOG_QUERY_LIMIT);
        let mut conn = open_readonly_connection(&self.db_path, 1_000)?;
        let started_ms = self.shared.clock.now_ms();
        let limit_ms = self.shared.max_read_snapshot_ms;

        // Arm SQLite progress_handler so long-running FTS/scan queries interrupt at <= 5s.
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
                let formatted = format_fts5_query(trimmed);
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

        // Pre-flight check before starting read transaction.
        let pre_elapsed = self.shared.clock.now_ms().saturating_sub(started_ms);
        if pre_elapsed > limit_ms {
            return Err(LogStoreError::ReadSnapshotTimeout {
                elapsed_ms: pre_elapsed,
                limit_ms,
            });
        }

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
            if let Some(min_level) = filter.min_level {
                if !min_level.allows(level) {
                    continue;
                }
            }
            let payload: Value = serde_json::from_str(&payload_raw).map_err(|source| {
                LogStoreError::Json {
                    context: "decode log payload_json".into(),
                    source,
                }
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
    pub fn stats(&self) -> Result<LogStoreStats, LogStoreError> {
        let guard = self
            .shared
            .stats
            .lock()
            .map_err(|_| LogStoreError::LockPoisoned)?;
        Ok(guard.clone())
    }

    /// Returns total on-disk bytes for `owo-log.db` plus its `-wal` sidecar.
    pub fn db_footprint_bytes(&self) -> Result<u64, LogStoreError> {
        Ok(measure_db_footprint(&self.db_path))
    }

    /// Flushes all pending records and joins the batched writer thread cleanly.
    pub fn shutdown(self) -> Result<(), LogStoreError> {
        self.stop_writer();
        Ok(())
    }

    fn stop_writer(&self) {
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
                let _ = handle.join();
            }
        }
    }
}

impl Drop for LogStore {
    fn drop(&mut self) {
        self.stop_writer();
    }
}

fn initialize_log_schema(conn: &Connection) -> Result<(), LogStoreError> {
    let ver: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| LogStoreError::sqlite("query owo-log user_version", err))?;
    if ver == 0 {
        conn.execute_batch(LOG_DB_SCHEMA_V1)
            .map_err(|err| LogStoreError::sqlite("init owo-log schema v1", err))?;
        conn.pragma_update(None, "user_version", OWO_LOG_DB_SCHEMA_VERSION)
            .map_err(|err| LogStoreError::sqlite("set owo-log user_version", err))?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|err| LogStoreError::sqlite("checkpoint owo-log schema", err))?;
    }
    Ok(())
}

fn run_writer_loop(
    mut conn: Connection,
    db_path: &Path,
    shared: &SharedLogState,
    flush_interval: Duration,
    max_db_bytes: u64,
) {
    loop {
        let (batch, target_flush, should_exit) = {
            let Ok(mut guard) = shared.queue.lock() else {
                break;
            };
            if guard.entries.len() < shared.batch_max_rows
                && guard.flush_requested == guard.flush_completed
                && !guard.shutdown
            {
                let wait_res = shared.queue_cv.wait_timeout(guard, flush_interval);
                guard = match wait_res {
                    Ok((g, _)) => g,
                    Err(_) => break,
                };
            }

            let target = guard.flush_requested;
            let drain_all = target > guard.flush_completed || guard.shutdown;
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
            (drained, target, exit_now)
        };

        if !batch.is_empty() && flush_batch_to_sqlite(&mut conn, &batch).is_ok() {
            if let Ok(mut st) = shared.stats.lock() {
                st.flushed_batches = st.flushed_batches.saturating_add(1);
                st.flushed_rows = st.flushed_rows.saturating_add(batch.len() as u64);
            }
            enforce_storage_cap(&mut conn, db_path, max_db_bytes, &shared.stats);
        } else if target_flush > 0 {
            enforce_storage_cap(&mut conn, db_path, max_db_bytes, &shared.stats);
        }

        if let Ok(mut guard) = shared.queue.lock() {
            if guard.entries.is_empty() && target_flush > guard.flush_completed {
                guard.flush_completed = target_flush;
                shared.queue_cv.notify_all();
            }
            if should_exit && guard.entries.is_empty() {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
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
            let payload_json = serde_json::to_string(&rec.payload).map_err(|source| {
                LogStoreError::Json {
                    context: "encode log payload_json".into(),
                    source,
                }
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

fn run_incremental_vacuum_and_truncate(conn: &Connection) {
    // `PRAGMA incremental_vacuum` yields one row per freed page; step until SQLITE_DONE.
    let _ = conn.pragma_query(None, "incremental_vacuum", |_| Ok(()));
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    });
}

fn enforce_storage_cap(
    conn: &mut Connection,
    db_path: &Path,
    max_db_bytes: u64,
    stats: &Mutex<LogStoreStats>,
) {
    let mut footprint = measure_db_footprint(db_path);
    if footprint <= max_db_bytes {
        if let Ok(mut st) = stats.lock() {
            st.last_db_bytes = footprint;
        }
        return;
    }

    // First try reclaiming WAL + existing freelist pages before deleting any rows.
    run_incremental_vacuum_and_truncate(conn);
    footprint = measure_db_footprint(db_path);
    if footprint <= max_db_bytes {
        if let Ok(mut st) = stats.lock() {
            st.incremental_vacuum_runs = st.incremental_vacuum_runs.saturating_add(1);
            st.wal_truncate_runs = st.wal_truncate_runs.saturating_add(1);
            st.last_db_bytes = footprint;
        }
        return;
    }

    for pass in 0..MAX_COMPACTION_PASSES {
        let row_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))
            .unwrap_or(0);
        if row_count <= 0 {
            run_incremental_vacuum_and_truncate(conn);
            footprint = measure_db_footprint(db_path);
            if let Ok(mut st) = stats.lock() {
                st.incremental_vacuum_runs = st.incremental_vacuum_runs.saturating_add(1);
                st.wal_truncate_runs = st.wal_truncate_runs.saturating_add(1);
                st.last_db_bytes = footprint;
            }
            break;
        }

        // Escalate prune fraction across passes so large spikes converge rapidly.
        let divisor = if pass < 3 { 4 } else { 2 };
        let delete_count = (row_count / divisor).max(1);
        let cutoff_seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM logs ORDER BY seq ASC LIMIT 1 OFFSET ?1",
                [delete_count - 1],
                |r| r.get(0),
            )
            .ok();

        let mut deleted_rows = 0u64;
        if let Some(cutoff) = cutoff_seq {
            if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                if let Ok(n) = tx.execute("DELETE FROM logs WHERE seq <= ?1", [cutoff]) {
                    deleted_rows = n as u64;
                }
                let _ = tx.execute("INSERT INTO logs_fts(logs_fts) VALUES('optimize')", []);
                let _ = tx.commit();
            }
        }

        // Autocommit mode: step all freelist pages via incremental_vacuum, then truncate WAL.
        run_incremental_vacuum_and_truncate(conn);

        footprint = measure_db_footprint(db_path);
        if let Ok(mut st) = stats.lock() {
            st.pruned_rows = st.pruned_rows.saturating_add(deleted_rows);
            st.fts_optimize_runs = st.fts_optimize_runs.saturating_add(1);
            st.incremental_vacuum_runs = st.incremental_vacuum_runs.saturating_add(1);
            st.wal_truncate_runs = st.wal_truncate_runs.saturating_add(1);
            st.last_db_bytes = footprint;
        }
        if footprint <= max_db_bytes {
            break;
        }
    }
}

fn measure_db_footprint(db_path: &Path) -> u64 {
    let main_len = fs::metadata(db_path).map_or(0, |m| m.len());
    let wal_len = fs::metadata(wal_path(db_path)).map_or(0, |m| m.len());
    main_len.saturating_add(wal_len)
}

/// Formats a user search query safely for SQLite FTS5 `MATCH`, quoting hyphenated/dotted tokens
/// (such as `cap-entry-399`) so FTS5 does not interpret `-` as the `NOT` operator.
fn format_fts5_query(raw: &str) -> String {
    let mut tokens = Vec::new();
    for part in raw.split_whitespace() {
        let is_safe_unquoted = matches!(part, "AND" | "OR" | "NOT")
            || (part.starts_with('"') && part.ends_with('"') && part.len() >= 2)
            || part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'*');
        if is_safe_unquoted {
            tokens.push(part.to_owned());
        } else {
            let escaped = part.replace('"', "\"\"");
            tokens.push(format!("\"{escaped}\""));
        }
    }
    if tokens.is_empty() {
        "\"\"".to_owned()
    } else {
        tokens.join(" ")
    }
}

/// Strips ANSI escapes and scrubs secrets inline while keeping surrounding prose searchable,
/// with `owo_ctl::redact_fields` as a final fail-closed backstop.
fn scrub_text(input: &str) -> String {
    let clean = strip_ansi(input);
    if clean.contains("-----BEGIN ") {
        return REDACTED.to_owned();
    }

    let mut out = String::with_capacity(clean.len());
    let mut first = true;
    let mut prev_was_bearer = false;

    for token in clean.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;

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

        if is_secret_token(token) {
            out.push_str(REDACTED);
        } else {
            out.push_str(token);
        }
    }

    // Fail-closed backstop using `owo_ctl::redact_fields`.
    let mut probe = Map::with_capacity(1);
    probe.insert("v".to_owned(), Value::String(out.clone()));
    let checked = redact_fields(probe);
    if checked.get("v").and_then(Value::as_str) == Some(REDACTED) {
        REDACTED.to_owned()
    } else {
        out
    }
}

fn is_secret_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']'));
    const TOKEN_PREFIXES: &[&str] = &[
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
    ];
    if TOKEN_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("sk-") {
        if rest.len() >= 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return true;
        }
    }
    // Delegate AWS AKIA, JWT, and URL user:pass@ checks to `owo_ctl::redact_fields`.
    let mut probe = Map::with_capacity(1);
    probe.insert("v".to_owned(), Value::String(trimmed.to_owned()));
    let checked = redact_fields(probe);
    checked.get("v").and_then(Value::as_str) == Some(REDACTED)
}

/// Recursively strips ANSI escapes and scrubs sensitive keys/values from a JSON payload.
fn scrub_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let redacted = redact_fields(map);
            Value::Object(
                redacted
                    .into_iter()
                    .map(|(k, v)| (k, scrub_value(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_value).collect()),
        Value::String(s) => Value::String(scrub_text(&s)),
        other => other,
    }
}
