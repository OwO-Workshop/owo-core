# owo-sqlite

Zone B1 hardened SQLite lifecycle for OwO daemons. `owo-cli` stays zero-`rusqlite` and uses `owo-ctl` header helpers only.

## Invariants

- A second writer `HardenedDb::open` on the same path fails closed with flock `EWOULDBLOCK` (`tests/lifecycle.rs` `second_writer_fails_closed`).
- Rollback return-trip `v1 -> v2 -> rollback -> write B -> re-upgrade -> rollback` restores rows A and B (`tests/lifecycle.rs` `rollback_return_trip_keeps_post_rollback_writes`).
- `restore_pre_migration_backup` refreshes `<db>.lkg` to the restored version (`tests/lifecycle.rs` `rollback_refreshes_lkg`).
- Symlink database paths fail closed (`tests/lifecycle.rs` `symlink_open_fails_closed`).
- Group/world-writable parent dirs and DB files fail closed without chmod (`tests/lifecycle.rs` `group_world_writable_dir_and_file_fail_closed`).
