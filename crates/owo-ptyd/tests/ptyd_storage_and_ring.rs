//! Storage hardening, pre-migration `.pre-v<N>.bak`, safe-ungroup folder deletion,
//! `4 MiB` / `5,000`-line scrollback ring bounds, and `owo-component.json` tests.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::ErrorCode;
use owo_ptyd::{
    DB_VERSIONS_FILENAME, DEFAULT_MAX_RING_BYTES, DEFAULT_MAX_RING_LINES, DbError,
    DbVersionRecord, Migration, NewSessionRecord, PTYD_DB_SCHEMA_VERSION, PtydStore,
    ScrollbackRing, build_ability_manifest, pre_migration_backup_path, ptyd_db_migrations,
    read_sqlite_header_user_version, recover_from_lkg, redact_log_chunk,
    restore_pre_migration_backup,
};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = std::env::temp_dir().join(format!("owo-ptyd-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn ptyd_db_enforces_0600_wal_fullfsync_migrations_bak_and_rollback() -> TestResult {
    let dir = ScratchDir::new("db-mig")?;
    let db_path = dir.path().join("ptyd.db");

    // 1. Fresh genesis open enforces 0600, WAL, fullfsync=ON, header user_version=PTYD_DB_SCHEMA_VERSION, db-versions.json.
    let (store_cur, out_cur) = PtydStore::open(&db_path)?;
    assert_eq!(out_cur.previous_version, 0);
    assert_eq!(out_cur.current_version, PTYD_DB_SCHEMA_VERSION);
    assert_eq!(out_cur.applied_versions, vec![1, 2, 3, 4]);
    assert!(out_cur.pre_migration_backup.is_none());
    assert!(out_cur.lkg_path.as_ref().is_some_and(|p| p.exists()));

    let db_mode = fs::symlink_metadata(&db_path)?.permissions().mode() & 0o777;
    assert_eq!(db_mode, 0o600, "ptyd.db must be 0600");

    let journal: String =
        store_cur
            .connection()
            .pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    assert!(journal.eq_ignore_ascii_case("wal"));
    let fullfsync: i64 =
        store_cur
            .connection()
            .pragma_query_value(None, "fullfsync", |r| r.get(0))?;
    assert_eq!(fullfsync, 1, "fullfsync must be ON");
    assert_eq!(
        read_sqlite_header_user_version(&db_path)?,
        PTYD_DB_SCHEMA_VERSION
    );

    let folder = store_cur.create_folder("f-work", "Work", 1)?;
    assert_eq!(folder.name, "Work");
    drop(store_cur);

    // 2. Upgrade current -> next creates 0600 VACUUM INTO .pre-v<next>.bak & updates db-versions.json.
    let next_ver = PTYD_DB_SCHEMA_VERSION + 1;
    let mut next_migrations = ptyd_db_migrations().to_vec();
    next_migrations.push(Migration {
        version: next_ver,
        name: "add_session_notes_col",
        sql: "ALTER TABLE sessions ADD COLUMN notes TEXT;",
    });
    let (store_next, out_next) = PtydStore::open_with_migrations(&db_path, &next_migrations)?;
    assert_eq!(out_next.previous_version, PTYD_DB_SCHEMA_VERSION);
    assert_eq!(out_next.current_version, next_ver);
    assert_eq!(out_next.applied_versions, vec![next_ver]);

    let expected_bak = pre_migration_backup_path(&db_path, next_ver);
    assert_eq!(
        out_next.pre_migration_backup.as_deref(),
        Some(expected_bak.as_path())
    );
    assert!(expected_bak.exists());
    let bak_mode = fs::symlink_metadata(&expected_bak)?.permissions().mode() & 0o777;
    assert_eq!(bak_mode, 0o600, "pre-migration .bak must be 0600");
    assert_eq!(
        read_sqlite_header_user_version(&expected_bak)?,
        PTYD_DB_SCHEMA_VERSION
    );
    assert_eq!(read_sqlite_header_user_version(&db_path)?, next_ver);

    let versions_path = dir.path().join(DB_VERSIONS_FILENAME);
    let versions_mode = fs::symlink_metadata(&versions_path)?.permissions().mode() & 0o777;
    assert_eq!(versions_mode, 0o600, "db-versions.json must be 0600");
    let ledger: BTreeMap<String, DbVersionRecord> =
        serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    let rec = ledger.get("ptyd.db").ok_or("missing ptyd.db entry")?;
    assert_eq!(rec.user_version, next_ver);
    assert_eq!(
        rec.pre_migration_backup.as_deref(),
        Some(format!("ptyd.db.pre-v{next_ver}.bak").as_str())
    );
    drop(store_next);

    // 3. Opening a newer DB with an older binary MUST fail closed with SchemaDowngrade.
    let downgrade_err = PtydStore::open(&db_path)
        .err()
        .ok_or("expected SchemaDowngrade when current binary opens next_ver DB")?;
    assert!(matches!(
        downgrade_err,
        DbError::SchemaDowngrade {
            current_version,
            supported_version,
            ..
        } if current_version == next_ver && supported_version == PTYD_DB_SCHEMA_VERSION
    ));
    assert_eq!(downgrade_err.error_code(), ErrorCode::UnsupportedVersion);

    // 4. Restore pre-migration backup and verify data, header, and refreshed `.lkg`.
    let restored = restore_pre_migration_backup(&db_path, next_ver)?;
    assert_eq!(restored.restored_version, PTYD_DB_SCHEMA_VERSION);
    assert_eq!(
        read_sqlite_header_user_version(&db_path)?,
        PTYD_DB_SCHEMA_VERSION
    );
    let (reopened, _) = PtydStore::open(&db_path)?;
    assert_eq!(reopened.list_folders()?.len(), 1);
    drop(reopened);

    // 5. Corrupt ptyd.db and verify .lkg recovery quarantines bad file and restores current DB
    // (NOT stale next_ver, so a rolled-back binary can reopen without SchemaDowngrade).
    fs::write(&db_path, b"not-a-valid-sqlite-database")?;
    let lkg_report = recover_from_lkg(&db_path)?;
    assert_eq!(lkg_report.restored_version, PTYD_DB_SCHEMA_VERSION);
    assert!(lkg_report.quarantine_path.as_ref().is_some_and(|p| p.exists()));
    let (after_lkg, _) = PtydStore::open(&db_path)?;
    assert_eq!(after_lkg.list_folders()?.len(), 1);
    drop(after_lkg);

    // 5b. Verify real v1 -> v3 upgrade creates .pre-v3.bak and preserves legacy rows.
    let v1_path = dir.path().join("legacy-v1.db");
    let (v1_store, v1_out) = PtydStore::open_with_migrations(&v1_path, &ptyd_db_migrations()[..1])?;
    assert_eq!(v1_out.current_version, 1);
    v1_store.connection().execute(
        "INSERT INTO sessions (
            session_id, title, host_id, transport, command, cols, rows, status,
            scrollback, created_ts_ms, updated_ts_ms
         ) VALUES ('legacy-1', 'Legacy', 'local', 'local', '/bin/sh -l', 80, 24, 'running', x'', 1, 1)",
        [],
    )?;
    drop(v1_store);
    let (upgraded, up_out) = PtydStore::open(&v1_path)?;
    assert_eq!(up_out.previous_version, 1);
    assert_eq!(up_out.current_version, 4);
    assert_eq!(up_out.applied_versions, vec![2, 3, 4]);
    assert!(pre_migration_backup_path(&v1_path, 4).exists());
    let legacy = upgraded
        .get_session("legacy-1")?
        .ok_or("legacy session missing after v1->v3 migration")?;
    assert_eq!(legacy.command, "/bin/sh -l");
    assert_eq!(legacy.ssh_target, None);
    assert_eq!(legacy.program, None);
    assert_eq!(legacy.args, None);
    assert_eq!(legacy.agent_kind, None);
    assert!(legacy.auth_bindings.is_empty());
    drop(upgraded);

    // 5c. Verify real v2 -> v3 upgrade creates 0600 .pre-v3.bak, updates db-versions.json,
    // preserves legacy provider/auth_profile, persists agent_kind + auth_bindings_json, and rolls back cleanly.
    let v2_path = dir.path().join("legacy-v2.db");
    let (v2_store, v2_out) = PtydStore::open_with_migrations(&v2_path, &ptyd_db_migrations()[..2])?;
    assert_eq!(v2_out.current_version, 2);
    v2_store.connection().execute(
        "INSERT INTO sessions (
            session_id, title, host_id, transport, command, cols, rows, provider, auth_profile,
            status, scrollback, created_ts_ms, updated_ts_ms, ssh_target, program, args_json
         ) VALUES ('legacy-v2', 'Claude Work', 'local', 'local', 'claude', 120, 40, 'claude', 'work',
            'running', x'', 10, 10, NULL, 'claude', '[]')",
        [],
    )?;
    drop(v2_store);
    let (v3_store, v3_out) = PtydStore::open(&v2_path)?;
    assert_eq!(v3_out.previous_version, 2);
    assert_eq!(v3_out.current_version, 4);
    assert_eq!(v3_out.applied_versions, vec![3, 4]);
    let bak_v3 = pre_migration_backup_path(&v2_path, 4);
    assert_eq!(v3_out.pre_migration_backup.as_deref(), Some(bak_v3.as_path()));
    assert!(bak_v3.exists());
    assert_eq!(fs::symlink_metadata(&bak_v3)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak_v3)?, 2);
    assert_eq!(read_sqlite_header_user_version(&v2_path)?, 4);
    let ledger_v3: BTreeMap<String, DbVersionRecord> =
        serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    let rec_v3 = ledger_v3
        .get("legacy-v2.db")
        .ok_or("missing legacy-v2.db entry in db-versions.json after v2->v3")?;
    assert_eq!(rec_v3.user_version, 4);
    assert_eq!(
        rec_v3.pre_migration_backup.as_deref(),
        Some("legacy-v2.db.pre-v4.bak")
    );
    let v2_row = v3_store
        .get_session("legacy-v2")?
        .ok_or("legacy-v2 session missing after v2->v3 upgrade")?;
    assert_eq!(v2_row.provider.as_deref(), Some("claude"));
    assert_eq!(v2_row.auth_profile.as_deref(), Some("work"));
    assert_eq!(v2_row.agent_kind, None);
    assert!(v2_row.auth_bindings.is_empty());

    let pi_row = v3_store.create_session(&NewSessionRecord {
        session_id: "pi-multi".into(),
        title: "Pi Multi".into(),
        folder_id: None,
        host_id: "local".into(),
        transport: "local".into(),
        command: "pi".into(),
        cwd: None,
        cols: 120,
        rows: 40,
        provider: None,
        auth_profile: None,
        agent_kind: Some("pi".into()),
        auth_bindings: vec![
            owo_ptyd::AuthBinding {
                provider: "anthropic".into(),
                profile: Some("work".into()),
            },
            owo_ptyd::AuthBinding {
                provider: "openai".into(),
                profile: None,
            },
        ],
        ssh_target: None,
        program: Some("pi".into()),
        args: Some(Vec::new()),
        session_role: "primary".into(),
        context_key: None,
        context_agent: None,
        context_effort: None,
    })?;
    assert_eq!(pi_row.agent_kind.as_deref(), Some("pi"));
    assert_eq!(pi_row.auth_bindings.len(), 2);
    let fetched_pi = v3_store
        .get_session("pi-multi")?
        .ok_or("pi-multi missing")?;
    assert_eq!(fetched_pi.agent_kind.as_deref(), Some("pi"));
    assert_eq!(fetched_pi.auth_bindings, pi_row.auth_bindings);
    drop(v3_store);

    // Roll back v4 -> v2 using .pre-v4.bak and verify v2 schema, db-versions.json, & legacy row intact.
    let rb = restore_pre_migration_backup(&v2_path, 4)?;
    assert_eq!(rb.restored_version, 2);
    assert_eq!(read_sqlite_header_user_version(&v2_path)?, 2);
    let ledger_rb: BTreeMap<String, DbVersionRecord> =
        serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    let rec_rb = ledger_rb
        .get("legacy-v2.db")
        .ok_or("missing legacy-v2.db entry in db-versions.json after rollback")?;
    assert_eq!(rec_rb.user_version, 2);
    assert_eq!(rec_rb.pre_migration_backup, None);
    let (reopened_v2, _) = PtydStore::open_with_migrations(&v2_path, &ptyd_db_migrations()[..2])?;
    let rb_provider: Option<String> = reopened_v2.connection().query_row(
        "SELECT provider FROM sessions WHERE session_id = 'legacy-v2'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(rb_provider.as_deref(), Some("claude"));
    drop(reopened_v2);

    // 6. Symlink refusal on DB path.
    let real_target = dir.path().join("target.db");
    fs::write(&real_target, b"dummy")?;
    let link_path = dir.path().join("symlink.db");
    symlink(&real_target, &link_path)?;
    let sym_err = PtydStore::open(&link_path)
        .err()
        .ok_or("expected SymlinkRefused")?;
    assert!(matches!(sym_err, DbError::SymlinkRefused(_)));
    assert_eq!(sym_err.error_code(), ErrorCode::Unauthorized);

    Ok(())
}

