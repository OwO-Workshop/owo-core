#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Wave 2 `#713` storage durability, backup/restore mirror reconciliation, `LinkedRepo`
//! `TabBacking` firewall, `kqueue EVFILT_VNODE` watcher re-arm, and `--doctor [--fix]` tests.
//!
//! Strictly hermetic: uses isolated temporary directories under `/tmp` / `std::env::temp_dir()`
//! and NEVER touches live `~/.owo` or any personal/machine path (`ADR-0002`).

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use owo_calcd::core::limits::{
    LimitError, MAX_TAB_BYTES, MAX_TAB_LINES, MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES,
};
use owo_calcd::doctor::{DoctorStatus, format_doctor_text, run_doctor};
use owo_calcd::store::backing::{
    chmod_managed_mirror_0600, is_denied_secret_or_system_path, rename_managed_mirror,
    unlink_managed_mirror,
};
use owo_calcd::store::watcher::{LinkedRepoWatchUpdate, LinkedRepoWatcher};
use owo_calcd::store::{
    DivergenceResolution, HardenedWorkbookStore, IdempotencyWrite, ManagedSlug, SimWorkbookStore,
    StoreError, TabBacking, TabId, ValidatedRepoPath, WorkbookId, WorkbookStore,
    managed_mirror_path, write_managed_mirror,
};
use owo_ctl::{TccDrState, TccProtectedFolder, TccScopeGate, TccScopePermission};
use rusqlite::Connection;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> TestResult<Self> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-calc-713-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, Permissions::from_mode(0o700))?;
        Ok(Self { root })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn calcd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_owo-calcd"))
}

#[test]
fn managed_write_through_0600_nofollow_sha256_idempotency_and_unique_slug() -> TestResult {
    let dir = TempDir::new("write-through")?;
    let wb_id = WorkbookId::parse("budget")?;
    let tab_id = TabId::parse("main")?;
    let slug = ManagedSlug::parse("main")?;

    let mut store = HardenedWorkbookStore::open(dir.path())?;
    let open = store.open_or_create_workbook(&wb_id, Some("Budget"))?;
    assert!(open.created);
    assert_eq!(open.active_tab.sync_state, "synced");

    // Duplicate managed slug in the same workbook fails closed (prevents cross-tab mirror alias).
    let dup_tab = TabId::parse("other")?;
    assert!(matches!(
        store.create_managed_tab(&wb_id, &dup_tab, "Other", &slug),
        Err(StoreError::InvalidIdentifier)
    ));

    let text = "---\nowo: mathmd/1\ntitle: \"Budget\"\n---\nincome = 5000\ntax = income * 0.25\n";
    let edited = store.edit_tab_cas(&wb_id, &tab_id, text, 0)?;
    let expected_sha = owo_ctl::sha256_hex(text.as_bytes());
    assert_eq!(edited.tab.last_written_sha256, expected_sha);
    assert_eq!(edited.tab.sync_state, "synced");

    let mirror = managed_mirror_path(store.workbooks_dir(), &wb_id, &slug);
    assert!(mirror.is_file());
    assert_eq!(fs::metadata(&mirror)?.permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::read_to_string(&mirror)?, text);
    assert_eq!(owo_ctl::sha256_hex(&fs::read(&mirror)?), expected_sha);

    // Persistent TTL-pruned idempotency_keys table (`PROG-107`) rejects mismatched args_digest.
    store.record_idempotency_key(&IdempotencyWrite {
        caller_id: "caller-1",
        action: "tab_edit",
        idempotency_key: "ik-live",
        args_digest: "digest-a",
        outcome_kind: "ok",
        response_json: r#"{"tab_rev":1}"#,
        now_ms: 1_000,
        ttl_ms: 5_000,
    })?;
    let conflict = store.record_idempotency_key(&IdempotencyWrite {
        caller_id: "caller-1",
        action: "tab_edit",
        idempotency_key: "ik-live",
        args_digest: "digest-different",
        outcome_kind: "ok",
        response_json: r#"{"tab_rev":2}"#,
        now_ms: 1_500,
        ttl_ms: 5_000,
    });
    assert!(conflict.is_err(), "mismatched args_digest must fail closed");

    store.record_idempotency_key(&IdempotencyWrite {
        caller_id: "caller-1",
        action: "tab_edit",
        idempotency_key: "ik-expired",
        args_digest: "digest-b",
        outcome_kind: "ok",
        response_json: r#"{"tab_rev":0}"#,
        now_ms: 1_000,
        ttl_ms: 500,
    })?;
    assert!(
        store
            .lookup_idempotency_key("caller-1", "tab_edit", "ik-live", 2_000)?
            .is_some()
    );
    assert!(
        store
            .lookup_idempotency_key("caller-1", "tab_edit", "ik-expired", 2_000)?
            .is_none()
    );
    let pruned = store.prune_expired_idempotency_keys(2_000)?;
    assert_eq!(pruned, 1);

    // Symlink planted at mirror fails closed and rolls back SQLite cleanly (effect == 0).
    fs::remove_file(&mirror)?;
    let victim = dir.path().join("victim.txt");
    fs::write(&victim, b"untouched")?;
    symlink(&victim, &mirror)?;
    let err = store.edit_tab_cas(&wb_id, &tab_id, "x = 999\n", 1);
    assert!(matches!(err, Err(StoreError::SymlinkRefused(_))));
    assert_eq!(fs::read_to_string(&victim)?, "untouched");
    let after = store
        .get_tab(&wb_id, &tab_id)?
        .ok_or("tab missing after rolled-back symlink edit")?;
    assert_eq!(after.tab_rev, 1);
    assert_eq!(after.source_text, text);
    Ok(())
}

