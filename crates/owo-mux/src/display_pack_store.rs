//! Single-owner instance-local display, skin, pack, per-biome presentation, and slot store for
//! `owo-mux` (`#589`, `#596`, `#603`, `CHARTER.md` §5).
//!
//! Deepens all Mux display/pack/skin/slot responsibilities behind 4 core verbs:
//! 1. [`DisplayPackStore::reload_packs`]: fail-closed (`O_NOFOLLOW`) pack/palette/buddy discovery
//!    with atomic `SlotCanvas::sync_pack_rev` invalidation and LKG preservation.
//! 2. [`DisplayPackStore::apply_selection`]: single owner for `display.biome`,
//!    `display.color_scheme`, `display.custom_palette`, declarative `mux.skin` overrides (with
//!    fail-closed minimal `slate-dark` fallback on invalid JSON/ornaments), `active_buddy_id`,
//!    and `reduce_motion`.
//! 3. [`DisplayPackStore::resolve_display`]: single read seam for `BoringShell`, `render_target`,
//!    `left_rail`, `px_icon`, `atlas_cache`, and `MuxRuntime::status()` returning resolved tokens,
//!    chrome style, ornaments, decoded biome artwork, buddy catalog, and consolidated per-biome
//!    presentation rules without scattered hardcoded `match biome_id` tables.
//! 4. [`DisplayPackStore::sync_slot_frame`]: direct `SlotCanvas` ownership unifying `OWOS` binary
//!    and `ShmMinigameFrameView` JSON seqlock decoding with zero `Arc<Mutex>` bridge indirection.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use owo_ctl::LayoutRect;
use serde_json::{Map, Value};

use crate::atlas_cache::{AtlasSpriteSheet, BuddyCatalog};
use crate::biome_art::BiomeArtHandle;
use crate::headless::{
    DEFAULT_BORING_SKIN, LEFT_RAIL_WIDTH, SHELL_GAP_Y, SHELL_PAD_X, SHELL_PAD_Y,
    STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use crate::left_rail::HabitatPropMeta;
use crate::mux_skin::{MuxSkin, MuxSkinSpec, SkinApplyOutcome, SkinOrnamentSpec};
use crate::pack_loader::{load_runtime_packs, RuntimePackLoadReport};
use crate::palette::{
    PaletteRegistry, ResolvedTheme, DEFAULT_BIOME, DEFAULT_COLOR_SCHEME,
};
use crate::px_icon::{BuddyHat, PxIcon};
use crate::render_target::{ColorRgba, SlotDescriptor};
use crate::slot_canvas::{SlotCanvas, SlotCanvasError, SlotTransportMode};
use crate::ChromeStyle;

const HABITAT_SLOT_ID: &str = "status_strip";
const HABITAT_SLOT_X: f64 = SHELL_PAD_X + 10.0;
const HABITAT_SLOT_Y: f64 = SHELL_PAD_Y + TOP_BAR_HEIGHT + SHELL_GAP_Y + 10.0;
const HABITAT_SLOT_W: f64 = LEFT_RAIL_WIDTH - 20.0;
const HABITAT_SLOT_H: f64 = STATUS_STRIP_HEIGHT;
const DEFAULT_STATUS_PIP_CUTOUT: ColorRgba = ColorRgba::rgb(0x0b, 0x0d, 0x12);

// =========================================================================
// Consolidated Per-Biome Presentation Rules (single owner for all 5 tables)
// =========================================================================

/// Per-biome `.v16-frame` chrome tokens matching `prototype-16.html:433-507`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiomeFrameChrome {
    pub border_width: f64,
    pub outer_outline: ColorRgba,
    pub bevel_top_left: ColorRgba,
    pub bevel_bottom_right: ColorRgba,
    pub soft_shadow_blur: f64,
    pub soft_shadow_color: ColorRgba,
}

/// Typed `8x8` status-pip silhouette selector (eliminates raw `biome_id` string matching in `px_icon.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiomeStatusPipStyle {
    AncientTemple,
    SakuraShrine,
    CyberArcade,
    DeepOcean,
    FourthOfJuly,
    Halloween,
    Space,
    Christmas,
    CozyStudio,
    EnchantedForest,
    Default,
}

/// Complete per-biome presentation metadata owned in one place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiomePresentation {
    pub frame_chrome: BiomeFrameChrome,
    pub rim_glow: ColorRgba,
    pub icon: PxIcon,
    pub status_pip: BiomeStatusPipStyle,
    pub status_pip_bg_cut: ColorRgba,
    pub auto_hat: BuddyHat,
    pub props: (HabitatPropMeta, HabitatPropMeta),
    pub thought: &'static str,
    pub aliases: &'static [&'static str],
}

struct CanonicalBiomeRule {
    id: &'static str,
    presentation: BiomePresentation,
    alias_triggers: &'static [&'static str],
    alias_targets: &'static [&'static str],
    fuzzy_synonyms: &'static [&'static str],
}

const DEFAULT_ANCIENT_TEMPLE_CHROME: BiomeFrameChrome = BiomeFrameChrome {
    border_width: 2.0,
    outer_outline: ColorRgba::rgb(0x12, 0x0d, 0x0a),
    bevel_top_left: ColorRgba::rgba(255, 224, 178, 26),
    bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
    soft_shadow_blur: 16.0,
    soft_shadow_color: ColorRgba::rgba(0, 0, 0, 122),
};

const DEFAULT_ANCIENT_TEMPLE_PROPS: (HabitatPropMeta, HabitatPropMeta) = (
    HabitatPropMeta {
        prop_id: "temple-brazier",
        label: "Temple Brazier",
        quip: "warming by the torch",
    },
    HabitatPropMeta {
        prop_id: "mossy-rune-totem",
        label: "Mossy Rune Totem",
        quip: "reading rune totem",
    },
);

