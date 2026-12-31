//! Lifecycle counterexamples for shared `owo-sqlite`.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use owo_sqlite::{
    apply_migrations, lkg_path, open_hardened_connection, read_sqlite_header_user_version,
    recover_from_lkg, restore_pre_migration_backup, DbOpenOptions, HardenedDb, Migration,
    SqliteError,
};
use rusqlite::Connection;

fn temp_db(tag: &str) -> Result<(PathBuf, PathBuf), String> {
    let dir = std::env::temp_dir().join(format!(
        "owo-sqlite-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok((dir.join("app.db"), dir))
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "v1",
        sql: "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);",
    },
    Migration {
        version: 2,
        name: "v2",
        sql: "ALTER TABLE items ADD COLUMN note TEXT;",
    },
];

fn insert_row(conn: &Connection, name: &str) -> Result<(), String> {
    conn.execute("INSERT INTO items (name) VALUES (?1)", [name])
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn names(path: &Path) -> Result<Vec<String>, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT name FROM items ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[test]
fn rollback_return_trip_keeps_post_rollback_writes() -> Result<(), String> {
    let (db, dir) = temp_db("return-trip")?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, &MIGRATIONS[..1]).map_err(|e| e.to_string())?;
        insert_row(&conn, "A")?;
    }
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, MIGRATIONS).map_err(|e| e.to_string())?;
    }
    restore_pre_migration_backup(&db, 2).map_err(|e| e.to_string())?;
    {
        let conn = Connection::open(&db).map_err(|e| e.to_string())?;
        insert_row(&conn, "B")?;
    }
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, MIGRATIONS).map_err(|e| e.to_string())?;
    }
    restore_pre_migration_backup(&db, 2).map_err(|e| e.to_string())?;
    if read_sqlite_header_user_version(&db).map_err(|e| e.to_string())? != 1 {
        return Err("restored header must be v1".into());
    }
    let got = names(&db)?;
    if got != ["A", "B"] {
        return Err(format!("return-trip lost writes: {got:?}"));
    }
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn rollback_refreshes_lkg() -> Result<(), String> {
    let (db, dir) = temp_db("lkg")?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, &MIGRATIONS[..1]).map_err(|e| e.to_string())?;
        insert_row(&conn, "A")?;
        apply_migrations(&mut conn, &db, MIGRATIONS).map_err(|e| e.to_string())?;
    }
    restore_pre_migration_backup(&db, 2).map_err(|e| e.to_string())?;
    if read_sqlite_header_user_version(&lkg_path(&db)).map_err(|e| e.to_string())? != 1 {
        return Err("lkg must refresh to restored v1".into());
    }
    fs::write(&db, b"CORRUPT").map_err(|e| e.to_string())?;
    recover_from_lkg(&db).map_err(|e| e.to_string())?;
    if read_sqlite_header_user_version(&db).map_err(|e| e.to_string())? != 1 {
        return Err("recover_from_lkg must restore v1, not a stale v2 lkg".into());
    }
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn second_writer_fails_closed() -> Result<(), String> {
    let (db, dir) = temp_db("flock")?;
    let first = HardenedDb::open(&db, DbOpenOptions::primary()).map_err(|e| e.to_string())?;
    match HardenedDb::open(&db, DbOpenOptions::primary()) {
        Err(SqliteError::WriterLocked { .. }) => {}
        Ok(_) => return Err("second writer must fail closed".into()),
        Err(other) => return Err(format!("second writer must fail closed, got {other}")),
    }
    drop(first);
    HardenedDb::open(&db, DbOpenOptions::primary()).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn symlink_open_fails_closed() -> Result<(), String> {
    let (db, dir) = temp_db("symlink")?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, &MIGRATIONS[..1]).map_err(|e| e.to_string())?;
    }
    let link = dir.join("link.db");
    symlink(&db, &link).map_err(|e| e.to_string())?;
    match open_hardened_connection(&link, DbOpenOptions::primary_unlocked()) {
        Err(SqliteError::SymlinkRefused(_)) => {}
        Ok(_) => return Err("symlink open must fail closed".into()),
        Err(other) => return Err(format!("symlink open must fail closed, got {other}")),
    }
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn group_world_writable_dir_and_file_fail_closed() -> Result<(), String> {
    let (db, dir) = temp_db("insecure-mode")?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, &MIGRATIONS[..1]).map_err(|e| e.to_string())?;
    }

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).map_err(|e| e.to_string())?;
    match open_hardened_connection(&db, DbOpenOptions::primary_unlocked()) {
        Err(SqliteError::InsecurePermissions { mode, reason, .. })
            if (mode & 0o777) == 0o777 && reason.contains("chmod 0700") => {}
        Ok(_) => return Err("group/world-writable parent dir must fail closed".into()),
        Err(other) => {
            return Err(format!(
                "group/world-writable parent dir must fail closed, got {other}"
            ))
        }
    }
    let after_dir = fs::symlink_metadata(&dir)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o777;
    if after_dir != 0o777 {
        return Err("parent dir mode must remain untouched on fail-closed".into());
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;

    fs::set_permissions(&db, fs::Permissions::from_mode(0o666)).map_err(|e| e.to_string())?;
    match open_hardened_connection(&db, DbOpenOptions::primary_unlocked()) {
        Err(SqliteError::InsecurePermissions { mode, reason, .. })
            if (mode & 0o777) == 0o666 && reason.contains("chmod 0600") => {}
        Ok(_) => return Err("group/world-writable DB file must fail closed".into()),
        Err(other) => {
            return Err(format!(
                "group/world-writable DB file must fail closed, got {other}"
            ))
        }
    }
    let after_file = fs::symlink_metadata(&db)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o777;
    if after_file != 0o666 {
        return Err("DB file mode must remain untouched on fail-closed".into());
    }

    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn db_versions_json_preserves_unknown_extra_fields_and_fails_closed_on_tampered_ledger()
-> Result<(), String> {
    let (db, dir) = temp_db("extra-fields")?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, &MIGRATIONS[..1]).map_err(|e| e.to_string())?;
    }

    let versions_path = dir.join(owo_sqlite::DB_VERSIONS_FILENAME);
    let seeded = r#"{
  "app.db": {
    "user_version": 1,
    "updated_ts_ms": 100,
    "future_owner": "v9",
    "future_meta": {"tier": "forward"}
  },
  "sibling.db": {
    "user_version": 4,
    "updated_ts_ms": 200,
    "custom_key": "keep-me"
  }
}"#;
    fs::write(&versions_path, seeded).map_err(|e| e.to_string())?;
    fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;

    // Tampered 0664/0666 db-versions.json must fail closed BEFORE apply_migrations mutates schema!
    for bad_mode in [0o664_u32, 0o666_u32] {
        fs::set_permissions(&versions_path, fs::Permissions::from_mode(bad_mode))
            .map_err(|e| e.to_string())?;
        {
            let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
                .map_err(|e| e.to_string())?;
            match apply_migrations(&mut conn, &db, MIGRATIONS) {
                Err(SqliteError::InsecurePermissions { path, mode, .. })
                    if path == versions_path && (mode & 0o777) == bad_mode => {}
                other => {
                    return Err(format!(
                        "tampered {bad_mode:04o} db-versions.json must fail apply_migrations before upgrade, got {other:?}"
                    ));
                }
            }
        }
        let ver_after_refusal =
            read_sqlite_header_user_version(&db).map_err(|e| e.to_string())?;
        if ver_after_refusal != 1 {
            return Err(format!(
                "apply_migrations mutated DB to v{ver_after_refusal} despite tampered ledger (split-brain)"
            ));
        }
        let mode_after = fs::symlink_metadata(&versions_path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o7777;
        if mode_after != bad_mode {
            return Err(format!(
                "fail-closed must not chmod ledger, got {mode_after:04o}"
            ));
        }
    }

    // Nearest valid passing neighbor: 0644 ledger auto-tightens to 0600 and migration succeeds.
    fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o644))
        .map_err(|e| e.to_string())?;
    {
        let mut conn = open_hardened_connection(&db, DbOpenOptions::primary_unlocked())
            .map_err(|e| e.to_string())?;
        apply_migrations(&mut conn, &db, MIGRATIONS).map_err(|e| e.to_string())?;
    }
    let ledger_mode = fs::symlink_metadata(&versions_path)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o7777;
    if ledger_mode != 0o600 {
        return Err(format!(
            "0644 ledger must auto-tighten to 0600, got {ledger_mode:04o}"
        ));
    }

    let raw_after_mig = fs::read_to_string(&versions_path).map_err(|e| e.to_string())?;
    let parsed: std::collections::BTreeMap<String, owo_sqlite::DbVersionRecord> =
        serde_json::from_str(&raw_after_mig).map_err(|e| e.to_string())?;
    let app = parsed
        .get("app.db")
        .ok_or_else(|| "missing app.db entry after migration".to_owned())?;
    if app.user_version != 2 {
        return Err(format!("expected v2, got {}", app.user_version));
    }
    if app.extra.get("future_owner") != Some(&serde_json::Value::String("v9".into())) {
        return Err(format!(
            "migration wiped extra.future_owner: {:?}",
            app.extra
        ));
    }
    if app.extra.get("future_meta") != Some(&serde_json::json!({"tier": "forward"})) {
        return Err(format!("migration wiped extra.future_meta: {:?}", app.extra));
    }
    let sibling = parsed
        .get("sibling.db")
        .ok_or_else(|| "missing sibling.db entry".to_owned())?;
    if sibling.extra.get("custom_key") != Some(&serde_json::Value::String("keep-me".into())) {
        return Err(format!("migration wiped sibling extra: {:?}", sibling.extra));
    }

    // Tampered 0666 db-versions.json BEFORE rollback from v2 must fail closed without overwriting v2 DB!
    fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o666))
        .map_err(|e| e.to_string())?;
    match restore_pre_migration_backup(&db, 2) {
        Err(SqliteError::InsecurePermissions { path, mode, .. })
            if path == versions_path && (mode & 0o777) == 0o666 => {}
        other => {
            return Err(format!(
                "tampered 0666 db-versions.json must fail rollback preflight, got {other:?}"
            ));
        }
    }
    if read_sqlite_header_user_version(&db).map_err(|e| e.to_string())? != 2 {
        return Err("rollback preflight failure must leave live v2 DB untouched".into());
    }
    let mode_after_rb_refusal = fs::symlink_metadata(&versions_path)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o7777;
    if mode_after_rb_refusal != 0o666 {
        return Err(format!(
            "fail-closed rollback must not chmod ledger, got {mode_after_rb_refusal:04o}"
        ));
    }

    // Restore 0600 ledger and verify rollback succeeds and preserves unknown extra fields.
    fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    restore_pre_migration_backup(&db, 2).map_err(|e| e.to_string())?;
    let raw_after_rb = fs::read_to_string(&versions_path).map_err(|e| e.to_string())?;
    let parsed_rb: std::collections::BTreeMap<String, owo_sqlite::DbVersionRecord> =
        serde_json::from_str(&raw_after_rb).map_err(|e| e.to_string())?;
    let app_rb = parsed_rb
        .get("app.db")
        .ok_or_else(|| "missing app.db entry after rollback".to_owned())?;
    if app_rb.user_version != 1 {
        return Err(format!(
            "expected v1 after rollback, got {}",
            app_rb.user_version
        ));
    }
    if app_rb.extra.get("future_owner") != Some(&serde_json::Value::String("v9".into())) {
        return Err(format!(
            "rollback wiped extra.future_owner: {:?}",
            app_rb.extra
        ));
    }

    let _ = fs::remove_dir_all(dir);
    Ok(())
}
