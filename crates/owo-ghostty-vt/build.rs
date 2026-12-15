use std::env;
use std::path::PathBuf;
use std::process;

const LIBGHOSTTY_VT_VERSION: &str = "1.1.0";

fn cache_subdir(root: PathBuf) -> PathBuf {
    root.join("cache")
        .join("libghostty-vt")
        .join(LIBGHOSTTY_VT_VERSION)
}

fn resolve_lib_dir() -> Result<PathBuf, String> {
    if let Ok(override_dir) = env::var("OWO_LIBGHOSTTY_VT_DIR") {
        if !override_dir.is_empty() {
            return Ok(PathBuf::from(override_dir));
        }
    }

    let home_candidate = env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| cache_subdir(PathBuf::from(h).join(".owo")));

    if let Ok(owo_home) = env::var("OWO_HOME") {
        if !owo_home.is_empty() {
            let owo_candidate = cache_subdir(PathBuf::from(owo_home));
            if owo_candidate.join("libghostty-vt.a").is_file() {
                return Ok(owo_candidate);
            }
            if let Some(fallback) = home_candidate {
                if fallback.join("libghostty-vt.a").is_file() {
                    return Ok(fallback);
                }
            }
            return Ok(owo_candidate);
        }
    }

    home_candidate
        .ok_or_else(|| "neither OWO_LIBGHOSTTY_VT_DIR, OWO_HOME, nor HOME is set".to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=OWO_LIBGHOSTTY_VT_DIR");
    println!("cargo:rerun-if-env-changed=OWO_HOME");
    println!("cargo:rerun-if-env-changed=HOME");

    let lib_dir = match resolve_lib_dir() {
        Ok(dir) => dir,
        Err(cause) => {
            eprintln!(
                "Error: unable to locate libghostty-vt v{LIBGHOSTTY_VT_VERSION} cache directory"
            );
            eprintln!("Cause: {cause}");
            eprintln!(
                "Fix:   set OWO_LIBGHOSTTY_VT_DIR or run `bash scripts/fetch-libghostty-vt.sh`"
            );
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
        eprintln!(
            "Fix:   set OWO_LIBGHOSTTY_VT_DIR or run `bash scripts/fetch-libghostty-vt.sh` before `cargo build` / `cargo test`"
        );
        process::exit(1);
    }

    let version_file = lib_dir.join("VERSION");
    println!("cargo:rerun-if-changed={}", version_file.display());
    match std::fs::read_to_string(&version_file) {
        Ok(found) => {
            let trimmed = found.trim();
            if trimmed != LIBGHOSTTY_VT_VERSION {
                eprintln!(
                    "Error: staged libghostty-vt version mismatch (found '{trimmed}', expected '{LIBGHOSTTY_VT_VERSION}')"
                );
                eprintln!(
                    "Cause: cache directory {} holds a different release",
                    lib_dir.display()
                );
                eprintln!("Fix:   run `bash scripts/fetch-libghostty-vt.sh --force`");
                process::exit(1);
            }
        }
        Err(err) => {
            eprintln!(
                "Error: missing or unreadable version file {}",
                version_file.display()
            );
            eprintln!("Cause: {err}");
            eprintln!("Fix:   run `bash scripts/fetch-libghostty-vt.sh --force`");
            process::exit(1);
        }
    }

    println!("cargo:rerun-if-changed={}", archive.display());
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=ghostty-vt");
}