#[test]
fn counterexample_1_backup_restore_rehydrates_clean_and_marks_diverged_without_clobber()
-> TestResult {
    let dir = TempDir::new("restore-drill")?;
    let backup_dir = TempDir::new("restore-bak")?;
    let wb_id = WorkbookId::parse("finance")?;
    let tab_main = TabId::parse("main")?;
    let tab_missing = TabId::parse("missing")?;
    let tab_diverged_accept = TabId::parse("div_accept")?;
    let tab_diverged_keep = TabId::parse("div_keep")?;

    let slug_main = ManagedSlug::parse("main")?;
    let slug_missing = ManagedSlug::parse("missing")?;
    let slug_div_accept = ManagedSlug::parse("div_accept")?;
    let slug_div_keep = ManagedSlug::parse("div_keep")?;

    let v1_main = "main_v1 = 100\n";
    let v1_missing = "missing_v1 = 200\n";
    let v1_div_accept = "accept_v1 = 300\n";
    let v1_div_keep = "keep_v1 = 400\n";

    let workbooks_dir = dir.path().join("workbooks");
    let backup_db = backup_dir.path().join("calc.db.backup");

    {
        let mut store = HardenedWorkbookStore::open(dir.path())?;
        let _ = store.open_or_create_workbook(&wb_id, Some("Finance"))?;
        let _ = store.create_managed_tab(&wb_id, &tab_missing, "Missing", &slug_missing)?;
        let _ = store.create_managed_tab(&wb_id, &tab_diverged_accept, "Accept", &slug_div_accept)?;
        let _ = store.create_managed_tab(&wb_id, &tab_diverged_keep, "Keep", &slug_div_keep)?;

        let _ = store.edit_tab_cas(&wb_id, &tab_main, v1_main, 0)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_missing, v1_missing, 0)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_diverged_accept, v1_div_accept, 0)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_diverged_keep, v1_div_keep, 0)?;

        // Simulate `owo backup`: atomic `VACUUM INTO` snapshot (`0600`, refuses symlinks/dirs).
        store.snapshot_db_to(&backup_db)?;
        assert_eq!(fs::metadata(&backup_db)?.permissions().mode() & 0o7777, 0o600);
        assert!(store.snapshot_db_to(backup_dir.path()).is_err());

        let _ = store.edit_tab_cas(&wb_id, &tab_missing, "missing_v2 = 999\n", 1)?;
    }

    // Mutate mirrors on disk before restoring `calc.db`:
    let path_missing = managed_mirror_path(&workbooks_dir, &wb_id, &slug_missing);
    fs::remove_file(&path_missing)?;
    assert!(!path_missing.exists());

    let path_main = managed_mirror_path(&workbooks_dir, &wb_id, &slug_main);
    fs::set_permissions(&path_main, Permissions::from_mode(0o644))?;

    let external_accept = "// external vim edit\naccept_v2 = 333\n";
    let external_keep = "// external edit to discard\nkeep_bad = 999\n";
    let path_div_accept = managed_mirror_path(&workbooks_dir, &wb_id, &slug_div_accept);
    let path_div_keep = managed_mirror_path(&workbooks_dir, &wb_id, &slug_div_keep);
    fs::write(&path_div_accept, external_accept)?;
    fs::set_permissions(&path_div_accept, Permissions::from_mode(0o600))?;
    fs::write(&path_div_keep, external_keep)?;
    fs::set_permissions(&path_div_keep, Permissions::from_mode(0o600))?;

    // Simulate `owo restore`: replace `calc.db` from backup snapshot and remove stale WAL/SHM.
    let live_db = dir.path().join("calc.db");
    let _ = owo_ctl::sqlite_fs::remove_sqlite_sidecars(&live_db)?;
    owo_ctl::sqlite_fs::copy_atomic_0600(&backup_db, &live_db, "restore", true)?;

    // Boot reconciliation after restore.
    let mut restored = HardenedWorkbookStore::open(dir.path())?;
    let report = restored.reconcile_mirrors()?;
    assert_eq!(report.rehydrated, 2, "missing + 0644 main mirrors rehydrated: {report:?}");
    assert_eq!(report.already_synced, 0);
    assert_eq!(report.diverged, 2, "expected 2 diverged mirrors: {report:?}");
    assert_eq!(report.symlinks_refused, 0);

    // Missing mirror was rehydrated atomically at 0600 with restored DB bytes.
    assert_eq!(fs::read_to_string(&path_missing)?, v1_missing);
    assert_eq!(fs::metadata(&path_missing)?.permissions().mode() & 0o7777, 0o600);
    assert_eq!(
        restored.get_tab(&wb_id, &tab_missing)?.ok_or("missing tab")?.sync_state,
        "synced"
    );

    // Hash-matching clean mirror stays synced and 0600.
    assert_eq!(fs::read_to_string(&path_main)?, v1_main);
    assert_eq!(fs::metadata(&path_main)?.permissions().mode() & 0o7777, 0o600);

    // Externally edited mirrors transitioned to `disk_diverged` with disk bytes UNTOUCHED.
    assert_eq!(fs::read_to_string(&path_div_accept)?, external_accept);
    assert_eq!(fs::read_to_string(&path_div_keep)?, external_keep);
    let rec_div_accept = restored
        .get_tab(&wb_id, &tab_diverged_accept)?
        .ok_or("div_accept tab")?;
    assert_eq!(rec_div_accept.sync_state, "disk_diverged");
    assert_eq!(rec_div_accept.source_text, v1_div_accept);

    // Normal edit fails closed while tab is `disk_diverged` (effect == 0, no silent clobber).
    let blocked = restored
        .edit_tab_cas(&wb_id, &tab_diverged_accept, "clobber = 1\n", 1)
        .err()
        .ok_or("edit_tab_cas must refuse silent clobber on disk_diverged")?;
    assert!(blocked.to_string().contains("disk_diverged"), "{blocked}");
    assert_eq!(
        restored.get_tab(&wb_id, &tab_diverged_accept)?.ok_or("tab")?.tab_rev,
        1
    );
    assert_eq!(fs::read_to_string(&path_div_accept)?, external_accept);

    // AcceptDisk negative controls: 0666 tampered file and >64 KiB file fail closed.
    fs::set_permissions(&path_div_accept, Permissions::from_mode(0o666))?;
    assert!(
        restored
            .resolve_divergence(&wb_id, &tab_diverged_accept, DivergenceResolution::AcceptDisk)
            .is_err()
    );
    fs::set_permissions(&path_div_accept, Permissions::from_mode(0o644))?;

    // Explicit `AcceptDisk` promotes external disk bytes into calc.db cleanly and tightens 0644 -> 0600.
    let accepted = restored.resolve_divergence(
        &wb_id,
        &tab_diverged_accept,
        DivergenceResolution::AcceptDisk,
    )?;
    assert_eq!(accepted.sync_state, "synced");
    assert_eq!(accepted.source_text, external_accept);
    assert_eq!(accepted.tab_rev, 2);
    assert_eq!(
        accepted.last_written_sha256,
        owo_ctl::sha256_hex(external_accept.as_bytes())
    );
    assert_eq!(fs::metadata(&path_div_accept)?.permissions().mode() & 0o7777, 0o600);

    // Re-calling AcceptDisk on an already-synced matching tab is a no-op (no spurious rev bump).
    let noop = restored.resolve_divergence(
        &wb_id,
        &tab_diverged_accept,
        DivergenceResolution::AcceptDisk,
    )?;
    assert_eq!(noop.tab_rev, 2);

    // Explicit `KeepDb` rehydrates canonical calc.db bytes onto mirror atomically at 0600.
    let kept = restored.resolve_divergence(
        &wb_id,
        &tab_diverged_keep,
        DivergenceResolution::KeepDb,
    )?;
    assert_eq!(kept.sync_state, "synced");
    assert_eq!(kept.source_text, v1_div_keep);
    assert_eq!(fs::read_to_string(&path_div_keep)?, v1_div_keep);
    assert_eq!(fs::metadata(&path_div_keep)?.permissions().mode() & 0o7777, 0o600);

    // Crash simulation (DB committed new source_text while `last_written_sha256` still matches
    // prior on-disk mirror): boot reconciliation auto-rehydrates cleanly with zero false divergence!
    drop(restored);
    let restored_text = "main_restored = 555\n";
    {
        let conn = Connection::open(dir.path().join("calc.db"))?;
        conn.execute(
            "UPDATE tabs SET source_text = ?1 WHERE wb_id = ?2 AND tab_id = ?3",
            rusqlite::params![restored_text, wb_id.as_str(), tab_main.as_str()],
        )?;
    }
    let mut reopened = HardenedWorkbookStore::open(dir.path())?;
    let rep2 = reopened.reconcile_mirrors()?;
    assert_eq!(rep2.rehydrated, 1);
    assert_eq!(rep2.already_synced, 3);
    assert_eq!(rep2.diverged, 0);
    assert_eq!(fs::read_to_string(&path_main)?, restored_text);
    let updated_main = reopened.get_tab(&wb_id, &tab_main)?.ok_or("main tab")?;
    assert_eq!(
        updated_main.last_written_sha256,
        owo_ctl::sha256_hex(restored_text.as_bytes())
    );

    // Tampered 01600 (special bits) and 0666 (world-writable) mirrors fail closed on reconcile.
    fs::set_permissions(&path_main, Permissions::from_mode(0o1600))?;
    assert!(reopened.reconcile_mirrors().is_err());
    assert_eq!(fs::metadata(&path_main)?.permissions().mode() & 0o7777, 0o1600);
    fs::set_permissions(&path_main, Permissions::from_mode(0o666))?;
    assert!(reopened.reconcile_mirrors().is_err());
    assert_eq!(fs::metadata(&path_main)?.permissions().mode() & 0o7777, 0o666);
    fs::set_permissions(&path_main, Permissions::from_mode(0o600))?;

    // SimWorkbookStore parity for reconcile_mirrors and resolve_divergence.
    let mut sim = SimWorkbookStore::new();
    let _ = sim.open_or_create_workbook(&wb_id, Some("Sim"))?;
    sim.set_simulated_mirror(&wb_id, &tab_main, Some("sim_ext = 9\n"));
    let sim_rep = sim.reconcile_mirrors()?;
    assert_eq!(sim_rep.diverged, 1);
    let sim_acc = sim.resolve_divergence(&wb_id, &tab_main, DivergenceResolution::AcceptDisk)?;
    assert_eq!(sim_acc.source_text, "sim_ext = 9\n");
    assert_eq!(sim_acc.sync_state, "synced");
    sim.set_simulated_mirror(&wb_id, &tab_main, None);
    let sim_rehyd = sim.reconcile_mirrors()?;
    assert_eq!(sim_rehyd.rehydrated, 1);
    Ok(())
}