const DEFAULT_BIOME_PRESENTATION: BiomePresentation = BiomePresentation {
    frame_chrome: DEFAULT_ANCIENT_TEMPLE_CHROME,
    rim_glow: ColorRgba::rgb(0xff, 0x9f, 0x1c),
    icon: PxIcon::BiomeAncientTemple,
    status_pip: BiomeStatusPipStyle::Default,
    status_pip_bg_cut: DEFAULT_STATUS_PIP_CUTOUT,
    auto_hat: BuddyHat::None,
    props: DEFAULT_ANCIENT_TEMPLE_PROPS,
    thought: "ooh, temple!",
    aliases: &[],
};

const CANONICAL_BIOME_RULES: &[CanonicalBiomeRule] = &[
    CanonicalBiomeRule {
        id: "ancient-temple",
        presentation: BiomePresentation {
            frame_chrome: DEFAULT_ANCIENT_TEMPLE_CHROME,
            rim_glow: ColorRgba::rgb(0xff, 0x9f, 0x1c),
            icon: PxIcon::BiomeAncientTemple,
            status_pip: BiomeStatusPipStyle::AncientTemple,
            status_pip_bg_cut: ColorRgba::rgb(0x14, 0x10, 0x0d),
            auto_hat: BuddyHat::None,
            props: DEFAULT_ANCIENT_TEMPLE_PROPS,
            thought: "ooh, temple!",
            aliases: &["ancient-temple", "temple"],
        },
        alias_triggers: &["temple", "ancient", "ruins", "brazier", "stone", "torch"],
        alias_targets: &["ancient-temple", "temple"],
        fuzzy_synonyms: &["ancient", "temple", "ruins", "brazier", "stone", "torch"],
    },
    CanonicalBiomeRule {
        id: "space",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x06, 0x0a, 0x12),
                bevel_top_left: ColorRgba::rgba(56, 189, 248, 71),
                bevel_bottom_right: ColorRgba::rgba(14, 165, 233, 41),
                soft_shadow_blur: 14.0,
                soft_shadow_color: ColorRgba::rgba(14, 165, 233, 46),
            },
            rim_glow: ColorRgba::rgb(0x38, 0xbd, 0xf8),
            icon: PxIcon::BiomeSpace,
            status_pip: BiomeStatusPipStyle::Space,
            status_pip_bg_cut: ColorRgba::rgb(0x06, 0x0b, 0x16),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "telemetry-console",
                    label: "Telemetry Console",
                    quip: "checking console LEDs",
                },
                HabitatPropMeta {
                    prop_id: "power-core",
                    label: "Power Core",
                    quip: "tuning power core",
                },
            ),
            thought: "ooh, space!",
            aliases: &["space"],
        },
        alias_triggers: &[
            "space",
            "cosmos",
            "cosmic",
            "stars",
            "orbit",
            "galaxy",
            "nebula",
            "astronaut",
            "pcb",
            "scifi",
            "sci-fi",
        ],
        alias_targets: &["space"],
        fuzzy_synonyms: &[
            "space", "cosmos", "cosmic", "stars", "orbit", "galaxy", "nebula",
        ],
    },
    CanonicalBiomeRule {
        id: "christmas",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x12, 0x0e, 0x0c),
                bevel_top_left: ColorRgba::rgba(255, 255, 255, 18),
                bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
                soft_shadow_blur: 16.0,
                soft_shadow_color: ColorRgba::rgba(248, 113, 113, 38),
            },
            rim_glow: ColorRgba::rgb(0xf8, 0x71, 0x71),
            icon: PxIcon::BiomeChristmas,
            status_pip: BiomeStatusPipStyle::Christmas,
            status_pip_bg_cut: ColorRgba::rgb(0x0d, 0x17, 0x12),
            auto_hat: BuddyHat::Santa,
            props: (
                HabitatPropMeta {
                    prop_id: "twinkling-pine-tree",
                    label: "Twinkling Pine Tree",
                    quip: "admiring pine lights",
                },
                HabitatPropMeta {
                    prop_id: "cozy-hearth",
                    label: "Cozy Hearth",
                    quip: "toasting by hearth",
                },
            ),
            thought: "cozy by the tree!",
            aliases: &["christmas", "xmas"],
        },
        alias_triggers: &[
            "christmas",
            "xmas",
            "snow",
            "pine",
            "holiday",
            "winter",
            "festive",
            "santa",
        ],
        alias_targets: &["christmas", "xmas"],
        fuzzy_synonyms: &["christmas", "holiday", "winter", "festive", "santa"],
    },
    CanonicalBiomeRule {
        id: "cozy-studio",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x14, 0x12, 0x10),
                bevel_top_left: ColorRgba::rgba(245, 158, 11, 28),
                bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 108),
                soft_shadow_blur: 16.0,
                soft_shadow_color: ColorRgba::rgba(245, 158, 11, 36),
            },
            rim_glow: ColorRgba::rgb(0xf5, 0x9e, 0x0b),
            icon: PxIcon::BiomeCozyStudio,
            status_pip: BiomeStatusPipStyle::CozyStudio,
            status_pip_bg_cut: ColorRgba::rgb(0x1b, 0x14, 0x0f),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "brass-desk-lamp",
                    label: "Brass Desk Lamp",
                    quip: "adjusting desk lamp",
                },
                HabitatPropMeta {
                    prop_id: "coffee-mug-succulent",
                    label: "Coffee Mug & Succulent",
                    quip: "sipping pixel brew",
                },
            ),
            thought: "warm desk lamp...",
            aliases: &["cozy-studio", "studio", "cozy"],
        },
        alias_triggers: &[
            "studio", "cozy", "pegboard", "warm", "cabin", "lofi", "lo-fi", "amber",
        ],
        alias_targets: &["cozy-studio", "studio", "cozy"],
        fuzzy_synonyms: &["studio", "cabin", "pegboard", "amber"],
    },
    CanonicalBiomeRule {
        id: "deep-ocean",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x04, 0x10, 0x16),
                bevel_top_left: ColorRgba::rgba(45, 212, 191, 41),
                bevel_bottom_right: ColorRgba::rgba(13, 148, 136, 36),
                soft_shadow_blur: 14.0,
                soft_shadow_color: ColorRgba::rgba(45, 212, 191, 42),
            },
            rim_glow: ColorRgba::rgb(0x2d, 0xd4, 0xbf),
            icon: PxIcon::BiomeDeepOcean,
            status_pip: BiomeStatusPipStyle::DeepOcean,
            status_pip_bg_cut: ColorRgba::rgb(0x04, 0x13, 0x1a),
            auto_hat: BuddyHat::Scuba,
            props: (
                HabitatPropMeta {
                    prop_id: "swaying-kelp",
                    label: "Swaying Kelp",
                    quip: "drifting by kelp",
                },
                HabitatPropMeta {
                    prop_id: "glowing-coral-anemone",
                    label: "Glowing Coral Anemone",
                    quip: "poking glowing coral",
                },
            ),
            thought: "sonar pings look clear!",
            aliases: &["deep-ocean", "ocean"],
        },
        alias_triggers: &[
            "ocean",
            "sea",
            "water",
            "underwater",
            "aqua",
            "kelp",
            "deep",
            "reef",
            "aquarium",
        ],
        alias_targets: &["deep-ocean", "ocean"],
        fuzzy_synonyms: &["ocean", "underwater", "aquarium", "water", "reef"],
    },
    CanonicalBiomeRule {
        id: "sakura-shrine",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x1a, 0x0b, 0x11),
                bevel_top_left: ColorRgba::rgba(251, 113, 133, 56),
                bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 105),
                soft_shadow_blur: 16.0,
                soft_shadow_color: ColorRgba::rgba(244, 114, 182, 42),
            },
            rim_glow: ColorRgba::rgb(0xf4, 0x72, 0xb6),
            icon: PxIcon::BiomeSakuraShrine,
            status_pip: BiomeStatusPipStyle::SakuraShrine,
            status_pip_bg_cut: ColorRgba::rgb(0x17, 0x0d, 0x12),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "paper-lantern",
                    label: "Paper Lantern",
                    quip: "watching lantern glow",
                },
                HabitatPropMeta {
                    prop_id: "blooming-bonsai",
                    label: "Blooming Bonsai",
                    quip: "sniffing bonsai petals",
                },
            ),
            thought: "petals drifting by...",
            aliases: &["sakura-shrine", "sakura", "shrine"],
        },
        alias_triggers: &[
            "sakura", "shrine", "cherry", "blossom", "pink", "lantern", "zen", "japan",
        ],
        alias_targets: &["sakura-shrine", "sakura", "shrine"],
        fuzzy_synonyms: &["sakura", "cherry", "blossom", "shrine", "lantern"],
    },
    CanonicalBiomeRule {
        id: "cyber-arcade",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 3.0,
                outer_outline: ColorRgba::rgb(0x0b, 0x06, 0x14),
                bevel_top_left: ColorRgba::rgba(34, 211, 238, 64),
                bevel_bottom_right: ColorRgba::rgba(232, 121, 249, 46),
                soft_shadow_blur: 14.0,
                soft_shadow_color: ColorRgba::rgba(232, 121, 249, 54),
            },
            rim_glow: ColorRgba::rgb(0xe8, 0x79, 0xf9),
            icon: PxIcon::BiomeCyberArcade,
            status_pip: BiomeStatusPipStyle::CyberArcade,
            status_pip_bg_cut: ColorRgba::rgb(0x0b, 0x06, 0x14),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "mini-arcade-cabinet",
                    label: "Mini Arcade Cabinet",
                    quip: "beating high score",
                },
                HabitatPropMeta {
                    prop_id: "coin-dispenser",
                    label: "Coin Dispenser",
                    quip: "jiggling coin slot",
                },
            ),
            thought: "ready player one!",
            aliases: &["cyber-arcade", "cyber", "arcade"],
        },
        alias_triggers: &[
            "cyber",
            "arcade",
            "neon",
            "cyberpunk",
            "crt",
            "synth",
            "synthwave",
            "retro",
        ],
        alias_targets: &["cyber-arcade", "cyber", "arcade"],
        fuzzy_synonyms: &["cyber", "arcade", "cyberpunk", "synthwave", "retro"],
    },
    CanonicalBiomeRule {
        id: "enchanted-forest",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x09, 0x10, 0x0b),
                bevel_top_left: ColorRgba::rgba(163, 230, 53, 31),
                bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
                soft_shadow_blur: 16.0,
                soft_shadow_color: ColorRgba::rgba(163, 230, 53, 36),
            },
            rim_glow: ColorRgba::rgb(0xa3, 0xe6, 0x35),
            icon: PxIcon::BiomeEnchantedForest,
            status_pip: BiomeStatusPipStyle::EnchantedForest,
            status_pip_bg_cut: ColorRgba::rgb(0x0a, 0x16, 0x0e),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "glowing-mushrooms",
                    label: "Glowing Mushrooms",
                    quip: "poking glowing shroom",
                },
                HabitatPropMeta {
                    prop_id: "fairy-tree-hollow",
                    label: "Fairy Tree Hollow",
                    quip: "peeking fairy hollow",
                },
            ),
            thought: "glowing shrooms!",
            aliases: &["enchanted-forest", "forest"],
        },
        alias_triggers: &[
            "forest",
            "enchanted",
            "woods",
            "trees",
            "shroom",
            "mushroom",
            "grove",
            "moss",
            "nature",
        ],
        alias_targets: &["enchanted-forest", "forest"],
        fuzzy_synonyms: &[
            "enchanted",
            "forest",
            "woods",
            "trees",
            "mushroom",
            "nature",
        ],
    },
    CanonicalBiomeRule {
        id: "fourth-of-july",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x08, 0x0d, 0x1c),
                bevel_top_left: ColorRgba::rgba(251, 191, 36, 46),
                bevel_bottom_right: ColorRgba::rgba(244, 63, 94, 36),
                soft_shadow_blur: 12.0,
                soft_shadow_color: ColorRgba::rgba(96, 165, 250, 42),
            },
            rim_glow: ColorRgba::rgb(0xf4, 0x3f, 0x5e),
            icon: PxIcon::BiomeFourthOfJuly,
            status_pip: BiomeStatusPipStyle::FourthOfJuly,
            status_pip_bg_cut: ColorRgba::rgb(0x0b, 0x11, 0x24),
            auto_hat: BuddyHat::None,
            props: (
                HabitatPropMeta {
                    prop_id: "firework-mortar",
                    label: "Firework Mortar",
                    quip: "lighting pixel fireworks!",
                },
                HabitatPropMeta {
                    prop_id: "festive-flag-post",
                    label: "Festive Flag Post",
                    quip: "waving star-spangled flag!",
                },
            ),
            thought: "fireworks tonight!",
            aliases: &["fourth-of-july", "july"],
        },
        alias_triggers: &[
            "july",
            "fourth",
            "4th",
            "july4",
            "fireworks",
            "patriot",
            "patriotic",
        ],
        alias_targets: &["fourth-of-july", "july"],
        fuzzy_synonyms: &["fourth", "fireworks", "patriot", "patriotic"],
    },
    CanonicalBiomeRule {
        id: "halloween",
        presentation: BiomePresentation {
            frame_chrome: BiomeFrameChrome {
                border_width: 2.0,
                outer_outline: ColorRgba::rgb(0x0d, 0x08, 0x14),
                bevel_top_left: ColorRgba::rgba(251, 146, 60, 51),
                bevel_bottom_right: ColorRgba::rgba(163, 230, 53, 31),
                soft_shadow_blur: 12.0,
                soft_shadow_color: ColorRgba::rgba(168, 85, 247, 48),
            },
            rim_glow: ColorRgba::rgb(0xfb, 0x92, 0x3c),
            icon: PxIcon::BiomeHalloween,
            status_pip: BiomeStatusPipStyle::Halloween,
            status_pip_bg_cut: ColorRgba::rgb(0x12, 0x0c, 0x1a),
            auto_hat: BuddyHat::Witch,
            props: (
                HabitatPropMeta {
                    prop_id: "flickering-jack-o-lantern",
                    label: "Flickering Jack-o-Lantern",
                    quip: "boo! cozy pumpkin glow",
                },
                HabitatPropMeta {
                    prop_id: "haunted-tombstone",
                    label: "Haunted Tombstone",
                    quip: "spooky bats overhead!",
                },
            ),
            thought: "spooky builds ahead!",
            aliases: &["halloween", "spooky"],
        },
        alias_triggers: &[
            "halloween",
            "spooky",
            "spoky",
            "scary",
            "pumpkin",
            "ghost",
            "witch",
            "haunted",
            "goth",
            "bats",
        ],
        alias_targets: &["halloween", "spooky"],
        fuzzy_synonyms: &[
            "halloween",
            "spooky",
            "scary",
            "pumpkin",
            "ghost",
            "witch",
            "haunted",
        ],
    },
];