#[test]
fn folders_inline_rename_and_safe_ungroup_deletion_preserve_sessions() -> TestResult {
    let dir = ScratchDir::new("folders")?;
    let db_path = dir.path().join("ptyd.db");
    let (mut store, _) = PtydStore::open(&db_path)?;

    let f = store.create_folder("grp-1", "Backend", 0)?;
    assert_eq!(f.name, "Backend");
    let f_renamed = store.rename_folder("grp-1", "Core Services")?;
    assert_eq!(f_renamed.name, "Core Services");

    // Create two sessions inside the folder and one unfiled session.
    let s1 = store.create_session(&NewSessionRecord {
        session_id: "s-1".into(),
        title: "api".into(),
        folder_id: Some("grp-1".into()),
        host_id: "local".into(),
        transport: "local".into(),
        command: "/bin/sh".into(),
        cwd: None,
        cols: 120,
        rows: 40,
        provider: Some("claude".into()),
        auth_profile: Some("work".into()),
        agent_kind: None,
        auth_bindings: Vec::new(),
        ssh_target: None,
        program: Some("/bin/sh".into()),
        args: Some(Vec::new()),
        session_role: "primary".into(),
        context_key: None,
        context_agent: None,
        context_effort: None,
    })?;
    let s2 = store.create_session(&NewSessionRecord {
        session_id: "s-2".into(),
        title: "worker".into(),
        folder_id: Some("grp-1".into()),
        host_id: "mini".into(),
        transport: "ssh".into(),
        command: "ssh mini".into(),
        cwd: None,
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        ssh_target: Some("dev@mini".into()),
        program: Some("ssh".into()),
        args: Some(vec!["dev@mini".into()]),
        session_role: "primary".into(),
        context_key: None,
        context_agent: None,
        context_effort: None,
    })?;
    let _s3 = store.create_session(&NewSessionRecord {
        session_id: "s-3".into(),
        title: "scratch".into(),
        folder_id: None,
        host_id: "local".into(),
        transport: "local".into(),
        command: "/bin/sh".into(),
        cwd: None,
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: Vec::new(),
        ssh_target: None,
        program: Some("/bin/sh".into()),
        args: Some(Vec::new()),
        session_role: "primary".into(),
        context_key: None,
        context_agent: None,
        context_effort: None,
    })?;
    assert_eq!(s1.folder_id.as_deref(), Some("grp-1"));
    assert_eq!(s2.folder_id.as_deref(), Some("grp-1"));

    // Inline session rename.
    let s1_renamed = store.rename_session("s-1", "api-gateway")?;
    assert_eq!(s1_renamed.title, "api-gateway");
    assert!(store.rename_session("s-1", "   ").is_err());

    // Safe-ungroup folder deletion: folder is removed, BOTH child sessions survive with folder_id=None.
    let report = store.delete_folder_safe_ungroup("grp-1")?;
    assert!(report.deleted);
    assert_eq!(report.ungrouped_session_ids, vec!["s-1", "s-2"]);
    assert!(store.get_folder("grp-1")?.is_none());

    let all_sessions = store.list_sessions()?;
    assert_eq!(all_sessions.len(), 3, "safe-ungroup MUST NOT destroy sessions");
    for s in &all_sessions {
        assert_eq!(s.folder_id, None);
    }
    let persisted_s1 = store
        .get_session("s-1")?
        .ok_or("s-1 should still exist after folder delete")?;
    assert_eq!(persisted_s1.title, "api-gateway");

    Ok(())
}

