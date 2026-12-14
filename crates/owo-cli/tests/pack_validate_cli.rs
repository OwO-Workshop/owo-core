use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_cli::{parse_route, run_cli_with_io, Route, LOCAL_BOOTSTRAP_COMMANDS};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "owo_cli_pack_test_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn pack_validate_route_and_offline_execution_cover_all_seven_pack_kinds() -> TestResult {
    assert!(LOCAL_BOOTSTRAP_COMMANDS.contains(&"pack"));
    assert_eq!(
        parse_route(&["pack", "validate", "/tmp/example", "--strict"]),
        Route::Pack {
            action: "validate".to_owned(),
            target: Some("/tmp/example".to_owned()),
            strict: true,
        }
    );

    let root = repo_root();

    // 1-5: All starter packs on disk (biome, gear, prop, audio, skin).
    // 6: Real buddy pack on disk (spec/buddies/pincer).
    let pack_dirs: Vec<(PathBuf, &str)> = vec![
        (root.join("spec/packs/biomes/starter-temple"), "biome"),
        (root.join("spec/packs/gear/starter-crown"), "gear"),
        (root.join("spec/packs/props/starter-brazier"), "prop"),
        (root.join("spec/packs/audio/starter-temple"), "audio"),
        (root.join("spec/packs/skins/starter-temple"), "skin"),
        (root.join("spec/buddies/pincer"), "buddy"),
    ];

    for (dir, expected_kind) in pack_dirs {
        let mut out = Vec::new();
        let args = vec![
            "pack".to_owned(),
            "validate".to_owned(),
            dir.display().to_string(),
            "--strict".to_owned(),
        ];
        run_cli_with_io(&args, Cursor::new(Vec::<u8>::new()), &mut out)?;
        let parsed: Value = serde_json::from_slice(&out)?;
        assert_eq!(parsed["ok"], Value::Bool(true));
        assert_eq!(parsed["strict"], Value::Bool(true));
        assert_eq!(parsed["kind"], Value::String(expected_kind.to_owned()));
    }

    // 7: Standalone sprite pack directory.
    let sprite_tmp = TempDir::new("sprite_pack")?;
    fs::copy(
        root.join("spec/packs/props/starter-brazier/brazier.png"),
        sprite_tmp.path().join("sheet.png"),
    )?;
    fs::write(
        sprite_tmp.path().join("sprite.json"),
        r#"{
            "schema": "owo.sprite.v1",
            "sheet_path": "sheet.png",
            "frame_w": 16,
            "frame_h": 16,
            "animations": { "idle": { "row": 0, "frames": 2, "fps": 4.0 } }
        }"#,
    )?;
    let mut sprite_out = Vec::new();
    run_cli_with_io(
        &[
            "pack".to_owned(),
            "validate".to_owned(),
            sprite_tmp.path().display().to_string(),
            "--strict".to_owned(),
        ],
        Cursor::new(Vec::<u8>::new()),
        &mut sprite_out,
    )?;
    let sprite_json: Value = serde_json::from_slice(&sprite_out)?;
    assert_eq!(sprite_json["ok"], Value::Bool(true));
    assert_eq!(sprite_json["kind"], Value::String("sprite".to_owned()));

    // Invalid pack directory fails closed offline with a plain error.
    let bad_tmp = TempDir::new("bad_skin")?;
    fs::write(
        bad_tmp.path().join("skin.json"),
        r#"{ "schema": "owo.skin-pack.v1", "id": "bad", "mode": "fun", "script": "nope" }"#,
    )?;
    let mut bad_out = Vec::new();
    let bad_res = run_cli_with_io(
        &[
            "pack".to_owned(),
            "validate".to_owned(),
            bad_tmp.path().display().to_string(),
            "--strict".to_owned(),
        ],
        Cursor::new(Vec::<u8>::new()),
        &mut bad_out,
    );
    assert!(bad_res.is_err());
    Ok(())
}