/// Non-shipped community/custom biome shorthand groups matched by natural-language switching.
const EXTRA_BIOME_ALIAS_GROUPS: &[(&[&str], &[&str])] = &[
    (&["desert", "dunes", "sand", "oasis"], &["desert", "dunes"]),
    (
        &["tundra", "arctic", "ice", "glacier", "frost"],
        &["tundra", "arctic", "ice"],
    ),
    (
        &["volcano", "lava", "magma", "ember", "caldera"],
        &["volcano", "lava"],
    ),
    (
        &["meadow", "plains", "grass", "field", "pasture"],
        &["meadow", "plains"],
    ),
    (
        &["library", "books", "study", "archive"],
        &["library", "study"],
    ),
];

/// Returns consolidated per-biome presentation metadata for `biome_id` from the single canonical table.
#[must_use]
pub fn biome_presentation(biome_id: &str) -> BiomePresentation {
    if let Some(rule) = CANONICAL_BIOME_RULES.iter().find(|r| r.id == biome_id) {
        return rule.presentation;
    }
    DEFAULT_BIOME_PRESENTATION
}

/// Resolves per-biome presentation metadata for an active [`ResolvedTheme`].
///
/// Shipped biomes use their exact canonical Variant `#16` entry; custom user biome packs
/// deterministically derive rim glow, frame chrome, and status-pip cutout directly from their
/// resolved palette tokens so adding a custom biome pack never requires editing a hardcoded table.
#[must_use]
pub fn biome_presentation_for_theme(theme: &ResolvedTheme) -> BiomePresentation {
    if let Some(rule) = CANONICAL_BIOME_RULES
        .iter()
        .find(|r| r.id == theme.palette_id)
    {
        return rule.presentation;
    }
    let t = theme.tokens;
    BiomePresentation {
        frame_chrome: BiomeFrameChrome {
            border_width: t.border_px.max(2.0),
            outer_outline: t.bg,
            bevel_top_left: ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 48),
            bevel_bottom_right: ColorRgba::rgba(0, 0, 0, 115),
            soft_shadow_blur: 14.0,
            soft_shadow_color: ColorRgba::rgba(t.glow.r, t.glow.g, t.glow.b, 46),
        },
        rim_glow: t.accent,
        icon: PxIcon::BiomeAncientTemple,
        status_pip: BiomeStatusPipStyle::Default,
        status_pip_bg_cut: t.bg,
        auto_hat: BuddyHat::None,
        props: DEFAULT_ANCIENT_TEMPLE_PROPS,
        thought: DEFAULT_BIOME_PRESENTATION.thought,
        aliases: &[],
    }
}

