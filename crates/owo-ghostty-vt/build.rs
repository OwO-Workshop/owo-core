use std::env;
use std::path::PathBuf;
use std::process;

const LIBGHOSTTY_VT_VERSION: &str = "1.1.0";

fn resolve_lib_dir() -> Result<PathBuf, String> {
    if let Ok(override_dir) = env::var("OWO_LIBGHOSTTY_VT_DIR") {
        if !override_dir.is_empty() {
            return Ok(PathBuf::from(override_dir));
        }
    }

    if let Ok(owo_home) = env::var("OWO_HOME") {
        if !owo_home.is_empty() {
            return Ok(PathBuf::from(owo_home)
                .join("cache")
                .join("libghostty-vt")
                .join(LIBGHOSTTY_VT_VERSION));
        }
    }

    let home = env::var("HOME")
        .map_err(|_| "neither OWO_LIBGHOSTTY_VT_DIR, OWO_HOME, nor HOME is set".to_owned())?;
    Ok(PathBuf::from(home)
        .join(".owo")
        .join("cache")
        .join("libghostty-vt")
        .join(LIBGHOSTTY_VT_VERSION))
}

fn main() {
    println!("cargo:rerun-if-env-changed=OWO_LIBGHOSTTY_VT_DIR");
    println!("cargo:rerun-if-env-changed=OWO_HOME");
    println!("cargo:rerun-if-env-changed=HOME");

    let lib_dir = match resolve_lib_dir() {
        Ok(dir) => dir,
        Err(cause) => {
            eprintln!("Error: unable to locate libghostty-vt v{LIBGHOSTTY_VT_VERSION} cache directory");
            eprintln!("Cause: {cause}");
            eprintln!("Fix:   set OWO_LIBGHOSTTY_VT_DIR or run `bash scripts/fetch-libghostty-vt.sh`");
            process::exit(1);
        }
    };

    let archive = lib_dir.join("libghostty-vt.a");
    if !archive.is_file() {
        eprintln!(
            "Error: missing staged static archive {}",
            archive.display()
        );
        eprintln!(
            "Cause: libghostty-vt v{LIBGHOSTTY_VT_VERSION} has not been staged offline (Zone B1 forbids network fetches in build.rs)"
        );
        eprintln!("Fix:   run `bash scripts/fetch-libghostty-vt.sh` before `cargo build` or `cargo test`");
        process::exit(1);
    }

    let version_file = lib_dir.join("VERSION");
    if version_file.is_file() {
        println!("cargo:rerun-if-changed={}", version_file.display());
        if let Ok(found) = std::fs::read_to_string(&version_file) {
            let trimmed = found.trim();
            if trimmed != LIBGHOSTTY_VT_VERSION {
                eprintln!(
                    "Error: staged libghostty-vt version mismatch (found '{trimmed}', expected '{LIBGHOSTTY_VT_VERSION}')"
                );
                eprintln!("Cause: cache directory {} holds a different release", lib_dir.display());
                eprintln!("Fix:   run `bash scripts/fetch-libghostty-vt.sh --force`");
                process::exit(1);
            }
        }
    }

    println!("cargo:rerun-if-changed={}", archive.display());
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=ghostty-vt");
}
