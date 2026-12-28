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