/// Resolves canonical or community biome shorthand alias targets for `slug`.
#[must_use]
pub fn biome_alias_candidates(slug: &str) -> &'static [&'static str] {
    for rule in CANONICAL_BIOME_RULES {
        if rule.alias_triggers.contains(&slug) {
            return rule.alias_targets;
        }
    }
    for (triggers, targets) in EXTRA_BIOME_ALIAS_GROUPS {
        if triggers.contains(&slug) {
            return targets;
        }
    }
    &[]
}

/// Returns `true` when `slug` matches any known biome shorthand alias.
#[must_use]
pub fn is_known_biome_shorthand(slug: &str) -> bool {
    !biome_alias_candidates(slug).is_empty()
}

/// Fuzzy-matches a user query word against canonical biome synonyms (1-2 edit tolerance).
#[must_use]
pub fn fuzzy_biome_alias_match(word: &str) -> Option<&'static str> {
    // Check Halloween/non-default synonyms in deterministic canonical order.
    for rule in CANONICAL_BIOME_RULES {
        if rule
            .fuzzy_synonyms
            .iter()
            .any(|cand| is_fuzzy_word_match(word, cand))
        {
            return Some(rule.id);
        }
    }
    None
}

/// Returns `true` when `word` matches `candidate` exactly or within bounded Levenshtein distance.
#[must_use]
pub fn is_fuzzy_word_match(word: &str, candidate: &str) -> bool {
    const STOP_WORDS: &[&str] = &[
        "switch", "change", "select", "please", "make", "this", "that", "with", "from", "into",
        "open", "show", "mode", "buddy", "theme", "biome", "start", "turn",
    ];
    if word == candidate {
        return true;
    }
    if STOP_WORDS.contains(&word) {
        return false;
    }
    let w_len = word.chars().count();
    let c_len = candidate.chars().count();
    let max_dist = if w_len >= 7 && c_len >= 7 {
        2
    } else if w_len >= 5 && c_len >= 5 {
        1
    } else {
        0
    };
    max_dist > 0 && levenshtein(word, candidate) <= max_dist
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

// =========================================================================
// DisplayPackStore (4 narrow verbs + direct SlotCanvas ownership)
// =========================================================================

/// Declarative selection update routed into [`DisplayPackStore::apply_selection`].
#[derive(Debug, Clone, Default)]
pub struct DisplaySelectionUpdate {
    pub biome_id: Option<String>,
    pub color_scheme: Option<String>,
    pub custom_palette: Option<Option<Value>>,
    /// `Some(Some(raw))` applies declarative `mux.skin` JSON (fail-closed to minimal on error);
    /// `Some(None)` clears any active custom skin override or fallback.
    pub custom_skin_json: Option<Option<String>>,
    pub active_buddy_id: Option<String>,
    pub reduce_motion: Option<bool>,
}

/// Structured outcome returned by [`DisplayPackStore::apply_selection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplaySelectionOutcome {
    pub active_biome_id: String,
    pub active_color_scheme: String,
    pub active_skin_id: String,
    pub effective_chrome_style: ChromeStyle,
    pub biome_applied: bool,
    pub color_scheme_applied: bool,
    pub custom_palette_error: Option<String>,
    pub skin_outcome: Option<SkinApplyOutcome>,
    pub biome_changed: bool,
    pub inferred_color_scheme: Option<String>,
}