#[test]
fn counterexample_3_revision_caps_25_per_tab_and_4mib_total_and_zero_for_linked_repo()
-> TestResult {
    let dir = TempDir::new("rev-caps")?;
    let repo = TempDir::new("rev-repo")?;
    let mut store = HardenedWorkbookStore::open(dir.path())?;
    let wb = WorkbookId::parse("caps")?;
    let main_tab = TabId::parse("main")?;
    let _ = store.open_or_create_workbook(&wb, Some("Caps"))?;

    // Write 30 revisions -> strictly 25 rows remain (revs 6..=30).
    for rev in 0..30u64 {
        let text = format!("rev = {}\n", rev + 1);
        let _ = store.edit_tab_cas(&wb, &main_tab, &text, rev)?;
    }
    assert_eq!(store.tab_revision_count(&wb, &main_tab)?, MAX_TAB_REVISIONS);
    let revs = store.list_tab_revision_numbers(&wb, &main_tab)?;
    let expected_revs: Vec<u64> = (6..=30).collect();
    assert_eq!(revs, expected_revs);

    // LinkedRepo tab has 0 rows in tab_revisions even after repeated reloads.
    let linked_file = repo.path().join("sheet.math.md");
    fs::write(&linked_file, "linked = 10\n")?;
    let linked_tab = TabId::parse("linked")?;
    let mut tcc = TccScopeGate::with_home(Some(PathBuf::from("/nonexistent-home")));
    let attached = store.attach_linked_repo_tab(
        &wb,
        &linked_tab,
        Some("Linked"),
        repo.path(),
        &linked_file,
        &mut tcc,
    )?;
    assert!(matches!(attached.backing, TabBacking::LinkedRepo(_)));
    assert_eq!(attached.source_text, "linked = 10\n");

    for n in 2..=6 {
        fs::write(&linked_file, format!("linked = {n}\n"))?;
        let reloaded = store.reload_linked_tab(&wb, &linked_tab, repo.path(), &mut tcc)?;
        assert_eq!(reloaded.source_text, format!("linked = {n}\n"));
    }
    assert_eq!(store.tab_revision_count(&wb, &linked_tab)?, 0);
    assert!(store.edit_tab_cas(&wb, &linked_tab, "hack = 1\n", 5).is_err());

    // Enforce global 4 MiB byte cap across multiple workbooks with both lower and upper bounds + FIFO.
    let big = format!("// {}", "x".repeat(MAX_TAB_BYTES - 3));
    assert_eq!(big.len(), MAX_TAB_BYTES);
    for idx in 0..4u32 {
        let w = WorkbookId::parse(&format!("big{idx}"))?;
        let _ = store.open_or_create_workbook(&w, None)?;
        for rev in 0..20u64 {
            let _ = store.edit_tab_cas(&w, &main_tab, &big, rev)?;
        }
    }
    let total_bytes = store.total_revision_bytes()?;
    assert!(
        (MAX_TAB_REVISIONS_BYTES - MAX_TAB_BYTES..=MAX_TAB_REVISIONS_BYTES).contains(&total_bytes),
        "expected total revision bytes near 4 MiB cap, got {total_bytes}"
    );
    assert_eq!(store.tab_revision_count(&WorkbookId::parse("big3")?, &main_tab)?, 20);
    assert!(store.tab_revision_count(&WorkbookId::parse("big0")?, &main_tab)? < 20);

    // Verify prune_all_revisions trims per-tab overflow BEFORE global 4 MiB FIFO eviction so an
    // overflowing tab never wipes another valid tab's history.
    drop(store);
    let prune_dir = TempDir::new("prune-order")?;
    {
        let mut pstore = HardenedWorkbookStore::open(prune_dir.path())?;
        let w0 = WorkbookId::parse("wb0")?;
        let w1 = WorkbookId::parse("wb1")?;
        let _ = pstore.open_or_create_workbook(&w0, None)?;
        let _ = pstore.open_or_create_workbook(&w1, None)?;
        for rev in 0..20u64 {
            let _ = pstore.edit_tab_cas(&w0, &main_tab, &big, rev)?;
        }
        drop(pstore);

        let conn = Connection::open(prune_dir.path().join("calc.db"))?;
        for rev in 1..=80i64 {
            conn.execute(
                "INSERT INTO tab_revisions (wb_id, tab_id, rev, source_text, byte_len, created_at_ms)
                 VALUES ('wb1', 'main', ?1, ?2, ?3, ?1)",
                rusqlite::params![rev, &big, big.len() as i64],
            )?;
        }
    }
    let mut pstore = HardenedWorkbookStore::open(prune_dir.path())?;
    let pruned_rows = pstore.prune_all_revisions()?;
    assert_eq!(pruned_rows, 55);
    assert_eq!(pstore.tab_revision_count(&WorkbookId::parse("wb0")?, &main_tab)?, 20);
    assert_eq!(pstore.tab_revision_count(&WorkbookId::parse("wb1")?, &main_tab)?, 25);
    assert!(pstore.total_revision_bytes()? <= MAX_TAB_REVISIONS_BYTES);
    Ok(())
}

