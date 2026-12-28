//! `buddy.db` exclusive writer fence.

use std::fs;

use owo_buddyd::{BuddyDb, BuddyError, BUDDY_DB_FILENAME};

#[test]
fn second_buddy_db_writer_fails_closed() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "owo-buddy-lock-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db_path = dir.join(BUDDY_DB_FILENAME);
    let first = BuddyDb::open(&db_path).map_err(|e| e.to_string())?;
    match BuddyDb::open(&db_path) {
        Err(BuddyError::Conflict(_)) => {}
        Ok(_) => return Err("second buddy.db writer must fail closed".into()),
        Err(other) => return Err(format!("second writer must fail closed, got {other}")),
    }
    BuddyDb::open_readonly(&db_path).map_err(|e| e.to_string())?;
    drop(first);
    BuddyDb::open(&db_path).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
