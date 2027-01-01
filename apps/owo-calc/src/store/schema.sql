-- Canonical SQLite schema v1 for `~/.owo/products/calc/calc.db` (HardenedDb, WAL, 0600).
-- Managed tabs store canonical source_text + bounded tab_revisions (<= 25/tab, <= 4 MiB global).
-- LinkedRepo tabs keep disk as sole canonical source (zero tab_revisions copies).

CREATE TABLE IF NOT EXISTS workbooks (
    wb_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workbook_rev INTEGER NOT NULL DEFAULT 0,
    active_tab_id TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tabs (
    wb_id TEXT NOT NULL,
    tab_id TEXT NOT NULL,
    title TEXT NOT NULL,
    slug TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    backing_kind TEXT NOT NULL,
    linked_path TEXT,
    source_text TEXT NOT NULL,
    tab_rev INTEGER NOT NULL DEFAULT 0,
    eval_rev INTEGER NOT NULL DEFAULT 0,
    last_written_sha256 TEXT NOT NULL,
    sync_state TEXT NOT NULL DEFAULT 'synced',
    tombstoned_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (wb_id, tab_id),
    FOREIGN KEY (wb_id) REFERENCES workbooks(wb_id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_tabs_managed_slug
    ON tabs (wb_id, slug)
    WHERE backing_kind = 'managed' AND tombstoned_at_ms IS NULL;

CREATE TABLE IF NOT EXISTS tab_revisions (
    wb_id TEXT NOT NULL,
    tab_id TEXT NOT NULL,
    rev INTEGER NOT NULL,
    source_text TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (wb_id, tab_id, rev),
    FOREIGN KEY (wb_id, tab_id) REFERENCES tabs(wb_id, tab_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS idempotency_keys (
    caller_id TEXT NOT NULL,
    action TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    args_digest TEXT NOT NULL,
    outcome_kind TEXT NOT NULL,
    response_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (caller_id, action, idempotency_key)
);

CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expires_at
    ON idempotency_keys (expires_at_ms);