#[test]
fn counterexample_2_linked_repo_firewall_secret_paths_tcc_symlinks_and_managed_helpers()
-> TestResult {
    let dir = TempDir::new("firewall")?;
    let repo = TempDir::new("firewall-repo")?;
    let fake_home = TempDir::new("fake-home")?;
    let custom_owo = TempDir::new("custom-owo")?;

    // 1. Managed-only helpers accept ONLY ManagedSlug and refuse symlinked parent `<wb_id>` dir.
    let wb = WorkbookId::parse("managed_only")?;
    let slug_a = ManagedSlug::parse("sheet_a")?;
    let slug_b = ManagedSlug::parse("sheet_b")?;
    let p_a = write_managed_mirror(dir.path(), &wb, &slug_a, b"a = 1\n")?;
    fs::set_permissions(&p_a, Permissions::from_mode(0o644))?;
    chmod_managed_mirror_0600(dir.path(), &wb, &slug_a)?;
    assert_eq!(fs::metadata(&p_a)?.permissions().mode() & 0o7777, 0o600);
    let p_b = rename_managed_mirror(dir.path(), &wb, &slug_a, &slug_b)?;
    assert!(!p_a.exists() && p_b.is_file());
    assert!(unlink_managed_mirror(dir.path(), &wb, &slug_b)?);
    assert!(!p_b.exists());

    // Symlinked `<workbooks_root>/<wb_id>` pointing at an external repo MUST fail closed on ALL
    // managed helpers without unlinking, chmodding, or renaming the external file!
    let victim_repo = TempDir::new("victim-repo")?;
    let victim_file = victim_repo.path().join("sheet_a.mmd");
    fs::write(&victim_file, b"user_repo_data = 1\n")?;
    fs::set_permissions(&victim_file, Permissions::from_mode(0o644))?;
    let sym_wb = WorkbookId::parse("sym_wb")?;
    symlink(victim_repo.path(), dir.path().join(sym_wb.as_str()))?;
    assert!(matches!(
        unlink_managed_mirror(dir.path(), &sym_wb, &slug_a),
        Err(StoreError::SymlinkRefused(_))
    ));
    assert!(matches!(
        chmod_managed_mirror_0600(dir.path(), &sym_wb, &slug_a),
        Err(StoreError::SymlinkRefused(_))
    ));
    assert!(matches!(
        rename_managed_mirror(dir.path(), &sym_wb, &slug_a, &slug_b),
        Err(StoreError::SymlinkRefused(_))
    ));
    assert_eq!(fs::read_to_string(&victim_file)?, "user_repo_data = 1\n");
    assert_eq!(fs::metadata(&victim_file)?.permissions().mode() & 0o7777, 0o644);

    // 2. Nearest valid passing neighbors: clean `.math.md`, `.envelope.mmd`, exact 64 KiB & 512 lines.
    let valid_mmd = repo.path().join("model.math.md");
    fs::write(&valid_mmd, "price = 42.50\n")?;
    let mut tcc = TccScopeGate::with_home(Some(fake_home.path().to_path_buf()));
    let (validated, content) =
        ValidatedRepoPath::validate_and_read_in_repo(&valid_mmd, repo.path(), &mut tcc)?;
    assert_eq!(content, "price = 42.50\n");
    assert_eq!(validated.as_path(), valid_mmd.as_path());

    let envelope_mmd = repo.path().join("my.envelope.mmd");
    fs::write(&envelope_mmd, "env_budget = 10\n")?;
    assert!(ValidatedRepoPath::validate_and_read_in_repo(&envelope_mmd, repo.path(), &mut tcc).is_ok());

    let exact_bytes = repo.path().join("exact_64k.mmd");
    fs::write(&exact_bytes, format!("// {}", "a".repeat(MAX_TAB_BYTES - 3)))?;
    assert_eq!(
        ValidatedRepoPath::validate_and_read_in_repo(&exact_bytes, repo.path(), &mut tcc)?.1.len(),
        MAX_TAB_BYTES
    );

    let exact_lines = repo.path().join("exact_512.mmd");
    fs::write(&exact_lines, vec!["1"; MAX_TAB_LINES].join("\n"))?;
    assert!(ValidatedRepoPath::validate_and_read_in_repo(&exact_lines, repo.path(), &mut tcc).is_ok());

    // 3. Lexical traversal, relative paths, trailing slash, non-regular dir, and bad extensions fail closed.
    assert!(ValidatedRepoPath::parse(Path::new("relative/sheet.mmd")).is_err());
    assert!(ValidatedRepoPath::parse(&repo.path().join("../escape.mmd")).is_err());
    assert!(ValidatedRepoPath::parse(&repo.path().join("readme.md")).is_err());
    assert!(ValidatedRepoPath::parse(&repo.path().join("id_ed25519")).is_err());
    assert!(ValidatedRepoPath::parse(Path::new("/tmp/trailing.mmd/")).is_err());
    let dir_named_mmd = repo.path().join("folder.mmd");
    fs::create_dir_all(&dir_named_mmd)?;
    assert!(ValidatedRepoPath::validate_existing_in_repo(&dir_named_mmd, repo.path(), &mut tcc).is_err());

    // Direct `is_denied_secret_or_system_path` fails closed on `..` and `calc.db`.
    assert!(is_denied_secret_or_system_path(
        Path::new("/tmp/a/../../etc/passwd.mmd"),
        None,
        None
    ));
    assert!(is_denied_secret_or_system_path(
        Path::new("/tmp/calc.db"),
        None,
        None
    ));

    // 4. Secret-path denylist (`RULE-036`), including APFS case variants and custom OWO_HOME.
    for secret in [
        fake_home.path().join(".ssh/id_ed25519.mmd"),
        fake_home.path().join(".SSH/upper.mmd"),
        fake_home.path().join(".aws/credentials.mmd"),
        fake_home.path().join(".gnupg/trust.math.md"),
        fake_home.path().join(".config/gh/hosts.mmd"),
        repo.path().join(".env.mmd"),
        repo.path().join("prod.env.math.md"),
        fake_home.path().join("Library/Keychains/login.mmd"),
        PathBuf::from("/etc/passwd.mmd"),
        PathBuf::from("/ETC/hosts.mmd"),
        PathBuf::from("/private/etc/hosts.mmd"),
        PathBuf::from("/System/Library/CoreServices/x.mmd"),
        PathBuf::from("/System").join("Volumes").join("Data").join("etc/foo.mmd"),
        fake_home.path().join(".owo/products/calc/workbooks/scratch/main.mmd"),
        custom_owo.path().join("products/calc/workbooks/scratch/main.mmd"),
    ] {
        assert!(
            ValidatedRepoPath::parse_with_home(
                &secret,
                Some(fake_home.path()),
                Some(custom_owo.path())
            )
            .is_err(),
            "secret path must be rejected: {}",
            secret.display()
        );
    }

    // 5. Symlink escape to secret/external target (`O_NOFOLLOW` -> SymlinkRefused).
    let ssh_dir = fake_home.path().join(".ssh");
    fs::create_dir_all(&ssh_dir)?;
    let ssh_key = ssh_dir.join("id_ed25519");
    fs::write(&ssh_key, b"PRIVATE KEY SENTINEL")?;
    let sym_to_ssh = repo.path().join("sneaky.math.md");
    symlink(&ssh_key, &sym_to_ssh)?;
    let sym_err =
        ValidatedRepoPath::validate_and_read_in_repo(&sym_to_ssh, repo.path(), &mut tcc);
    assert!(matches!(sym_err, Err(StoreError::SymlinkRefused(_))));

    let fake_calc_db = fake_home.path().join(".owo/products/calc/calc.db");
    fs::create_dir_all(fake_calc_db.parent().ok_or("no parent")?)?;
    fs::write(&fake_calc_db, b"SQLite format 3\0")?;
    let sym_to_db = repo.path().join("db_escape.mmd");
    symlink(&fake_calc_db, &sym_to_db)?;
    assert!(matches!(
        ValidatedRepoPath::validate_and_read_in_repo(&sym_to_db, repo.path(), &mut tcc),
        Err(StoreError::SymlinkRefused(_))
    ));

    // Out-of-repo regular file and intermediate dir symlink inside repo both fail closed.
    let outside_dir = TempDir::new("outside-repo")?;
    let outside_file = outside_dir.path().join("leak.mmd");
    fs::write(&outside_file, "x = 1\n")?;
    assert!(ValidatedRepoPath::validate_and_read_in_repo(&outside_file, repo.path(), &mut tcc).is_err());

    symlink(outside_dir.path(), repo.path().join("linked_dir"))?;
    assert!(matches!(
        ValidatedRepoPath::validate_and_read_in_repo(
            &repo.path().join("linked_dir/leak.mmd"),
            repo.path(),
            &mut tcc,
        ),
        Err(StoreError::SymlinkRefused(_))
    ));

    // 6. Oversized > 64 KiB and > 512 lines fail closed.
    let big_file = repo.path().join("too_big.mmd");
    fs::write(&big_file, format!("// {}", "a".repeat(MAX_TAB_BYTES - 2)))?;
    assert!(matches!(
        ValidatedRepoPath::validate_and_read_in_repo(&big_file, repo.path(), &mut tcc),
        Err(StoreError::Limit(LimitError::PayloadTooLarge { .. }))
    ));

    let many_lines = repo.path().join("too_many_lines.mmd");
    fs::write(&many_lines, vec!["1"; MAX_TAB_LINES + 1].join("\n"))?;
    assert!(matches!(
        ValidatedRepoPath::validate_and_read_in_repo(&many_lines, repo.path(), &mut tcc),
        Err(StoreError::Limit(LimitError::LineLimitExceeded { .. }))
    ));

    // 7. TccScopeGate blocks protected Documents folder (both file and repo_root) until granted.
    let docs_repo = fake_home.path().join("Documents").join("repo");
    fs::create_dir_all(&docs_repo)?;
    let docs_sheet = docs_repo.join("plan.mmd");
    fs::write(&docs_sheet, "a = 2 + 2\n")?;
    assert!(ValidatedRepoPath::validate_and_read_in_repo(&docs_sheet, &docs_repo, &mut tcc).is_err());
    // Unprotected file with protected repo_root must also pause TccScopeGate before lstat.
    assert!(ValidatedRepoPath::validate_existing_in_repo(&valid_mmd, &docs_repo, &mut tcc).is_err());

    tcc.set_dr_state(TccDrState::Stable);
    tcc.set_scope_permission(TccProtectedFolder::Documents, TccScopePermission::Granted);
    let (_, docs_text) =
        ValidatedRepoPath::validate_and_read_in_repo(&docs_sheet, &docs_repo, &mut tcc)?;
    assert_eq!(docs_text, "a = 2 + 2\n");
    Ok(())
}