/// Single resolved display projection returned by [`DisplayPackStore::resolve_display`].
#[derive(Debug)]
pub struct ResolvedDisplay<'a> {
    pub theme: ResolvedTheme,
    pub presentation: BiomePresentation,
    pub ornaments: &'a [SkinOrnamentSpec],
    pub buddies: &'a BuddyCatalog,
    pub custom_skin_override: bool,
    pub skin_fallback_notice: Option<&'a str>,
    pub pack_rev: u64,
}

/// Single instance-local owner of runtime display packs, biome artwork, buddy catalog,
/// active display selection, declarative skin overrides, per-biome presentation rules,
/// and direct [`SlotCanvas`] SHM/ambient rendering.
#[derive(Debug)]
pub struct DisplayPackStore {
    palettes: PaletteRegistry,
    buddies: BuddyCatalog,
    slot_canvas: SlotCanvas,
    owo_home: Option<PathBuf>,
    active_biome_id: String,
    active_color_scheme: String,
    active_custom_palette: Option<Value>,
    active_buddy_id: String,
    reduce_motion: bool,
    /// Present whenever `mux.skin` was explicitly applied — either a validated custom spec
    /// (`custom_skin_override == true`) or fail-closed minimal default (`skin_fallback_notice.is_some()`).
    skin_override: Option<MuxSkin>,
    custom_skin_override: bool,
    skin_fallback_notice: Option<String>,
    pack_rev: u64,
    notices: Vec<String>,
    atlas_purged: bool,
}

impl Default for DisplayPackStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayPackStore {
    /// Creates an isolated instance-local store seeded with Biome #1 (`minimal` + 5 built-in color
    /// schemes), empty `BuddyCatalog`, and directly owned [`SlotCanvas`].
    #[must_use]
    pub fn new() -> Self {
        let bounds = LayoutRect {
            id: HABITAT_SLOT_ID.to_owned(),
            x: HABITAT_SLOT_X,
            y: HABITAT_SLOT_Y,
            width: HABITAT_SLOT_W,
            height: HABITAT_SLOT_H,
            kind: Some("slot".into()),
            extra: Map::new(),
        };
        Self {
            palettes: PaletteRegistry::new(),
            buddies: BuddyCatalog::new_empty(),
            slot_canvas: SlotCanvas::new(HABITAT_SLOT_ID, bounds),
            owo_home: None,
            active_biome_id: DEFAULT_BIOME.to_owned(),
            active_color_scheme: DEFAULT_COLOR_SCHEME.to_owned(),
            active_custom_palette: None,
            active_buddy_id: "owo_bot".to_owned(),
            reduce_motion: false,
            skin_override: None,
            custom_skin_override: false,
            skin_fallback_notice: None,
            pack_rev: 1,
            notices: Vec::new(),
            atlas_purged: false,
        }
    }

    // ---------------------------------------------------------------------
    // Verb 1: reload_packs
    // ---------------------------------------------------------------------

