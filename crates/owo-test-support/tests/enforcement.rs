//! Fails when any test under `crates/*/tests` spawns a process other than through
//! `OwoSandbox::command` (#309). A spawned OwO binary with the real HOME once rewrote and booted
//! out the developer's live `dev.owo.owod` LaunchAgent.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use owo_test_support::{unsandboxed_spawns, SPAWN_CALL};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[test]
fn every_test_spawn_goes_through_owo_sandbox() -> Result<(), Box<dyn std::error::Error>> {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("owo-test-support has no parent dir")?;
    let mut files = Vec::new();
    for entry in fs::read_dir(crates_dir)? {
        let tests_dir = entry?.path().join("tests");
        if tests_dir.is_dir() {
            rust_files(&tests_dir, &mut files)?;
        }
    }
    files.sort();
    assert!(
        files.len() > 20,
        "found only {} test files under {}",
        files.len(),
        crates_dir.display()
    );

    let offenders: Vec<String> = files
        .iter()
        .map(|path| Ok((path, unsandboxed_spawns(&fs::read_to_string(path)?))))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .flat_map(|(path, lines)| {
            let shown = path
                .strip_prefix(crates_dir)
                .unwrap_or(path)
                .display()
                .to_string();
            lines
                .into_iter()
                .map(move |n| format!("crates/{shown}:{n}"))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "these test lines call {SPAWN_CALL}..) directly; spawn OwO binaries with \
         `owo_test_support::OwoSandbox::new()?.command(bin)` (string literals naming non-OwO \
         programs such as \"/bin/cat\" are allowed):\n{}",
        offenders.join("\n")
    );
    Ok(())
}