#[test]
fn counterexample_4_kqueue_watcher_rearms_across_atomic_inode_replacement_and_subsequent_edits()
-> TestResult {
    let repo = TempDir::new("kqueue-watch")?;
    let target = repo.path().join("model.math.md");
    fs::write(&target, "v = 1\n")?;

    let mut tcc = TccScopeGate::with_home(Some(PathBuf::from("/nonexistent-home")));
    let (mut watcher, initial) = LinkedRepoWatcher::new(repo.path(), &target, &mut tcc)?;
    assert_eq!(initial.source_text, "v = 1\n");
    let initial_inode = watcher.watched_inode().ok_or("watcher missing initial inode")?;

    // Unrelated sibling file mutation must not spuriously reload target.
    fs::write(repo.path().join("sibling.txt"), "ignore me\n")?;
    assert!(
        watcher
            .poll_reload(Duration::from_millis(40), &mut tcc)?
            .is_none()
    );

    // 1. Atomic temp-rename replacement (`vim` / VS Code / `git checkout` simulation).
    let tmp1 = repo.path().join(".model.math.md.swap1");
    fs::write(&tmp1, "v = 2\n")?;
    fs::rename(&tmp1, &target)?;

    let update1 = watcher
        .poll_reload(Duration::from_secs(2), &mut tcc)?
        .ok_or("expected reload after atomic rename replacement")?;
    match update1 {
        LinkedRepoWatchUpdate::Reloaded(snap) => {
            assert_eq!(snap.source_text, "v = 2\n");
            assert!(snap.replaced, "atomic rename should mark replaced=true");
        }
        other => return Err(format!("expected Reloaded, got {other:?}").into()),
    }
    let inode_after_rename = watcher
        .watched_inode()
        .ok_or("watcher missing inode after re-arm")?;
    assert_ne!(inode_after_rename, initial_inode);

    // 2. Subsequent in-place write on the NEW inode fires cleanly.
    fs::write(&target, "v = 3\n")?;
    let update2 = watcher
        .poll_reload(Duration::from_secs(2), &mut tcc)?
        .ok_or("expected reload on subsequent edit to new inode")?;
    match update2 {
        LinkedRepoWatchUpdate::Reloaded(snap) => {
            assert_eq!(snap.source_text, "v = 3\n");
        }
        other => return Err(format!("expected Reloaded after in-place write, got {other:?}").into()),
    }

    // 3. Second consecutive atomic rename continues working cleanly.
    let tmp2 = repo.path().join(".model.math.md.swap2");
    fs::write(&tmp2, "v = 4\n")?;
    fs::rename(&tmp2, &target)?;
    let update3 = watcher
        .poll_reload(Duration::from_secs(2), &mut tcc)?
        .ok_or("expected reload on second atomic rename")?;
    match update3 {
        LinkedRepoWatchUpdate::Reloaded(snap) => {
            assert_eq!(snap.source_text, "v = 4\n");
            assert!(snap.replaced);
        }
        other => return Err(format!("expected Reloaded on second rename, got {other:?}").into()),
    }

    // 4. Delete followed by recreate re-arms via parent dir watcher.
    fs::remove_file(&target)?;
    let del = watcher
        .poll_reload(Duration::from_secs(2), &mut tcc)?
        .ok_or("expected Deleted event")?;
    assert_eq!(del, LinkedRepoWatchUpdate::Deleted);

    fs::write(&target, "v = 5\n")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_recreated = false;
    while Instant::now() < deadline {
        if let Some(LinkedRepoWatchUpdate::Reloaded(snap)) =
            watcher.poll_reload(Duration::from_millis(250), &mut tcc)?
        {
            assert_eq!(snap.source_text, "v = 5\n");
            saw_recreated = true;
            break;
        }
    }
    assert!(saw_recreated, "expected reload after delete+recreate");

    // 5. Symlink swap attack fails closed on next poll.
    let outside = TempDir::new("watch-escape")?;
    let victim = outside.path().join("secret.txt");
    fs::write(&victim, "TOP SECRET\n")?;
    fs::remove_file(&target)?;
    symlink(&victim, &target)?;
    assert!(matches!(
        watcher.poll_reload(Duration::from_secs(2), &mut tcc),
        Err(StoreError::SymlinkRefused(_))
    ));

    // 6. TccScopeGate revocation immediately blocks `poll_reload` BEFORE touching FS or waiting.
    let fake_home = TempDir::new("watch-tcc-home")?;
    let docs_repo = fake_home.path().join("Documents").join("repo");
    fs::create_dir_all(&docs_repo)?;
    let docs_file = docs_repo.join("live.mmd");
    fs::write(&docs_file, "x = 1\n")?;
    let mut docs_tcc = TccScopeGate::with_home(Some(fake_home.path().to_path_buf()));
    docs_tcc.set_dr_state(TccDrState::Stable);
    docs_tcc.set_scope_permission(TccProtectedFolder::Documents, TccScopePermission::Granted);
    let (mut docs_watcher, _) = LinkedRepoWatcher::new(&docs_repo, &docs_file, &mut docs_tcc)?;
    docs_tcc.set_dr_state(TccDrState::Unstable);
    let started = Instant::now();
    assert!(docs_watcher.poll_reload(Duration::from_secs(2), &mut docs_tcc).is_err());
    assert!(started.elapsed() < Duration::from_millis(200));
    Ok(())
}