    /// Scans `owo_home` fail-closed (`O_NOFOLLOW`) for custom palettes, biome packs, buddy packs,
    /// and sprite packs, advancing `pack_rev` and synchronizing [`SlotCanvas::sync_pack_rev`]
    /// atomically while preserving Last-Known-Good (LKG) entries on invalid input.
    pub fn reload_packs(&mut self, owo_home: &Path, pack_rev: u64) -> RuntimePackLoadReport {
        self.owo_home = Some(owo_home.to_path_buf());
        if pack_rev > self.pack_rev {
            self.pack_rev = pack_rev;
        }
        let _ = self.slot_canvas.sync_pack_rev(self.pack_rev, None);
        let report = load_runtime_packs(
            owo_home,
            self.pack_rev,
            &mut self.palettes,
            &mut self.buddies,
        );
        self.notices = report.notices.clone();
        self.atlas_purged = false;
        report
    }

    /// Convenience alias for callers reloading at the store's current `pack_rev`.
    pub fn load_runtime_packs_from(&mut self, owo_home: &Path) -> RuntimePackLoadReport {
        let rev = self.pack_rev;
        self.reload_packs(owo_home, rev)
    }

    // ---------------------------------------------------------------------
    // Verb 2: apply_selection
    // ---------------------------------------------------------------------

    /// Single owner applying `display.biome`, `display.color_scheme`, `display.custom_palette`,
    /// declarative `mux.skin` override/fail-closed fallback, `active_buddy_id`, and `reduce_motion`.
    pub fn apply_selection(&mut self, update: DisplaySelectionUpdate) -> DisplaySelectionOutcome {
        let mut biome_applied = false;
        let mut biome_changed = false;
        let mut inferred_color_scheme = None;

        if let Some(raw_biome) = update.biome_id {
            let trimmed = raw_biome.trim();
            let (canonical_id, inferred) = if let Some(specific_scheme) =
                owo_packs::resolve_legacy_minimal_scheme_override(trimmed)
            {
                (DEFAULT_BIOME, Some(specific_scheme.to_owned()))
            } else if owo_packs::is_builtin_minimal_biome(trimmed) {
                (DEFAULT_BIOME, None)
            } else if self.palettes.get(trimmed).is_none()
                && self.palettes.get_color_scheme(trimmed).is_some()
            {
                (DEFAULT_BIOME, Some(trimmed.to_ascii_lowercase()))
            } else {
                (trimmed, None)
            };

            if self.palettes.get(canonical_id).is_some() {
                biome_applied = true;
                biome_changed = self.active_biome_id != canonical_id
                    || inferred
                        .as_deref()
                        .is_some_and(|s| self.active_color_scheme != s);
                self.active_biome_id = canonical_id.to_owned();
                if let Some(ref scheme) = inferred {
                    self.active_color_scheme = scheme.clone();
                }
                inferred_color_scheme = inferred;
                // Selecting a biome clears any prior custom `mux.skin` override/fallback.
                self.clear_custom_skin_override();
            }
        }

        let mut color_scheme_applied = false;
        if let Some(raw_scheme) = update.color_scheme {
            let norm = raw_scheme.trim().to_ascii_lowercase();
            if owo_packs::is_valid_color_scheme_slug(&norm) {
                self.active_color_scheme = norm;
                color_scheme_applied = true;
            }
        }

        let mut custom_palette_error = None;
        if let Some(palette_opt) = update.custom_palette {
            match palette_opt {
                None | Some(Value::Null) => {
                    self.active_custom_palette = None;
                }
                Some(val) => match owo_packs::validate_custom_palette_value(&val) {
                    Ok(_) => {
                        self.active_custom_palette = Some(val);
                    }
                    Err(err) => {
                        custom_palette_error = Some(err.to_three_part_message());
                    }
                },
            }
        }

        if let Some(buddy_id) = update.active_buddy_id {
            let trimmed = buddy_id.trim();
            if !trimmed.is_empty() {
                self.active_buddy_id = trimmed.to_owned();
            }
        }

        if let Some(reduce) = update.reduce_motion {
            self.reduce_motion = reduce;
            self.slot_canvas.set_reduce_motion(reduce);
        }

        let mut skin_outcome = None;
        if let Some(skin_opt) = update.custom_skin_json {
            match skin_opt {
                Some(raw) => {
                    skin_outcome = Some(self.apply_custom_skin_json(&raw));
                }
                None => {
                    self.clear_custom_skin_override();
                }
            }
        }

        let resolved = self.resolve_display();
        DisplaySelectionOutcome {
            active_biome_id: self.active_biome_id.clone(),
            active_color_scheme: self.active_color_scheme.clone(),
            active_skin_id: resolved.theme.skin,
            effective_chrome_style: resolved.theme.chrome_style,
            biome_applied,
            color_scheme_applied,
            custom_palette_error,
            skin_outcome,
            biome_changed,
            inferred_color_scheme,
        }
    }

    /// Parses and applies a declarative `mux.skin` JSON document fail-closed against this store's
    /// [`PaletteRegistry`]. On invalid JSON, forbidden fields, bad chrome tokens, or invalid
    /// ornaments, activates fail-closed minimal `clean-studio` / `slate-dark` (`0` ornaments +
    /// non-empty fallback notice) so `RenderScene`, `CaptureResult`, and `MuxRuntime::status()`
    /// never diverge.
    pub fn apply_custom_skin_json(&mut self, skin_raw: &str) -> SkinApplyOutcome {
        let mut skin = MuxSkin::boring_default();
        let parsed = MuxSkinSpec::from_json(skin_raw, &self.palettes);
        let outcome = skin.apply_spec(parsed);
        self.skin_fallback_notice = outcome.fallback_notice.clone();
        self.custom_skin_override = !outcome.fell_back_to_minimal;
        self.skin_override = Some(skin);
        outcome
    }

    /// Clears any custom `mux.skin` override or fallback notice so active biome rules apply directly.
    pub fn clear_custom_skin_override(&mut self) {
        self.skin_override = None;
        self.custom_skin_override = false;
        self.skin_fallback_notice = None;
    }

