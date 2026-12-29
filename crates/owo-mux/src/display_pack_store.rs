//! Instance-local display pack & skin store for `owo-mux` (`#589`, `CHARTER.md` §5).
//!
//! Consolidates Mux's per-instance `PaletteRegistry` (including instance-local decoded
//! [`BiomeArtHandle`]s), `BuddyCatalog`, active [`MuxSkin`], custom skin override/fallback state,
//! `pack_rev`, and non-fatal load notices under one owner so multiple `BoringShell` / `MuxRuntime`
//! instances remain strictly isolated with zero process-global mutable pack state.

use std::path::Path;

use crate::atlas_cache::BuddyCatalog;
use crate::biome_art::BiomeArtHandle;
use crate::mux_skin::{MuxSkin, MuxSkinSpec, SkinApplyOutcome};
use crate::pack_loader::{load_runtime_packs, RuntimePackLoadReport};
use crate::palette::{PaletteRegistry, ResolvedTheme};
use crate::render_target::RenderScene;
use crate::ChromeStyle;

/// Single instance-local owner of runtime display packs, biome artwork, buddy catalog, and skin.
#[derive(Debug)]
pub struct DisplayPackStore {
    palettes: PaletteRegistry,
    buddies: BuddyCatalog,
    skin: MuxSkin,
    custom_skin_override: bool,
    skin_fallback_notice: Option<String>,
    pack_rev: u64,
    notices: Vec<String>,
}

impl Default for DisplayPackStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayPackStore {
    /// Creates an empty instance-local store seeded with Biome #1 (`minimal` + 5 built-in color
    /// schemes) and the 10 canonical pixel biomes from `owo-packs`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            palettes: PaletteRegistry::new(),
            buddies: BuddyCatalog::new_empty(),
            skin: MuxSkin::boring_default(),
            custom_skin_override: false,
            skin_fallback_notice: None,
            pack_rev: 1,
            notices: Vec::new(),
        }
    }

    #[must_use]
    pub const fn palettes(&self) -> &PaletteRegistry {
        &self.palettes
    }

    pub fn palettes_mut(&mut self) -> &mut PaletteRegistry {
        &mut self.palettes
    }

    #[must_use]
    pub const fn buddies(&self) -> &BuddyCatalog {
        &self.buddies
    }

    pub fn buddies_mut(&mut self) -> &mut BuddyCatalog {
        &mut self.buddies
    }

    #[must_use]
    pub const fn skin(&self) -> &MuxSkin {
        &self.skin
    }

    #[must_use]
    pub const fn custom_skin_override(&self) -> bool {
        self.custom_skin_override
    }

    #[must_use]
    pub fn skin_fallback_notice(&self) -> Option<&str> {
        self.skin_fallback_notice.as_deref()
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.pack_rev
    }

    pub fn set_pack_rev(&mut self, pack_rev: u64) {
        self.pack_rev = pack_rev;
    }

    #[must_use]
    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    #[must_use]
    pub fn biome_art(&self, biome_id: &str) -> Option<&BiomeArtHandle> {
        self.palettes.biome_art(biome_id)
    }

    #[must_use]
    pub fn has_runtime_biome(&self, biome_id: &str) -> bool {
        self.palettes.has_runtime_biome(biome_id)
    }

    /// Returns `true` when at least one runtime pixel biome or buddy pack is loaded in this store.
    #[must_use]
    pub fn has_fun_packs(&self) -> bool {
        self.palettes
            .all_biomes()
            .iter()
            .any(|b| b.chrome_style == ChromeStyle::Pixel)
            || !self.buddies.is_empty()
    }

    /// Resolves `biome_id` against this instance's [`PaletteRegistry`], including its [`BiomeArtHandle`].
    #[must_use]
    pub fn resolve(&self, biome_id: &str) -> ResolvedTheme {
        self.palettes.resolve(biome_id)
    }

    /// Resolves `(biome_id, color_scheme, custom_palette)` against this instance's [`PaletteRegistry`].
    #[must_use]
    pub fn resolve_with_scheme(
        &self,
        biome_id: &str,
        color_scheme: Option<&str>,
        custom_palette: Option<&serde_json::Value>,
    ) -> ResolvedTheme {
        self.palettes
            .resolve_with_scheme(biome_id, color_scheme, custom_palette)
    }

    /// Returns all Biome #1 color scheme presets registered in this instance.
    #[must_use]
    pub fn color_schemes(&self) -> &[owo_packs::ColorSchemePreset] {
        self.palettes.color_schemes()
    }

    /// Scans `owo_home` for custom palettes, biomes, buddies, and sprite packs into this instance.
    pub fn load_runtime_packs_from(&mut self, owo_home: &Path) -> RuntimePackLoadReport {
        let report = load_runtime_packs(
            owo_home,
            self.pack_rev,
            &mut self.palettes,
            &mut self.buddies,
        );
        self.notices = report.notices.clone();
        report
    }

    /// Rebuilds the active [`MuxSkin`] from `biome_id` unless a custom `mux.skin` override is active.
    pub fn sync_skin_for_biome(&mut self, biome_id: &str) {
        if self.custom_skin_override {
            return;
        }
        self.skin = MuxSkin::from_registry(&self.palettes, biome_id);
    }

    /// Clears any custom `mux.skin` override so the next [`Self::sync_skin_for_biome`] aligns with `display.biome`.
    pub fn clear_custom_skin_override(&mut self) {
        self.custom_skin_override = false;
    }

    /// Parses and applies a `mux.skin` JSON document fail-closed against this store's [`PaletteRegistry`].
    pub fn apply_custom_skin_json(&mut self, skin_raw: &str) -> SkinApplyOutcome {
        let parsed = MuxSkinSpec::from_json(skin_raw, &self.palettes);
        let outcome = self.skin.apply_spec(parsed);
        self.skin_fallback_notice = outcome.fallback_notice.clone();
        self.custom_skin_override = !outcome.fell_back_to_minimal;
        outcome
    }

    /// Applies declarative custom skin tokens/ornaments to `scene` when a custom override is active.
    pub fn apply_custom_skin_to_scene(&self, scene: &mut RenderScene) {
        if self.custom_skin_override {
            self.skin.apply_to_scene(scene);
        }
    }
}