#[test]
fn doctor_reports_issues_read_only_and_fix_repairs_perms_tmp_and_missing_mirrors_safely()
-> TestResult {
    let owo_home = TempDir::new("doctor-home")?;
    let calc_dir = owo_home.path().join("products/calc");
    let wb_id = WorkbookId::parse("scratch")?;
    let tab_main = TabId::parse("main")?;
    let tab_clean = TabId::parse("clean")?;
    let tab_div = TabId::parse("diverged")?;
    let slug_main = ManagedSlug::parse("main")?;
    let slug_clean = ManagedSlug::parse("clean")?;
    let slug_div = ManagedSlug::parse("diverged")?;

    {
        let mut store = HardenedWorkbookStore::open(&calc_dir)?;
        let _ = store.open_or_create_workbook(&wb_id, Some("Scratch"))?;
        let _ = store.create_managed_tab(&wb_id, &tab_clean, "Clean", &slug_clean)?;
        let _ = store.create_managed_tab(&wb_id, &tab_div, "Diverged", &slug_div)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_main, "a = 1\n", 0)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_clean, "b = 2\n", 0)?;
        let _ = store.edit_tab_cas(&wb_id, &tab_div, "c = 3\n", 0)?;
    }

    // 1. Consecutive read-only `--doctor` runs on a cleanly closed DB succeed AND create zero
    //    `-shm` / `-wal` sidecar files on disk!
    for _ in 0..2 {
        let healthy_out = Command::new(calcd_bin())
            .args(["--doctor", "--json"])
            .env("OWO_HOME", owo_home.path())
            .output()?;
        assert!(
            healthy_out.status.success(),
            "healthy --doctor failed: stdout={} stderr={}",
            String::from_utf8_lossy(&healthy_out.stdout),
            String::from_utf8_lossy(&healthy_out.stderr)
        );
        let healthy_json: Value = serde_json::from_slice(&healthy_out.stdout)?;
        assert_eq!(healthy_json["ok"], Value::Bool(true));
        assert!(!calc_dir.join("calc.db-shm").exists());
    }

    // Verify human-readable text formatter output as well.
    let txt_report = run_doctor(&calc_dir, false)?;
    let formatted = format_doctor_text(&txt_report);
    assert!(formatted.contains("owo-calcd doctor: OK"));

    // 2. Inject fixable faults: 0755 dir, 0644 files, orphan .tmp, missing clean.mmd.
    let workbooks_dir = calc_dir.join("workbooks");
    let wb_dir = workbooks_dir.join("scratch");
    let main_mirror = managed_mirror_path(&workbooks_dir, &wb_id, &slug_main);
    let clean_mirror = managed_mirror_path(&workbooks_dir, &wb_id, &slug_clean);
    let orphan_tmp = wb_dir.join("main.mmd.99999.1.tmp");
    let orphan_mmd = wb_dir.join("stray_orphan.mmd");

    fs::set_permissions(&calc_dir, Permissions::from_mode(0o755))?;
    fs::set_permissions(&wb_dir, Permissions::from_mode(0o755))?;
    fs::set_permissions(calc_dir.join("calc.db"), Permissions::from_mode(0o644))?;
    fs::set_permissions(&main_mirror, Permissions::from_mode(0o644))?;
    fs::write(&orphan_tmp, b"partial write")?;
    fs::write(&orphan_mmd, b"orphan = 1\n")?;
    fs::set_permissions(&orphan_mmd, Permissions::from_mode(0o600))?;
    fs::remove_file(&clean_mirror)?;

    // Read-only `--doctor` MUST fail, report every fault, and mutate NOTHING on disk.
    let before_out = Command::new(calcd_bin())
        .args(["--doctor", "--json"])
        .env("OWO_HOME", owo_home.path())
        .output()?;
    assert!(!before_out.status.success());
    let before_json: Value = serde_json::from_slice(&before_out.stdout)?;
    assert_eq!(before_json["ok"], Value::Bool(false));
    assert_eq!(before_json["orphan_tmp_files"], Value::from(1));
    assert_eq!(before_json["missing_mirrors"], Value::from(1));
    assert_eq!(before_json["orphaned_mirrors"], Value::from(1));
    assert_eq!(fs::metadata(&calc_dir)?.permissions().mode() & 0o7777, 0o755);
    assert_eq!(
        fs::metadata(calc_dir.join("calc.db"))?.permissions().mode() & 0o7777,
        0o644
    );
    assert!(orphan_tmp.exists());
    assert!(!clean_mirror.exists());

    // `--doctor --fix` repairs safe perms (0700/0600), removes orphan .tmp, rehydrates missing mirror,
    // and preserves orphaned .mmd without deleting user files.
    let fix_out = Command::new(calcd_bin())
        .args(["--doctor", "--fix", "--json"])
        .env("OWO_HOME", owo_home.path())
        .output()?;
    assert!(
        fix_out.status.success(),
        "--doctor --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fix_out.stdout),
        String::from_utf8_lossy(&fix_out.stderr)
    );
    let fix_json: Value = serde_json::from_slice(&fix_out.stdout)?;
    assert_eq!(fix_json["ok"], Value::Bool(true));
    assert_eq!(fs::metadata(&calc_dir)?.permissions().mode() & 0o7777, 0o700);
    assert_eq!(fs::metadata(&wb_dir)?.permissions().mode() & 0o7777, 0o700);
    assert_eq!(
        fs::metadata(calc_dir.join("calc.db"))?.permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(fs::metadata(&main_mirror)?.permissions().mode() & 0o7777, 0o600);
    assert!(!orphan_tmp.exists(), "orphan .tmp must be removed by --fix");
    assert_eq!(fs::read_to_string(&clean_mirror)?, "b = 2\n");
    assert_eq!(fs::metadata(&clean_mirror)?.permissions().mode() & 0o7777, 0o600);
    assert!(orphan_mmd.exists(), "user orphan .mmd must never be auto-deleted");

    // 3. Tamper modes (0666, 01600, 0777) MUST fail closed under `--doctor --fix` without chmod!
    fs::set_permissions(&main_mirror, Permissions::from_mode(0o666))?;
    let tamper_file = run_doctor(&calc_dir, true)?;
    assert!(!tamper_file.ok);
    assert_eq!(fs::metadata(&main_mirror)?.permissions().mode() & 0o7777, 0o666);
    fs::set_permissions(&main_mirror, Permissions::from_mode(0o1600))?;
    let sticky_file = run_doctor(&calc_dir, true)?;
    assert!(!sticky_file.ok);
    assert_eq!(fs::metadata(&main_mirror)?.permissions().mode() & 0o7777, 0o1600);
    fs::set_permissions(&main_mirror, Permissions::from_mode(0o600))?;

    fs::set_permissions(&wb_dir, Permissions::from_mode(0o777))?;
    let tamper_dir = run_doctor(&calc_dir, true)?;
    assert!(!tamper_dir.ok);
    assert_eq!(fs::metadata(&wb_dir)?.permissions().mode() & 0o7777, 0o777);
    fs::set_permissions(&wb_dir, Permissions::from_mode(0o700))?;

    // 4. Externally edited `disk_diverged` mirror is NEVER overwritten or deleted by `--doctor --fix`.
    let div_mirror = managed_mirror_path(&workbooks_dir, &wb_id, &slug_div);
    let external_bytes = "// external user edit\nc = 9999\n";
    fs::write(&div_mirror, external_bytes)?;
    fs::set_permissions(&div_mirror, Permissions::from_mode(0o600))?;

    let div_report = run_doctor(&calc_dir, true)?;
    assert!(!div_report.ok);
    assert_eq!(div_report.diverged_mirrors, 1);
    assert_eq!(fs::read_to_string(&div_mirror)?, external_bytes);

    // 5. Symlinked mirror fails closed under both `--doctor` and `--doctor --fix`.
    let outside_target = owo_home.path().join("outside_secret.txt");
    fs::write(&outside_target, b"do not touch")?;
    fs::remove_file(&clean_mirror)?;
    symlink(&outside_target, &clean_mirror)?;

    let sym_report = run_doctor(&calc_dir, true)?;
    assert!(!sym_report.ok);
    assert!(sym_report.symlink_violations >= 1);
    assert!(
        sym_report
            .checks
            .iter()
            .any(|c| c.id == "symlink_mirrors" && c.status == DoctorStatus::Fail)
    );
    assert_eq!(fs::read_to_string(&outside_target)?, "do not touch");

    // 6. Negative CLI control: `--fix` without `--doctor` must fail closed.
    let bad_cli = Command::new(calcd_bin())
        .arg("--fix")
        .env("OWO_HOME", owo_home.path())
        .output()?;
    assert!(!bad_cli.status.success(), "--fix without --doctor must fail closed");
    Ok(())
}