    // ---------------------------------------------------------------------
    // Verb 3: resolve_display
    // ---------------------------------------------------------------------

    /// Single read seam returning resolved tokens, chrome style, ornaments, decoded biome artwork,
    /// buddy catalog, and consolidated per-biome presentation metadata.
    #[must_use]
    pub fn resolve_display(&self) -> ResolvedDisplay<'_> {
        let (theme, ornaments): (ResolvedTheme, &[SkinOrnamentSpec]) =
            if let Some(ref skin) = self.skin_override {
                let spec = skin.spec();
                let is_pixel = spec.chrome_style == ChromeStyle::Pixel;
                let biome_art = if is_pixel {
                    self.palettes.biome_art(&spec.palette_id).cloned()
                } else {
                    None
                };
                let color_scheme = if is_pixel {
                    None
                } else {
                    Some(DEFAULT_COLOR_SCHEME.to_owned())
                };
                let theme = ResolvedTheme {
                    chrome_style: spec.chrome_style,
                    slot_mode: if is_pixel {
                        owo_packs::SlotMode::Habitat
                    } else {
                        owo_packs::SlotMode::Metrics
                    },
                    show_habitat: is_pixel,
                    skin: spec.id.clone(),
                    palette_id: spec.palette_id.clone(),
                    color_scheme,
                    short_label: spec.label.clone(),
                    label: spec.label.clone(),
                    tokens: spec.tokens,
                    biome_art,
                    fun_assets_loaded: 0,
                };
                let ornaments = if is_pixel {
                    skin.ornaments()
                } else {
                    &[]
                };
                (theme, ornaments)
            } else {
                let theme = self.palettes.resolve_with_scheme(
                    &self.active_biome_id,
                    Some(&self.active_color_scheme),
                    self.active_custom_palette.as_ref(),
                );
                (theme, &[])
            };

