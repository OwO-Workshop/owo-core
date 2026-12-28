//! Offline rollback refreshes `<db>.lkg` without linking `rusqlite`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use owo_cli::lifecycle::{
    execute_offline_rollback, read_sqlite_header_user_version, write_db_versions_file,
    DbVersionRecord, RollbackOptions, DB_VERSIONS_FILENAME,
};

fn write_header(path: &Path, version: u32, tag: &[u8]) -> Result<(), String> {
    let mut bytes = vec![0u8; 100];
    bytes[..16].copy_from_slice(b"SQLite format 3\0");
    bytes[60..64].copy_from_slice(&version.to_be_bytes());
    let end = 64 + tag.len().min(36);
    bytes[64..end].copy_from_slice(&tag[..end - 64]);
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    Ok(())
}

#[test]
fn offline_rollback_refreshes_lkg_to_restored_version() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "owo-rollback-lkg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let db_dir = root.join("global").join("db");
    fs::create_dir_all(&db_dir).map_err(|e| e.to_string())?;
    let db = db_dir.join("owo.db");
    let bak = db_dir.join("owo.db.pre-v2.bak");
    let lkg = db_dir.join("owo.db.lkg");
    write_header(&db, 2, b"live-v2")?;
    write_header(&bak, 1, b"bak-v1")?;
    write_header(&lkg, 2, b"stale-lkg-v2")?;
    let mut ledger = BTreeMap::new();
    ledger.insert(
        "owo.db".to_owned(),
        DbVersionRecord {
            user_version: 2,
            pre_migration_backup: Some("owo.db.pre-v2.bak".to_owned()),
            updated_ts_ms: 1,
            extra: serde_json::Map::new(),
        },
    );
    write_db_versions_file(&db_dir.join(DB_VERSIONS_FILENAME), &ledger)
        .map_err(|e| e.to_string())?;
    execute_offline_rollback(
        &root,
        &RollbackOptions {
            to_release: None,
            db_dir: Some(db_dir.clone()),
            dry_run: false,
        },
    )
    .map_err(|e| e.to_string())?;
    if read_sqlite_header_user_version(&db).map_err(|e| e.to_string())? != 1 {
        return Err("rollback must restore v1".into());
    }
    if read_sqlite_header_user_version(&lkg).map_err(|e| e.to_string())? != 1 {
        return Err("rollback must refresh .lkg to restored v1".into());
    }
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
