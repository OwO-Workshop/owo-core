use owo_packs::{load_pack, validate_pack};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = std::env::args().skip(1);
    let mut strict = false;
    let mut target: Option<PathBuf> = None;

    for arg in args {
        if arg == "--strict" {
            strict = true;
        } else if target.is_none() {
            target = Some(PathBuf::from(arg));
        } else {
            eprintln!("usage: owo_pack_check <pack-dir> [--strict]");
            return ExitCode::from(2);
        }
    }

    let Some(dir) = target else {
        eprintln!("usage: owo_pack_check <pack-dir> [--strict]");
        return ExitCode::from(2);
    };

    let result = if strict {
        validate_pack(&dir, true)
    } else {
        load_pack(&dir)
    };

    match result {
        Ok(validated) => {
            let out = json!({
                "ok": true,
                "strict": strict,
                "kind": validated.kind,
                "id": validated.manifest.pack_id(),
                "manifest_file": validated.manifest_file,
                "validated_assets": validated.validated_assets,
            });
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let out = json!({
                "ok": false,
                "strict": strict,
                "error": err.to_string(),
            });
            println!("{out}");
            ExitCode::FAILURE
        }
    }
}