        let presentation = biome_presentation_for_theme(&theme);
        ResolvedDisplay {
            theme,
            presentation,
            ornaments,
            buddies: &self.buddies,
            custom_skin_override: self.custom_skin_override,
            skin_fallback_notice: self.skin_fallback_notice.as_deref(),
            pack_rev: self.pack_rev,
        }
    }

    // ---------------------------------------------------------------------
    // Verb 4: sync_slot_frame (+ direct SlotCanvas operations)
    // ---------------------------------------------------------------------

    /// Renders the owned [`SlotCanvas`] directly (`Ok(None)` when `!habitat_active`), polling any
    /// attached `ShmRegion` (`OWOS` binary or `ShmMinigameFrameView` JSON) and lazily recovering
    /// purged atlases on demand.
    pub fn sync_slot_frame(
        &mut self,
        now_ms: u64,
        habitat_active: bool,
    ) -> Result<Option<SlotDescriptor>, SlotCanvasError> {
        if !habitat_active {
            return self.slot_canvas.render(now_ms, false);
        }
        if self.atlas_purged {
            self.recover_purged_atlases();
        }
        self.slot_canvas.render(now_ms, true)
    }

    fn recover_purged_atlases(&mut self) {
        self.atlas_purged = false;
        if let Some(home) = self.owo_home.clone() {
            let _ = load_runtime_packs(
                &home,
                self.pack_rev,
                &mut self.palettes,
                &mut self.buddies,
            );
        }
        if let Some(sheet) = self.buddies.sheet_for_id(&self.active_buddy_id) {
            let _ = self.slot_canvas.sync_pack_rev(self.pack_rev, None);
            if let Ok(habitat_sheet) = AtlasSpriteSheet::new_grid(
                "buddy_habitat",
                self.pack_rev,
                sheet.width(),
                sheet.height(),
                sheet.cols(),
                sheet.rows(),
                sheet.rgba().to_vec(),
            ) {
                let _ = self.slot_canvas.atlas_mut().insert(habitat_sheet);
            }
        }
    }

    /// Maps an `SCM_RIGHTS`-received `stream.open` `Shm` file descriptor directly onto [`SlotCanvas`].
    pub fn attach_shm_fd(&mut self, fd: &OwnedFd) -> Result<(), SlotCanvasError> {
        self.slot_canvas.attach_shm_fd(fd)
    }

    /// Detaches any active `ShmRegion` from [`SlotCanvas`].
    pub fn detach_shm(&mut self) {
        self.slot_canvas.detach_shm();
    }

    /// Returns `true` when a `ShmRegion` is currently attached to [`SlotCanvas`].
    #[must_use]
    pub const fn is_shm_attached(&self) -> bool {
        self.slot_canvas.is_shm_attached()
    }

    /// Total malformed/corrupt SHM frames rejected fail-closed while preserving LKG.
    #[must_use]
    pub const fn corrupt_shm_frames(&self) -> u64 {
        self.slot_canvas.corrupt_shm_frames()
    }

    /// Active transport mode of the owned [`SlotCanvas`].
    #[must_use]
    pub fn transport_mode(&self) -> SlotTransportMode {
        self.slot_canvas.transport_mode()
    }

    /// Parses and installs a bounded `<= 4_096` B `StateTable` ambient slot descriptor.
    pub fn apply_ambient_json(&mut self, raw: &[u8]) -> Result<(), SlotCanvasError> {
        self.slot_canvas.apply_ambient_json(raw)
    }

    /// Projects `buddy.ambient` StateTable updates (`active_buddy_id` / `buddy_id`, `pack_rev`)
    /// directly into the store without duplicating state behind a mutex bridge.
    ///
    /// Returns `Ok(Some(new_rev))` when `pack_rev` advanced monotonically.
    pub fn apply_ambient_payload(
        &mut self,
        payload: &Map<String, Value>,
    ) -> Result<Option<u64>, SlotCanvasError> {
        let mut updated_rev = None;
        if let Some(bid) = payload
            .get("active_buddy_id")
            .or_else(|| payload.get("buddy_id"))
            .or_else(|| payload.get("active_buddy"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if self.active_buddy_id != bid {
                self.active_buddy_id = bid.to_owned();
            }
        }
        if let Some(rev) = payload.get("pack_rev").and_then(Value::as_u64) {
            if rev > self.pack_rev {
                self.pack_rev = rev;
                let _ = self.slot_canvas.sync_pack_rev(rev, None);
                updated_rev = Some(rev);
            }
        }
        Ok(updated_rev)
    }

    /// Advances `pack_rev` monotonically on the store and its owned [`SlotCanvas`].
    pub fn set_pack_rev(&mut self, pack_rev: u64) {
        if pack_rev > self.pack_rev {
            self.pack_rev = pack_rev;
        }
        let _ = self.slot_canvas.sync_pack_rev(pack_rev, None);
    }

    /// Evicts cached decoded buddy frames and `SlotCanvas` atlas textures under memory pressure;
    /// next active habitat frame recovers lazily.
    #[must_use]
    pub fn purge_atlas(&mut self) -> usize {
        let freed_slot = self.slot_canvas.atlas_mut().used_bytes();
        self.slot_canvas.atlas_mut().clear();
        let freed_frames = self.buddies.purge_decoded_frames();
        self.atlas_purged = true;
        freed_slot.saturating_add(freed_frames)
    }

    /// Current combined byte residency of the owned `SlotCanvas` atlas and buddy decoded-frame cache.
    #[must_use]
    pub fn atlas_used_bytes(&self) -> usize {
        self.slot_canvas
            .atlas()
            .used_bytes()
            .saturating_add(self.buddies.decoded_frame_bytes())
    }

    /// Direct read-only access to the owned [`SlotCanvas`].
    #[must_use]
    pub const fn slot_canvas(&self) -> &SlotCanvas {
        &self.slot_canvas
    }

    /// Direct mutable access to the owned [`SlotCanvas`].
    pub fn slot_canvas_mut(&mut self) -> &mut SlotCanvas {
        &mut self.slot_canvas
    }

    // ---------------------------------------------------------------------
    // Accessors
    // ---------------------------------------------------------------------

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
    pub fn owo_home(&self) -> Option<&Path> {
        self.owo_home.as_deref()
    }

    pub fn set_owo_home(&mut self, root: PathBuf) {
        self.owo_home = Some(root);
    }

    #[must_use]
    pub fn active_biome_id(&self) -> &str {
        &self.active_biome_id
    }

    #[must_use]
    pub fn active_color_scheme(&self) -> &str {
        &self.active_color_scheme
    }

    #[must_use]
    pub fn active_custom_palette(&self) -> Option<&Value> {
        self.active_custom_palette.as_ref()
    }

    #[must_use]
    pub fn active_buddy_id(&self) -> &str {
        &self.active_buddy_id
    }

    /// Returns the single cached decoded [`AtlasSpriteSheet`] for `active_buddy_id`, if loaded.
    #[must_use]
    pub fn active_buddy_sheet(&self) -> Option<AtlasSpriteSheet> {
        self.buddies.sheet_for_id(&self.active_buddy_id)
    }

    #[must_use]
    pub const fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    pub fn set_reduce_motion(&mut self, reduce: bool) {
        self.reduce_motion = reduce;
        self.slot_canvas.set_reduce_motion(reduce);
    }

    #[must_use]
    pub const fn custom_skin_override(&self) -> bool {
        self.custom_skin_override
    }

    #[must_use]
    pub fn skin_fallback_notice(&self) -> Option<&str> {
        self.skin_fallback_notice.as_deref()
    }

    /// Returns the active resolved skin ID (`clean-studio`, `pixel-biome`, or custom skin ID).
    #[must_use]
    pub fn active_skin_id(&self) -> String {
        self.resolve_display().theme.skin
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.pack_rev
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
        custom_palette: Option<&Value>,
    ) -> ResolvedTheme {
        self.palettes
            .resolve_with_scheme(biome_id, color_scheme, custom_palette)
    }

    /// Returns all Biome #1 color scheme presets registered in this instance.
    #[must_use]
    pub fn color_schemes(&self) -> &[owo_packs::ColorSchemePreset] {
        self.palettes.color_schemes()
    }

    /// Selects a Biome #1 (`minimal`) color scheme preset (`slate-dark`, `graphite`, `paper-light`,
    /// `nord-clean`, `high-contrast`, user preset, or `custom`).
    pub fn select_color_scheme(&mut self, scheme_id: &str) -> bool {
        let norm = scheme_id.trim().to_ascii_lowercase();
        if !owo_packs::is_valid_color_scheme_slug(&norm) {
            return false;
        }
        let known = norm == owo_packs::CUSTOM_COLOR_SCHEME_ID
            || self.palettes.get_color_scheme(&norm).is_some();
        if !known {
            return false;
        }
        self.active_biome_id = DEFAULT_BIOME.to_owned();
        self.active_color_scheme = norm;
        self.clear_custom_skin_override();
        true
    }

    /// Applies `display.color_scheme` without mutating `display.biome`.
    pub fn apply_color_scheme_from_config(&mut self, scheme_id: &str) -> bool {
        let norm = scheme_id.trim().to_ascii_lowercase();
        if !owo_packs::is_valid_color_scheme_slug(&norm) {
            return false;
        }
        self.active_color_scheme = norm;
        true
    }

    /// Validates and applies `display.custom_palette` fail-closed.
    pub fn apply_custom_palette_from_config(
        &mut self,
        palette: Option<Value>,
    ) -> Result<(), String> {
        match palette {
            None | Some(Value::Null) => {
                self.active_custom_palette = None;
                Ok(())
            }
            Some(val) => {
                owo_packs::validate_custom_palette_value(&val)
                    .map_err(|err| err.to_three_part_message())?;
                self.active_custom_palette = Some(val);
                Ok(())
            }
        }
    }

    /// Returns the default minimal skin ID (`clean-studio`).
    #[must_use]
    pub const fn default_skin_id() -> &'static str {
        DEFAULT_BORING_SKIN
    }
}