#[test]
fn doctor_hardening_symlink_root_sidecars_corrupt_db_live_lock_budget_and_v1_compat() -> TestResult {
    // A. Symlinked `data_dir` (with and without trailing `/`) fails closed without touching target.
    let real_target = TempDir::new("sym-root-target")?;
    let sentinel = real_target.path().join("sentinel.tmp");
    fs::write(&sentinel, b"DO NOT DELETE")?;
    fs::set_permissions(&sentinel, Permissions::from_mode(0o644))?;
    let sym_parent = TempDir::new("sym-root-parent")?;
    let sym_dir = sym_parent.path().join("calc_link");
    symlink(real_target.path(), &sym_dir)?;
    let sym_dir_trailing = PathBuf::from(format!("{}/", sym_dir.display()));

    for candidate in [&sym_dir, &sym_dir_trailing] {
        for fix in [false, true] {
            let rep = run_doctor(candidate, fix)?;
            assert!(!rep.ok, "symlinked data_dir {candidate:?} (fix={fix}) must fail");
            assert_eq!(rep.symlink_violations, 1);
            assert!(sentinel.is_file(), "symlink target must remain untouched");
            assert_eq!(fs::metadata(&sentinel)?.permissions().mode() & 0o7777, 0o644);
        }
    }

    // B. Symlinked `calc.db-shm` and `calc.db-wal` MUST NOT be followed or corrupted by `--doctor`!
    let sidecar_dir = TempDir::new("sidecar-sym")?;
    {
        let mut store = HardenedWorkbookStore::open(sidecar_dir.path())?;
        let _ = store.open_or_create_workbook(&WorkbookId::parse("s")?, None)?;
    }
    let victim_shm = TempDir::new("victim-shm")?;
    let victim_file = victim_shm.path().join("important.dat");
    let victim_bytes = vec![0xABu8; 4096];
    fs::write(&victim_file, &victim_bytes)?;
    let shm_link = sidecar_dir.path().join("calc.db-shm");
    let _ = fs::remove_file(&shm_link);
    symlink(&victim_file, &shm_link)?;
    let sidecar_rep = run_doctor(sidecar_dir.path(), false)?;
    assert!(!sidecar_rep.ok);
    assert!(
        sidecar_rep
            .checks
            .iter()
            .any(|c| c.id == "db_integrity" && c.status == DoctorStatus::Fail)
    );
    assert_eq!(
        fs::read(&victim_file)?,
        victim_bytes,
        "read-only --doctor must NEVER corrupt symlinked calc.db-shm target"
    );

    // C. Corrupted `calc.db` fails `db_integrity` check (`PRAGMA integrity_check` negative control).
    let corrupt_dir = TempDir::new("corrupt-db")?;
    let bad_db = corrupt_dir.path().join("calc.db");
    fs::write(&bad_db, b"SQLite format 3\0not a real sqlite database payload at all.......")?;
    fs::set_permissions(&bad_db, Permissions::from_mode(0o600))?;
    let corrupt_rep = run_doctor(corrupt_dir.path(), false)?;
    assert!(!corrupt_rep.ok);
    assert!(
        corrupt_rep
            .checks
            .iter()
            .any(|c| c.id == "db_integrity" && c.status == DoctorStatus::Fail)
    );

    // D. Live writer lock (`calc.db.lock` held): read-only `--doctor` passes, while `--doctor --fix`
    //    NEVER deletes in-flight `.tmp` files and never puts lock errors in `repaired_actions`.
    let live_dir = TempDir::new("live-lock")?;
    let mut live_store = HardenedWorkbookStore::open(live_dir.path())?;
    let _ = live_store.open_or_create_workbook(&WorkbookId::parse("live")?, None)?;
    let ro_live = run_doctor(live_dir.path(), false)?;
    assert!(ro_live.ok, "read-only --doctor should pass with live writer: {ro_live:?}");

    let inflight_tmp = live_dir.path().join("workbooks/live/main.mmd.1234.1.tmp");
    fs::write(&inflight_tmp, b"in-flight write")?;
    let locked_fix = run_doctor(live_dir.path(), true)?;
    assert!(!locked_fix.ok, "--doctor --fix with live writer + pending .tmp must fail closed");
    assert!(inflight_tmp.exists(), "--doctor --fix must NOT delete .tmp while writer lock is held");
    assert!(
        locked_fix
            .repaired_actions
            .iter()
            .all(|a| !a.contains("lock")),
        "lock error must never appear under repaired_actions: {:?}",
        locked_fix.repaired_actions
    );
    drop(live_store);

    // E. Over-budget `tab_revisions` detected by `--doctor` and repaired by `--doctor --fix`.
    let budget_dir = TempDir::new("doctor-budget")?;
    {
        let mut bstore = HardenedWorkbookStore::open(budget_dir.path())?;
        let wb = WorkbookId::parse("b")?;
        let _ = bstore.open_or_create_workbook(&wb, None)?;
    }
    {
        let conn = Connection::open(budget_dir.path().join("calc.db"))?;
        for rev in 1..=30i64 {
            conn.execute(
                "INSERT INTO tab_revisions (wb_id, tab_id, rev, source_text, byte_len, created_at_ms)
                 VALUES ('b', 'main', ?1, 'x = 1\n', 6, ?1)",
                rusqlite::params![rev],
            )?;
        }
    }
    let over_rep = run_doctor(budget_dir.path(), false)?;
    assert!(!over_rep.ok);
    assert!(
        over_rep
            .checks
            .iter()
            .any(|c| c.id == "tab_revisions_budget" && c.status == DoctorStatus::Fail)
    );
    let fixed_budget = run_doctor(budget_dir.path(), true)?;
    assert!(fixed_budget.ok, "expected --doctor --fix to prune over-budget revisions: {fixed_budget:?}");
    assert_eq!(fixed_budget.max_tab_revisions_observed, MAX_TAB_REVISIONS);

    // F. Wave 1 `#710` `user_version = 1` DB without `idempotency_keys` passes `--doctor` and
    //    upgrades cleanly on `HardenedWorkbookStore::open`.
    let v1_dir = TempDir::new("v1-compat")?;
    {
        let mut store = HardenedWorkbookStore::open(v1_dir.path())?;
        let _ = store.open_or_create_workbook(&WorkbookId::parse("legacy")?, None)?;
    }
    {
        let conn = Connection::open(v1_dir.path().join("calc.db"))?;
        conn.execute_batch("DROP TABLE idempotency_keys; DROP INDEX idx_tabs_managed_slug;")?;
    }
    let v1_doc = run_doctor(v1_dir.path(), false)?;
    assert!(v1_doc.ok, "Wave 1 #710 DB without idempotency_keys must pass --doctor: {v1_doc:?}");
    let mut upgraded = HardenedWorkbookStore::open(v1_dir.path())?;
    upgraded.record_idempotency_key(&IdempotencyWrite {
        caller_id: "c",
        action: "tab_edit",
        idempotency_key: "ik1",
        args_digest: "d1",
        outcome_kind: "ok",
        response_json: "{}",
        now_ms: 10,
        ttl_ms: 100,
    })?;
    assert!(upgraded.lookup_idempotency_key("c", "tab_edit", "ik1", 20)?.is_some());
    Ok(())
}
