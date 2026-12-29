#![allow(dead_code, unused_imports)]

pub mod fixture;
pub use fixture::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_cli_on_socket,
    invoke_mcp_on_socket, until, until_with, FixtureResult, FixtureRuntime, FixtureTempDir,
    IsolatedHub, MuxControlFixture, MuxControlFixtureBuilder, SurfaceEntry,
    DEFAULT_CONTROL_LIMIT,
};

use std::fs;
use std::path::{Path, PathBuf};

use owo_mux::atlas_cache::BuddyCatalog;
use owo_mux::pack_loader::{load_biome_pack_dir, load_buddy_packs_from_dir};
use owo_mux::palette::PaletteRegistry;
use owo_mux::shell::BoringShell;

/// The 10 Variant #16 built-in biome packs shipped under `spec/packs/biomes/`.
pub const SHIPPED_BIOME_IDS: [&str; 10] = [
    "ancient-temple",
    "space",
    "christmas",
    "cozy-studio",
    "deep-ocean",
    "sakura-shrine",
    "cyber-arcade",
    "enchanted-forest",
    "fourth-of-july",
    "halloween",
];

pub fn shipped_biomes_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes")
}

pub fn shipped_buddies_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/buddies")
}

/// Loads all 10 shipped runtime biome packs into a fresh `PaletteRegistry` and `biome_art`.
pub fn registry_with_shipped_biomes() -> PaletteRegistry {
    let mut reg = PaletteRegistry::new();
    let root = shipped_biomes_dir();
    for id in SHIPPED_BIOME_IDS {
        let _ = load_biome_pack_dir(&root.join(id), &mut reg);
    }
    reg
}

/// Loads all 16 shipped buddy packs into a fresh `BuddyCatalog`.
pub fn catalog_with_shipped_buddies() -> BuddyCatalog {
    let mut catalog = BuddyCatalog::new_empty();
    let _ = load_buddy_packs_from_dir(&shipped_buddies_dir(), 1, &mut catalog);
    catalog
}

/// Loads all 10 shipped biome packs and 16 shipped buddy packs into `shell`.
pub fn load_shipped_packs_into_shell(shell: &mut BoringShell) {
    let root = shipped_biomes_dir();
    for id in SHIPPED_BIOME_IDS {
        let _ = load_biome_pack_dir(&root.join(id), shell.palette_registry_mut());
    }
    let _ = load_buddy_packs_from_dir(&shipped_buddies_dir(), 1, shell.buddy_catalog_mut());
    let ids: Vec<String> = shell
        .palette_registry()
        .all_biomes()
        .into_iter()
        .map(|d| d.id.clone())
        .collect();
    shell.settings_mut().sync_available_biomes(&ids);
}

/// Copies a directory tree recursively (used to stage runtime packs into a temp `$OWO_HOME`).
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Stages all 10 shipped biome packs into `owo_home/packs/biomes/` and all 16 shipped buddy
/// packs into `owo_home/buddy/global/buddies/`.
pub fn stage_shipped_packs_in_owo_home(owo_home: &Path) -> std::io::Result<()> {
    let biomes_src = shipped_biomes_dir();
    let biomes_dst = owo_home.join("packs").join("biomes");
    for id in SHIPPED_BIOME_IDS {
        copy_dir_recursive(&biomes_src.join(id), &biomes_dst.join(id))?;
    }
    let buddies_src = shipped_buddies_dir();
    let buddies_dst = owo_home.join("buddy").join("global").join("buddies");
    for entry in fs::read_dir(&buddies_src)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("buddy.json").is_file() {
            copy_dir_recursive(&entry.path(), &buddies_dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}
