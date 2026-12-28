//! Zone B1: `owo-sqlite` stays free of HTTP crates and network sockets.

use std::fs;
use std::path::Path;

fn crate_sources(dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            crate_sources(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(fs::read_to_string(&path).map_err(|e| e.to_string())?);
        }
    }
    Ok(())
}

#[test]
fn owo_sqlite_has_zero_std_net_and_http_crates() -> Result<(), String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    crate_sources(&root.join("src"), &mut sources)?;
    let banned = [
        concat!("std", "::net"),
        "reqwest",
        "hyper",
        "ureq",
        concat!("Tcp", "Stream"),
    ];
    for source in &sources {
        for needle in banned {
            if source.contains(needle) {
                return Err(format!("Zone B1 violation: found {needle}"));
            }
        }
    }
    let manifest = fs::read_to_string(root.join("Cargo.toml")).map_err(|e| e.to_string())?;
    for needle in ["reqwest", "hyper", "ureq"] {
        if manifest.contains(needle) {
            return Err(format!("Zone B1 violation in Cargo.toml: {needle}"));
        }
    }
    Ok(())
}