#[test]
fn scrollback_ring_enforces_4mib_byte_cap_5000_line_cap_and_redaction() {
    assert_eq!(DEFAULT_MAX_RING_BYTES, 4 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_RING_LINES, 5_000);

    // 1. Line cap (5,000 lines): push 5,250 lines -> oldest 250 evicted cleanly.
    let mut line_ring = ScrollbackRing::default();
    for i in 0..5_250usize {
        line_ring.push(format!("line-{i:04}\n").as_bytes());
    }
    assert_eq!(line_ring.len_lines(), 5_000);
    assert_eq!(line_ring.evicted_lines(), 250);
    let snap = String::from_utf8_lossy(&line_ring.snapshot_bytes()).into_owned();
    assert!(snap.starts_with("line-0250\n"));
    assert!(snap.ends_with("line-5249\n"));
    let tail2 = String::from_utf8_lossy(&line_ring.tail_lines(2)).into_owned();
    assert_eq!(tail2, "line-5248\nline-5249\n");

    // 2. Byte cap (4 MiB): push 5 MiB in 64 KiB lines -> retained <= 4 MiB, oldest evicted.
    let mut byte_ring = ScrollbackRing::default();
    let chunk_size = 64 * 1024;
    let total_chunks = 80usize; // 5 MiB total
    for idx in 0..total_chunks {
        let mut line = vec![b'A' + (idx % 26) as u8; chunk_size - 1];
        line.push(b'\n');
        byte_ring.push(&line);
    }
    assert!(byte_ring.len_bytes() <= DEFAULT_MAX_RING_BYTES);
    assert_eq!(byte_ring.len_bytes(), DEFAULT_MAX_RING_BYTES);
    assert!(byte_ring.evicted_bytes() >= 1024 * 1024);

    // 3. Partial-chunk coalescing + single line exceeding max_bytes.
    let mut small = ScrollbackRing::new(16, 10);
    small.push(b"hel");
    small.push(b"lo\n");
    assert_eq!(small.len_lines(), 1);
    assert_eq!(small.snapshot_bytes(), b"hello\n");

    small.push(b"0123456789abcdefghij"); // 20 bytes > 16-byte max_bytes
    assert_eq!(small.len_bytes(), 16);
    assert_eq!(small.snapshot_bytes(), b"456789abcdefghij");

    // 4. Edge secret redaction for owo-log including multi-byte UTF-8 box-drawing chars
    // (regression: must never panic on non-char-boundary byte offsets).
    let raw = "───\x1b[32m export OPENAI=sk-proj1234567890abcdef auth='Bearer eyJhbGciOiJIUzI1NiJ9.payload' gh=ghp_1234567890abcdef\x1b[0m".as_bytes();
    let redacted = redact_log_chunk(raw);
    assert!(!redacted.contains("sk-proj1234567890abcdef"));
    assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(!redacted.contains("ghp_1234567890abcdef"));
    assert!(redacted.contains("───"));
    assert!(redacted.contains("Bearer [REDACTED]"));
    assert!(redacted.contains("[REDACTED]"));

    // 5. Dense newline burst (100k newlines) stays strictly bounded at max_lines.
    let mut dense = ScrollbackRing::new(DEFAULT_MAX_RING_BYTES, 5_000);
    dense.push(&vec![b'\n'; 100_000]);
    assert_eq!(dense.len_lines(), 5_000);
    assert_eq!(dense.len_bytes(), 5_000);
    assert!(dense.evicted_lines() >= 95_000);
}

#[test]
fn component_manifest_and_ability_manifest_are_v2_compliant() -> TestResult {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let parsed: Value = serde_json::from_str(&raw)?;
    assert_eq!(parsed.get("schema_version").and_then(Value::as_u64), Some(2));
    assert_eq!(parsed.get("service_id").and_then(Value::as_str), Some("ptyd"));
    assert_eq!(
        parsed.get("display_name").and_then(Value::as_str),
        Some("OwO PTY Host")
    );
    assert!(parsed.get("direct_socket_path").is_none());
    assert!(parsed.get("unix_path").is_none());
    assert_eq!(
        parsed
            .pointer("/storage/sqlite_dbs/0/rel_path")
            .and_then(Value::as_str),
        Some("ptyd.db")
    );

    let abilities = build_ability_manifest();
    abilities.validate()?;
    assert!(abilities.commands.len() >= 15);
    assert!(
        abilities
            .commands
            .iter()
            .all(|c| c.input_schema.get("type").and_then(Value::as_str) == Some("object")),
        "every AbilityManifest command must declare JSON Schema input_schema for MCP parity"
    );
    Ok(())
}
