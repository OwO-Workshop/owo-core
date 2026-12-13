//! Variant `#16` GPUI Shell coordinator (`OwO-Workshop/owo-core-v2#10`, `#65`).
//!
//! Unifies [`PaletteRegistry`], [`TopBarState`], [`LeftRailState`], [`PtyStreamTerminal`],
//! [`RightPanelState`], [`MonitorWireState`], [`SettingsViewState`], real `512x256` PNG-32
//! buddy sheets, and the 6 biome/buddy [`MuxSlotBridge`] slots into a single pure scene
//! builder + interactive input router shared by headless (`mux.capture`) and live AppKit
//! (`OwoMuxView`) surfaces with 100% pixel parity and strict §3.4 layout invariance.

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::{
    CaptureRequest, CaptureResult, Clock, CtlError, InjectBatchParams, InjectEvent, LayoutRect,
};
use serde_json::json;

use crate::atlas_cache::{decode_png_rgba, AtlasError, AtlasSpriteSheet};
use crate::clock::is_within_window;
use crate::headless::{
    resolve_owo_home, DispatchedInput, HeadlessMuxHost, InputInjector, DOUBLE_TAP_WINDOW_MS,
    HOLD_DELETE_THRESHOLD_MS, LEFT_RAIL_WIDTH, RIGHT_PANEL_WIDTH, SHELL_GAP_X, SHELL_GAP_Y,
    SHELL_PAD_X, SHELL_PAD_Y, STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use crate::left_rail::{
    KeybarKeyId, LeftRailState, SessionLinkState, SessionStatus, KEYBAR_ROWS, KEYCAP_GAP,
    KEYCAP_HEIGHT,
};
use crate::monitor_wire::MonitorWireState;
use crate::palette::{PaletteRegistry, ResolvedTheme, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
use crate::render_target::{
    BoringSlotBridge, ColorRgba, MuxRenderTarget, MuxSlotBridge, RenderError, RenderScene,
    SceneQuad, SceneSprite, SceneText, TextAlign, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE,
    DEFAULT_CAPTURE_WIDTH,
};
use crate::right_panel::{RightPanelState, RightPanelTab};
use crate::settings_view::SettingsViewState;
use crate::terminal_pane::{PtyStreamTerminal, ResizeRequest, TelemetryStripData, TerminalError};
use crate::top_bar::{AuthProviderStatus, TopBarState};
use crate::{resolve_display_mode, DisplayMode, MonitorOverlay};

const EMBEDDED_OWO_BOT_SHEET: &[u8] = include_bytes!("../../../spec/buddies/owo_bot/sheet.png");
const EMBEDDED_PINCER_SHEET: &[u8] = include_bytes!("../../../spec/buddies/pincer/sheet.png");

/// Canonical `512x256` PNG-32 buddy sprite sheet grid (`8` columns x `4` rows of `64x64` frames).
pub const BUDDY_SHEET_COLS: u32 = 8;
pub const BUDDY_SHEET_ROWS: u32 = 4;

/// Loads a real `512x256` RGBA8 PNG-32 buddy sprite sheet (`8x4` `64x64` frames).
///
/// Lookup order:
/// 1. `<owo_home>/buddy/global/buddies/<buddy_id>/sheet.png` (respecting `OWO_HOME` / `$HOME/.owo`)
/// 2. Embedded workspace fallback (`spec/buddies/owo_bot/sheet.png` or `pincer/sheet.png`).
pub fn load_buddy_sprite_sheet(
    owo_home: Option<&Path>,
    buddy_id: &str,
    pack_rev: u64,
) -> Result<AtlasSpriteSheet, AtlasError> {
    let safe_id = if !buddy_id.is_empty()
        && buddy_id.len() <= 48
        && buddy_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        buddy_id
    } else {
        "owo_bot"
    };

    if let Ok(root) = resolve_owo_home(owo_home) {
        let candidate = root
            .join("buddy")
            .join("global")
            .join("buddies")
            .join(safe_id)
            .join("sheet.png");
        if let Ok(bytes) = fs::read(&candidate) {
            if let Ok((w, h, rgba)) = decode_png_rgba(&bytes) {
                if let Ok(sheet) = AtlasSpriteSheet::new_grid(
                    safe_id,
                    pack_rev,
                    w,
                    h,
                    BUDDY_SHEET_COLS,
                    BUDDY_SHEET_ROWS,
                    rgba,
                ) {
                    return Ok(sheet);
                }
            }
        }
    }

    let fallback_bytes = if safe_id == "pincer" {
        EMBEDDED_PINCER_SHEET
    } else {
        EMBEDDED_OWO_BOT_SHEET
    };
    let (w, h, rgba) = decode_png_rgba(fallback_bytes)?;
    AtlasSpriteSheet::new_grid(
        safe_id,
        pack_rev,
        w,
        h,
        BUDDY_SHEET_COLS,
        BUDDY_SHEET_ROWS,
        rgba,
    )
}

/// Exact Variant `#16` shell pane rectangles (`12px` top/bottom, `14px` left/right, `10px`/`12px` gaps).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct V16ShellLayout {
    pub top_bar: [f64; 4],
    pub left_rail: [f64; 4],
    pub habitat: [f64; 4],
    pub terminal: [f64; 4],
    pub right_panel: Option<[f64; 4]>,
}

/// Computes exact Variant `#16` pane bounds (`100%` identical across Boring & Fun modes per §3.4).
#[must_use]
pub fn compute_v16_layout(
    logical_width: u32,
    logical_height: u32,
    right_panel_open: bool,
) -> V16ShellLayout {
    let w = f64::from(logical_width);
    let h = f64::from(logical_height);
    let pad_x = SHELL_PAD_X.min((w * 0.1).max(0.0));
    let pad_y = SHELL_PAD_Y.min((h * 0.1).max(0.0));
    let inner_w = (w - pad_x * 2.0).max(1.0);
    let top_h = TOP_BAR_HEIGHT.min((h - pad_y * 2.0).max(1.0));
    let ws_y = pad_y + top_h + SHELL_GAP_Y;
    let ws_h = (h - ws_y - pad_y).max(1.0);

    let left_w = LEFT_RAIL_WIDTH.min(inner_w * 0.4);
    let right_w = if right_panel_open {
        RIGHT_PANEL_WIDTH.min(inner_w * 0.4)
    } else {
        0.0
    };
    let term_x = pad_x + left_w + SHELL_GAP_X;
    let term_w = if right_panel_open {
        (inner_w - left_w - right_w - SHELL_GAP_X * 2.0).max(1.0)
    } else {
        (inner_w - left_w - SHELL_GAP_X).max(1.0)
    };
    let right_panel = if right_panel_open {
        Some([pad_x + inner_w - right_w, ws_y, right_w, ws_h])
    } else {
        None
    };

    let rail_pad = 10.0;
    let habitat = [
        pad_x + rail_pad,
        ws_y + rail_pad,
        (left_w - rail_pad * 2.0).max(32.0),
        STATUS_STRIP_HEIGHT,
    ];

    V16ShellLayout {
        top_bar: [pad_x, pad_y, inner_w, top_h],
        left_rail: [pad_x, ws_y, left_w, ws_h],
        habitat,
        terminal: [term_x, ws_y, term_w, ws_h],
        right_panel,
    }
}

/// Computes active VT100 terminal `(cols, rows)` fitting the Variant `#16` terminal viewport.
#[must_use]
pub fn terminal_grid_for_viewport(
    logical_width: u32,
    logical_height: u32,
    right_panel_open: bool,
) -> (u16, u16) {
    let layout = compute_v16_layout(logical_width, logical_height, right_panel_open);
    let [_, _, tw, th] = layout.terminal;
    // Matches `terminal_pane.rs`: 10px pane padding, 10px grid inset, 8.06px cell width, 19px line height,
    // minus 42px composer + 28px telemetry + 2*8px gaps.
    let grid_w = (tw - 40.0).max(8.06);
    let grid_h = (th - 120.0).max(19.0);
    let cols = ((grid_w / 8.06).floor() as u32).clamp(20, 320) as u16;
    let rows = ((grid_h / 19.0).floor() as u32).clamp(6, 120) as u16;
    (cols, rows)
}

/// Outbound PTY intent queued by [`BoringShell`] for [`crate::runtime_bridge::MuxRuntime`] to send to `owo-ptyd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyShellAction {
    CreateSession {
        session_id: String,
        title: String,
        cols: u16,
        rows: u16,
    },
    ResizeSession {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    ReconnectActive {
        session_id: String,
    },
}

/// Canonical 6 biome/buddy slots delegating strictly through [`MuxSlotBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MuxSlotId {
    Backdrop = 0,
    TopChrome = 1,
    HabitatStrip = 2,
    LeftChrome = 3,
    TerminalChrome = 4,
    RightChrome = 5,
}

impl MuxSlotId {
    pub const ALL: [Self; 6] = [
        Self::Backdrop,
        Self::TopChrome,
        Self::HabitatStrip,
        Self::LeftChrome,
        Self::TerminalChrome,
        Self::RightChrome,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backdrop => "backdrop",
            Self::TopChrome => "top_chrome",
            Self::HabitatStrip => "status_strip",
            Self::LeftChrome => "left_chrome",
            Self::TerminalChrome => "terminal_chrome",
            Self::RightChrome => "right_chrome",
        }
    }
}

/// Adapter A live macOS AppKit / `OwoMuxView` window host seam.
pub trait WindowSurfaceSeam {
    fn logical_size(&self) -> (u32, u32);
    fn backing_scale(&self) -> f64;
    fn present_scene(&mut self, scene: &RenderScene) -> Result<(), RenderError>;
}

/// Summary returned by [`BoringShell::inject_batch`].
#[derive(Debug, Clone, PartialEq)]
pub struct ShellInjectOutcome {
    pub dispatched: Vec<DispatchedInput>,
    pub end_clock_ms: u64,
    pub focused_id: Option<String>,
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub helper_modal_open: bool,
    pub session_picker_open: bool,
    pub auth_popover_open: bool,
    pub right_panel_open: bool,
    pub hold_delete_triggered: bool,
}

#[derive(Debug, Clone, Copy)]
struct CommandPaletteEntry {
    id: &'static str,
    label: &'static str,
    shortcut: &'static str,
}

const COMMAND_PALETTE_ENTRIES: &[CommandPaletteEntry] = &[
    CommandPaletteEntry {
        id: "new_session",
        label: "New Terminal Session",
        shortcut: "⌘N",
    },
    CommandPaletteEntry {
        id: "toggle_right_panel",
        label: "Toggle Right Panel (Tickets / Speak / Files)",
        shortcut: "⌘B",
    },
    CommandPaletteEntry {
        id: "open_monitor",
        label: "Open System Monitor",
        shortcut: "⌘M",
    },
    CommandPaletteEntry {
        id: "open_wire",
        label: "Open Control Plane Wire Inspector",
        shortcut: "⌘M ×2",
    },
    CommandPaletteEntry {
        id: "open_auth",
        label: "Switch Auth Profile",
        shortcut: "⌘U",
    },
    CommandPaletteEntry {
        id: "open_settings",
        label: "Open Unified OwO Settings",
        shortcut: "⌘/",
    },
    CommandPaletteEntry {
        id: "open_session_picker",
        label: "Open Session Picker",
        shortcut: "⌘P",
    },
    CommandPaletteEntry {
        id: "toggle_display_mode",
        label: "Toggle Fun / Boring Display Mode",
        shortcut: "⌘⇧F",
    },
];

/// Variant `#16` GPUI Shell state machine and pure scene builder.
pub struct BoringShell {
    palette_registry: PaletteRegistry,
    requested_mode: DisplayMode,
    buddy_installed: bool,
    boring_palette_id: String,
    fun_biome_id: String,
    pack_rev: u64,
    buddy_sheet: Option<AtlasSpriteSheet>,
    top_bar: TopBarState,
    left_rail: LeftRailState,
    terminal: PtyStreamTerminal,
    right_panel: RightPanelState,
    monitor_wire: MonitorWireState,
    settings: SettingsViewState,
    command_palette_open: bool,
    command_palette_query: String,
    helper_modal_open: bool,
    session_picker_open: bool,
    focused_id: Option<String>,
    hold_delete_triggered: bool,
    last_tap: Option<(String, Vec<String>, u64)>,
    pending_quick_session: Option<(String, String)>,
    pending_pty_actions: Vec<PtyShellAction>,
    slots: [Box<dyn MuxSlotBridge>; 6],
}

impl Default for BoringShell {
    fn default() -> Self {
        Self::new()
    }
}

impl BoringShell {
    /// Boots into 100% Boring Variant `#16` (`clean-studio` / `slate-dark`, `0` Fun assets).
    #[must_use]
    pub fn new() -> Self {
        let left_rail = LeftRailState::default_seeded();
        let active_id = left_rail.active_session_id().to_owned();
        let terminal = PtyStreamTerminal::default_80x24(active_id);
        Self {
            palette_registry: PaletteRegistry::new(),
            requested_mode: DisplayMode::Boring,
            buddy_installed: false,
            boring_palette_id: DEFAULT_BORING_PALETTE.to_owned(),
            fun_biome_id: DEFAULT_FUN_BIOME.to_owned(),
            pack_rev: 1,
            buddy_sheet: None,
            top_bar: TopBarState::default_boring(),
            left_rail,
            terminal,
            right_panel: RightPanelState::default_seeded(),
            monitor_wire: MonitorWireState::new(),
            settings: SettingsViewState::with_core_defaults(),
            command_palette_open: false,
            command_palette_query: String::new(),
            helper_modal_open: false,
            session_picker_open: false,
            focused_id: Some("terminal_viewport".into()),
            hold_delete_triggered: false,
            last_tap: None,
            pending_quick_session: None,
            pending_pty_actions: Vec::new(),
            slots: [
                Box::new(BoringSlotBridge),
                Box::new(BoringSlotBridge),
                Box::new(BoringSlotBridge),
                Box::new(BoringSlotBridge),
                Box::new(BoringSlotBridge),
                Box::new(BoringSlotBridge),
            ],
        }
    }

    #[must_use]
    pub const fn effective_display_mode(&self) -> DisplayMode {
        resolve_display_mode(self.requested_mode, self.buddy_installed)
    }

    #[must_use]
    pub const fn buddy_installed(&self) -> bool {
        self.buddy_installed
    }

    pub fn set_buddy_installed(&mut self, installed: bool) {
        self.buddy_installed = installed;
        self.settings.set_buddy_installed(installed);
        if !installed {
            self.requested_mode = DisplayMode::Boring;
            self.buddy_sheet = None;
        }
    }

    /// Switches requested display mode; fails closed to [`DisplayMode::Boring`] when `!buddy_installed`.
    pub fn set_display_mode(&mut self, requested: DisplayMode) -> DisplayMode {
        let effective = resolve_display_mode(requested, self.buddy_installed);
        self.requested_mode = effective;
        if effective == DisplayMode::Boring {
            self.buddy_sheet = None;
        }
        effective
    }

    #[must_use]
    pub fn resolved_theme(&self) -> ResolvedTheme {
        self.palette_registry.resolve(
            self.requested_mode,
            &self.boring_palette_id,
            &self.fun_biome_id,
            self.buddy_installed,
        )
    }

    #[must_use]
    pub fn skin(&self) -> String {
        self.resolved_theme().skin
    }

    #[must_use]
    pub fn palette_id(&self) -> &str {
        match self.effective_display_mode() {
            DisplayMode::Boring => &self.boring_palette_id,
            DisplayMode::Fun => &self.fun_biome_id,
        }
    }

    /// Always returns `0` in Boring mode (base `owo-mux` never loads Fun sprites/biomes/audio).
    #[must_use]
    pub fn fun_assets_loaded(&self) -> usize {
        self.palette_registry
            .loaded_fun_asset_count(self.effective_display_mode())
    }

    pub fn select_boring_palette(&mut self, id: &str) -> bool {
        if self
            .palette_registry
            .get(crate::palette::PaletteKind::Boring, id)
            .is_some()
        {
            self.boring_palette_id = id.to_owned();
            true
        } else {
            false
        }
    }

    pub fn select_fun_biome(&mut self, id: &str) -> bool {
        if self
            .palette_registry
            .get(crate::palette::PaletteKind::Fun, id)
            .is_some()
        {
            self.fun_biome_id = id.to_owned();
            true
        } else {
            false
        }
    }

    /// Cycles the active Boring palette or Fun biome by `delta` (`-1` prev, `+1` next).
    pub fn step_palette(&mut self, delta: isize) -> String {
        match self.effective_display_mode() {
            DisplayMode::Boring => {
                let ids: Vec<String> = self
                    .palette_registry
                    .boring_palettes()
                    .into_iter()
                    .map(|p| p.id.clone())
                    .collect();
                if let Some(next) = cycle_id(&ids, &self.boring_palette_id, delta) {
                    self.boring_palette_id = next;
                }
                self.boring_palette_id.clone()
            }
            DisplayMode::Fun => {
                let ids: Vec<String> = self
                    .palette_registry
                    .fun_biomes()
                    .into_iter()
                    .map(|p| p.id.clone())
                    .collect();
                if let Some(next) = cycle_id(&ids, &self.fun_biome_id, delta) {
                    self.fun_biome_id = next;
                }
                self.fun_biome_id.clone()
            }
        }
    }

    /// Plugs a custom [`MuxSlotBridge`] into one of the 6 biome/buddy slots.
    pub fn register_slot_bridge(&mut self, slot: MuxSlotId, bridge: Box<dyn MuxSlotBridge>) {
        self.slots[slot as usize] = bridge;
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        if pack_rev > self.pack_rev {
            self.pack_rev = pack_rev;
        }
        for slot in &mut self.slots {
            slot.on_pack_rev(pack_rev);
        }
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.pack_rev
    }

    /// Supplies a decoded `512x256` PNG-32 buddy sheet for Fun mode sprites (ignored when Boring).
    pub fn set_buddy_sheet(&mut self, sheet: Option<AtlasSpriteSheet>) {
        if self.effective_display_mode() == DisplayMode::Fun {
            self.buddy_sheet = sheet;
        } else {
            self.buddy_sheet = None;
        }
    }

    /// Live `Command` modifier hold state for left-rail keybar highlight.
    #[must_use]
    pub const fn cmd_held(&self) -> bool {
        self.left_rail.cmd_held
    }

    pub fn set_cmd_held(&mut self, held: bool) {
        self.left_rail.cmd_held = held;
    }

    /// Scrolls the active terminal scrollback viewport (`delta_lines > 0` scrolls up into history).
    pub fn scroll_terminal(&mut self, delta_lines: isize) {
        self.terminal.scroll_lines(delta_lines);
    }

    /// Returns the live `#v16Telemetry` strip snapshot (`CTX/5H/7D/CPU/RAM/SSD`).
    #[must_use]
    pub const fn telemetry(&self) -> &TelemetryStripData {
        self.terminal.telemetry()
    }

    /// Updates live `#v16Telemetry` strip values (`CTX/5H/7D/CPU/RAM/SSD`).
    pub fn set_telemetry(&mut self, snapshot: TelemetryStripData) {
        self.terminal.set_telemetry(snapshot);
    }

    /// Drains queued PTY actions (`session_create`, `session_resize`, `reconnect`) for `owod` dispatch.
    pub fn take_pty_actions(&mut self) -> Vec<PtyShellAction> {
        std::mem::take(&mut self.pending_pty_actions)
    }

    #[must_use]
    pub const fn top_bar(&self) -> &TopBarState {
        &self.top_bar
    }

    pub fn top_bar_mut(&mut self) -> &mut TopBarState {
        &mut self.top_bar
    }

    #[must_use]
    pub const fn left_rail(&self) -> &LeftRailState {
        &self.left_rail
    }

    pub fn left_rail_mut(&mut self) -> &mut LeftRailState {
        &mut self.left_rail
    }

    #[must_use]
    pub const fn terminal(&self) -> &PtyStreamTerminal {
        &self.terminal
    }

    pub fn terminal_mut(&mut self) -> &mut PtyStreamTerminal {
        &mut self.terminal
    }

    #[must_use]
    pub const fn right_panel(&self) -> &RightPanelState {
        &self.right_panel
    }

    pub fn right_panel_mut(&mut self) -> &mut RightPanelState {
        &mut self.right_panel
    }

    #[must_use]
    pub const fn monitor_wire(&self) -> &MonitorWireState {
        &self.monitor_wire
    }

    pub fn monitor_wire_mut(&mut self) -> &mut MonitorWireState {
        &mut self.monitor_wire
    }

    #[must_use]
    pub const fn settings(&self) -> &SettingsViewState {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut SettingsViewState {
        &mut self.settings
    }

    #[must_use]
    pub const fn palette_registry(&self) -> &PaletteRegistry {
        &self.palette_registry
    }

    pub fn palette_registry_mut(&mut self) -> &mut PaletteRegistry {
        &mut self.palette_registry
    }

    pub fn attach_active_pty_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        self.terminal.attach_stream(stream)?;
        let mut tele = *self.terminal.telemetry();
        tele.link_offline = false;
        self.terminal.set_telemetry(tele);
        Ok(())
    }

    pub fn poll_active_terminal(&mut self) -> Result<usize, TerminalError> {
        self.terminal.poll_output()
    }

    pub fn send_terminal_input(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        self.terminal.send_input(bytes)
    }

    pub fn resize_active_terminal(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<ResizeRequest, TerminalError> {
        let req = self.terminal.resize(cols, rows)?;
        self.pending_pty_actions
            .push(PtyShellAction::ResizeSession {
                session_id: req.session_id.clone(),
                cols: req.cols,
                rows: req.rows,
            });
        Ok(req)
    }

    /// Lazily resolves a `64x64` buddy sprite frame strictly in Fun mode (`None` in Boring mode).
    fn active_buddy_sprite(&mut self, mode: DisplayMode, now_ms: u64) -> Option<SceneSprite> {
        if mode != DisplayMode::Fun {
            return None;
        }
        if self.buddy_sheet.is_none() {
            if let Ok(sheet) = load_buddy_sprite_sheet(None, "owo_bot", self.pack_rev) {
                self.buddy_sheet = Some(sheet);
            }
        }
        let sheet = self.buddy_sheet.as_ref()?;
        let frame_idx = ((now_ms / 180) % u64::from(sheet.cols().max(1))) as u32;
        let (_, _, tex_w, tex_h) = sheet.frame_rect(frame_idx);
        let rgba = sheet.extract_frame_rgba(frame_idx);
        Some(SceneSprite {
            id: "buddy_active_frame".into(),
            x: 0.0,
            y: 0.0,
            width: 40.0,
            height: 40.0,
            tex_w,
            tex_h,
            flip_x: false,
            rgba_pixels: Arc::new(rgba),
            z_layer: crate::render_target::Z_PANEL,
        })
    }

    /// Pure Wave B scene & hit-rect assembly without touching slot bridges (used for hit testing).
    fn build_hit_rects(&self, logical_width: u32, logical_height: u32) -> Vec<LayoutRect> {
        let theme = self.resolved_theme();
        let mut scratch_scene = RenderScene::new(
            logical_width,
            logical_height,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.mode,
        );
        let mut hit_rects = Vec::with_capacity(96);
        self.append_primary_panes(
            logical_width,
            logical_height,
            &theme,
            None,
            &mut scratch_scene,
            &mut hit_rects,
        );
        self.append_overlays_and_modals(
            logical_width,
            logical_height,
            &theme,
            &mut scratch_scene,
            &mut hit_rects,
        );
        hit_rects
    }

    fn append_primary_panes(
        &self,
        logical_width: u32,
        logical_height: u32,
        theme: &ResolvedTheme,
        buddy_sprite: Option<&SceneSprite>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);

        // 1. Top Bar (46px, 14px/12px outer padding)
        let [tx, ty, tw, th] = layout.top_bar;
        hit_rects.push(make_rect("top_bar", "chrome", tx, ty, tw, th));
        self.top_bar
            .append_top_bar_scene(tx, ty, tw, th, theme, scene, hit_rects);

        // 2. Left Rail (288px)
        let [lx, ly, lw, lh] = layout.left_rail;
        hit_rects.push(make_rect("left_rail", "chrome", lx, ly, lw, lh));
        let pad = 10.0;
        let inner_w = (lw - pad * 2.0).max(32.0);
        let keybar_h = (7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 5.0)
            .min((lh - pad * 2.0).max(24.0));
        let keybar_y = (ly + lh - pad - keybar_h).max(ly + pad);
        hit_rects.push(make_rect(
            "keybar",
            "keybar",
            lx + pad,
            keybar_y,
            inner_w,
            keybar_h,
        ));
        let lr_hit_start = hit_rects.len();
        self.left_rail.append_left_rail_scene(
            lx,
            ly,
            lw,
            lh,
            theme,
            theme.mode,
            self.buddy_installed,
            self.pack_rev,
            buddy_sprite,
            self.left_rail.cmd_held,
            scene,
            hit_rects,
        );
        // Ensure clickable `habitat_bubble` sits above its parent `habitat_stage` in reverse hit-testing.
        if let (Some(b_rel), Some(s_rel)) = (
            hit_rects[lr_hit_start..]
                .iter()
                .position(|r| r.id == "habitat_bubble"),
            hit_rects[lr_hit_start..]
                .iter()
                .position(|r| r.id == "habitat_stage"),
        ) {
            if b_rel < s_rel {
                hit_rects.swap(lr_hit_start + b_rel, lr_hit_start + s_rel);
            }
        }

        // 3. Center Terminal + Composer + #v16Telemetry Strip
        let [cx, cy, cw, ch] = layout.terminal;
        self.terminal
            .append_terminal_scene(cx, cy, cw, ch, theme, scene, hit_rects);

        // 4. Right Panel (316px when open)
        if let Some([rx, ry, rw, rh]) = layout.right_panel {
            self.right_panel
                .append_right_panel_scene(rx, ry, rw, rh, theme, scene, hit_rects);
        }
    }

    fn append_overlays_and_modals(
        &self,
        logical_width: u32,
        logical_height: u32,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let w = f64::from(logical_width);
        let h = f64::from(logical_height);
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
        let [tx, ty, tw, th] = layout.top_bar;
        let pop_y = ty + th;
        let pop_h = (h - pop_y).max(1.0);

        // Top Bar Popovers (Auth Cmd+U / Palette & Biome)
        self.top_bar
            .append_popover_scene(tx, pop_y, tw, pop_h, theme, scene, hit_rects);

        let any_modal_open = self.command_palette_open
            || self.helper_modal_open
            || self.session_picker_open
            || self.monitor_wire.mode() != MonitorOverlay::Closed
            || self.settings.is_open;
        if any_modal_open {
            // Scrim hit target absorbs and dismisses clicks outside open centered modals.
            hit_rects.push(make_rect("modal_scrim", "modal_scrim", 0.0, 0.0, w, h));
        }

        // Rich 0xProto Command Palette (Cmd+K)
        if self.command_palette_open {
            self.append_command_palette_modal(w, h, theme, scene, hit_rects);
        }

        // Rich 0xProto Keyboard Helper (Cmd+? / Cmd+K x2)
        if self.helper_modal_open {
            self.append_helper_modal(w, h, theme, scene, hit_rects);
        }

        // Rich 0xProto Session Picker (Cmd+P / Cmd+N x2)
        if self.session_picker_open {
            self.append_session_picker_modal(w, h, theme, scene, hit_rects);
        }

        // Centered 680px System Monitor (Cmd+M) / Wire Inspector (Cmd+M x2)
        self.monitor_wire
            .append_modal_scene(w, h, theme, scene, hit_rects);

        // Centered 780px Unified OwO Settings (Cmd+/)
        self.settings
            .append_settings_modal_scene(w, h, theme, scene, hit_rects);
    }

    fn append_command_palette_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let modal_w = 540.0_f64.min((viewport_w - 48.0).max(180.0));
        let modal_h = 340.0_f64.min((viewport_h - 64.0).max(160.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let my = (SHELL_PAD_Y + TOP_BAR_HEIGHT + 44.0).min((viewport_h - modal_h - 16.0).max(12.0));

        scene.push_quad(SceneQuad::new(
            "cmd_palette_scrim",
            "scrim",
            0.0,
            0.0,
            viewport_w,
            viewport_h,
            ColorRgba::rgba(0, 0, 0, 140),
        ));
        let modal = SceneQuad::new(
            "command_palette",
            "overlay",
            mx,
            my,
            modal_w,
            modal_h,
            t.panel,
        )
        .with_border(t.border_hi, 2.0)
        .with_shadow(8.0, 8.0, 190);
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                34.0,
                t.panel_2,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_text(SceneText {
            id: "cmd_palette_title".into(),
            x: mx + 14.0,
            y: my + 8.0,
            width: modal_w - 64.0,
            height: 20.0,
            text: "COMMAND PALETTE · ⌘K".into(),
            font_size: 11.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        let close = SceneQuad::new(
            "cmd_palette_close",
            "modal_close",
            mx + modal_w - 32.0,
            my + 7.0,
            22.0,
            22.0,
            t.surface,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        scene.push_text(SceneText {
            id: "cmd_palette_close_x".into(),
            x: mx + modal_w - 32.0,
            y: my + 7.0,
            width: 22.0,
            height: 22.0,
            text: "×".into(),
            font_size: 12.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        let search_y = my + 44.0;
        let search_quad = SceneQuad::new(
            "cmd_palette_search",
            "input",
            mx + 12.0,
            search_y,
            modal_w - 24.0,
            28.0,
            t.term_bg,
        )
        .with_border(t.accent, 1.0);
        hit_rects.push(search_quad.to_layout_rect());
        scene.push_quad(search_quad);
        let query_txt = if self.command_palette_query.is_empty() {
            "Type a command...".to_owned()
        } else {
            self.command_palette_query.clone()
        };
        scene.push_text(SceneText {
            id: "cmd_palette_query".into(),
            x: mx + 20.0,
            y: search_y + 5.0,
            width: modal_w - 40.0,
            height: 18.0,
            text: query_txt,
            font_size: 10.5,
            bold: false,
            color: if self.command_palette_query.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        let q = self.command_palette_query.trim().to_ascii_lowercase();
        let mut row_y = search_y + 36.0;
        let max_y = my + modal_h - 10.0;
        for (idx, item) in COMMAND_PALETTE_ENTRIES
            .iter()
            .filter(|e| {
                q.is_empty() || e.label.to_ascii_lowercase().contains(&q) || e.id.contains(&q)
            })
            .enumerate()
        {
            if row_y + 28.0 > max_y {
                break;
            }
            let row_id = format!("cmd_palette_item_{}", item.id);
            let row_quad = SceneQuad::new(
                &row_id,
                "modal_item",
                mx + 12.0,
                row_y,
                modal_w - 24.0,
                26.0,
                if idx == 0 { t.panel_2 } else { t.surface },
            )
            .with_border(if idx == 0 { t.accent } else { t.border }, 1.0);
            hit_rects.push(row_quad.to_layout_rect());
            scene.push_quad(row_quad);
            scene.push_text(SceneText {
                id: format!("{row_id}_lbl"),
                x: mx + 20.0,
                y: row_y + 4.0,
                width: (modal_w - 116.0).max(40.0),
                height: 18.0,
                text: item.label.to_owned(),
                font_size: 10.5,
                bold: idx == 0,
                color: t.text,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            scene.push_text(SceneText {
                id: format!("{row_id}_key"),
                x: mx + modal_w - 92.0,
                y: row_y + 4.0,
                width: 72.0,
                height: 18.0,
                text: item.shortcut.to_owned(),
                font_size: 9.5,
                bold: true,
                color: t.accent,
                align: TextAlign::Right,
                z_layer: crate::render_target::Z_PANEL,
            });
            row_y += 30.0;
        }
    }

    fn append_helper_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let modal_w = 600.0_f64.min((viewport_w - 48.0).max(200.0));
        let modal_h = 344.0_f64.min((viewport_h - 64.0).max(180.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let my = ((viewport_h - modal_h) * 0.5).floor();

        scene.push_quad(SceneQuad::new(
            "helper_modal_scrim",
            "scrim",
            0.0,
            0.0,
            viewport_w,
            viewport_h,
            ColorRgba::rgba(0, 0, 0, 140),
        ));
        let modal = SceneQuad::new("helper_modal", "overlay", mx, my, modal_w, modal_h, t.panel)
            .with_border(t.border_hi, 2.0)
            .with_shadow(8.0, 8.0, 190);
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        scene.push_quad(
            SceneQuad::new(
                "helper_modal_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                34.0,
                t.panel_2,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_text(SceneText {
            id: "helper_modal_title".into(),
            x: mx + 14.0,
            y: my + 8.0,
            width: modal_w - 64.0,
            height: 20.0,
            text: "KEYBOARD SHORTCUTS · ⌘?".into(),
            font_size: 11.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        let close = SceneQuad::new(
            "helper_modal_close",
            "modal_close",
            mx + modal_w - 32.0,
            my + 7.0,
            22.0,
            22.0,
            t.surface,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        scene.push_text(SceneText {
            id: "helper_modal_close_x".into(),
            x: mx + modal_w - 32.0,
            y: my + 7.0,
            width: 22.0,
            height: 22.0,
            text: "×".into(),
            font_size: 12.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        let shortcuts = [
            ("⌘K / ⌘K ×2", "Command Palette / Shortcut Helper"),
            ("⌘N / ⌘N ×2", "New Session / Session Picker"),
            ("⌘M / ⌘M ×2", "System Monitor / Wire Inspector"),
            ("⌘U", "Auth Providers & Profile Handoff"),
            ("⌘P", "Quick Session Picker"),
            ("⌘/", "Unified OwO Settings"),
            ("⌘B / ⌘\\", "Toggle Right Panel"),
            ("⌘⇧F", "Toggle Fun / Boring Mode"),
            ("⌘1..9", "Jump to Session 1..9 (or Settings Tab)"),
            ("⌘↑ / ⌘↓", "Previous / Next Session"),
            ("Esc", "Close Active Overlay / Cancel Rename"),
        ];
        let mut row_y = my + 46.0;
        let max_y = my + modal_h - 12.0;
        for (idx, (chord, desc)) in shortcuts.iter().enumerate() {
            if row_y + 24.0 > max_y {
                break;
            }
            scene.push_quad(
                SceneQuad::new(
                    format!("helper_row_{idx}"),
                    "decoration",
                    mx + 12.0,
                    row_y,
                    modal_w - 24.0,
                    22.0,
                    if idx % 2 == 0 { t.surface } else { t.panel_2 },
                )
                .with_border(t.border, 1.0),
            );
            scene.push_text(SceneText {
                id: format!("helper_chord_{idx}"),
                x: mx + 20.0,
                y: row_y + 3.0,
                width: 118.0,
                height: 16.0,
                text: (*chord).to_owned(),
                font_size: 10.0,
                bold: true,
                color: t.accent,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            scene.push_text(SceneText {
                id: format!("helper_desc_{idx}"),
                x: mx + 144.0,
                y: row_y + 3.0,
                width: (modal_w - 164.0).max(40.0),
                height: 16.0,
                text: (*desc).to_owned(),
                font_size: 10.0,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            row_y += 25.0;
        }
    }

    fn append_session_picker_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let modal_w = 520.0_f64.min((viewport_w - 48.0).max(180.0));
        let modal_h = 310.0_f64.min((viewport_h - 64.0).max(160.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let my = (SHELL_PAD_Y + TOP_BAR_HEIGHT + 44.0).min((viewport_h - modal_h - 16.0).max(12.0));

        scene.push_quad(SceneQuad::new(
            "session_picker_scrim",
            "scrim",
            0.0,
            0.0,
            viewport_w,
            viewport_h,
            ColorRgba::rgba(0, 0, 0, 140),
        ));
        let modal = SceneQuad::new(
            "session_picker",
            "overlay",
            mx,
            my,
            modal_w,
            modal_h,
            t.panel,
        )
        .with_border(t.border_hi, 2.0)
        .with_shadow(8.0, 8.0, 190);
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        scene.push_quad(
            SceneQuad::new(
                "session_picker_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                34.0,
                t.panel_2,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_text(SceneText {
            id: "session_picker_title".into(),
            x: mx + 14.0,
            y: my + 8.0,
            width: modal_w - 150.0,
            height: 20.0,
            text: "SESSION PICKER · ⌘P".into(),
            font_size: 11.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        let new_btn = SceneQuad::new(
            "session_picker_new",
            "modal_action",
            mx + modal_w - 134.0,
            my + 7.0,
            96.0,
            22.0,
            t.accent,
        )
        .with_border(t.accent, 1.0);
        hit_rects.push(new_btn.to_layout_rect());
        scene.push_quad(new_btn);
        scene.push_text(SceneText {
            id: "session_picker_new_txt".into(),
            x: mx + modal_w - 134.0,
            y: my + 8.0,
            width: 96.0,
            height: 20.0,
            text: "+ New Session".into(),
            font_size: 9.5,
            bold: true,
            color: t.bg,
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        let close = SceneQuad::new(
            "session_picker_close",
            "modal_close",
            mx + modal_w - 32.0,
            my + 7.0,
            22.0,
            22.0,
            t.surface,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        scene.push_text(SceneText {
            id: "session_picker_close_x".into(),
            x: mx + modal_w - 32.0,
            y: my + 7.0,
            width: 22.0,
            height: 22.0,
            text: "×".into(),
            font_size: 12.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        let mut row_y = my + 46.0;
        let max_y = my + modal_h - 12.0;
        for (idx, sess) in self.left_rail.sessions().iter().enumerate() {
            if row_y + 38.0 > max_y {
                break;
            }
            let is_active = sess.id == self.left_rail.active_session_id();
            let row_id = format!("session_picker_item_{}", sess.id);
            let row_quad = SceneQuad::new(
                &row_id,
                "modal_item",
                mx + 12.0,
                row_y,
                modal_w - 24.0,
                34.0,
                if is_active { t.panel_2 } else { t.surface },
            )
            .with_border(if is_active { t.accent } else { t.border }, 1.0);
            hit_rects.push(row_quad.to_layout_rect());
            scene.push_quad(row_quad);

            scene.push_quad(SceneQuad::new(
                format!("{row_id}_pip"),
                "decoration",
                mx + 22.0,
                row_y + 13.0,
                8.0,
                8.0,
                sess.status.pip_color(theme),
            ));
            scene.push_text(SceneText {
                id: format!("{row_id}_name"),
                x: mx + 36.0,
                y: row_y + 3.0,
                width: (modal_w - 150.0).max(40.0),
                height: 15.0,
                text: format!("[{}] {}", idx + 1, sess.name),
                font_size: 10.5,
                bold: true,
                color: if is_active { t.accent } else { t.text },
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            scene.push_text(SceneText {
                id: format!("{row_id}_addr"),
                x: mx + 36.0,
                y: row_y + 18.0,
                width: (modal_w - 150.0).max(40.0),
                height: 14.0,
                text: sess.address_label(),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            scene.push_text(SceneText {
                id: format!("{row_id}_folder"),
                x: mx + modal_w - 108.0,
                y: row_y + 9.0,
                width: 88.0,
                height: 16.0,
                text: sess.folder.to_uppercase(),
                font_size: 9.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: crate::render_target::Z_PANEL,
            });
            row_y += 38.0;
        }
    }

    /// Builds a full Variant `#16` [`RenderScene`] (all Wave B builders + sprites + `0xProto` texts)
    /// and canonical §3.4 invariant [`LayoutRect`]s for the current state.
    ///
    /// Draw order: `Backdrop` slot -> primary panes -> chrome/habitat slots -> popovers/modals.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
        now_ms: u64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let theme = self.resolved_theme();
        let mut scene = RenderScene {
            logical_width,
            logical_height,
            scale,
            clear_color: theme.tokens.bg,
            skin: theme.skin.clone(),
            display_mode: theme.mode,
            frame_time_ms: now_ms,
            glows: Vec::new(),
            quads: Vec::with_capacity(256),
            texts: Vec::with_capacity(256),
            sprites: Vec::with_capacity(16),
        };
        let mut hit_rects = Vec::with_capacity(96);

        // Layer 0: Backdrop slot renders strictly behind chrome.
        if let Some(backdrop) =
            self.slots[MuxSlotId::Backdrop as usize].sync_frame(now_ms, theme.mode)?
        {
            scene.quads.extend(backdrop.quads);
            scene.sprites.extend(backdrop.sprites);
        }

        // Layer 1: Primary Variant #16 panes (with real 512x256 PNG-32 buddy frame in Fun mode).
        let buddy_sprite = self.active_buddy_sprite(theme.mode, now_ms);
        self.append_primary_panes(
            logical_width,
            logical_height,
            &theme,
            buddy_sprite.as_ref(),
            &mut scene,
            &mut hit_rects,
        );

        // Layer 2: Chrome & Habitat slots (e.g. live SHM minigame frames) beneath modals.
        for (slot_offset, slot) in self.slots[1..].iter_mut().enumerate() {
            if let Some(desc) = slot.sync_frame(now_ms, theme.mode)? {
                let is_habitat = slot_offset + 1 == MuxSlotId::HabitatStrip as usize;
                let replaces_buddy = is_habitat
                    && (!desc.sprites.is_empty()
                        || desc.quads.iter().any(|q| q.kind == "shm_quad"));
                if replaces_buddy {
                    // Prevent double-drawing a static left_rail buddy sprite underneath live SlotCanvas/SHM.
                    scene.sprites.retain(|s| s.id != "habitat_buddy_sprite");
                }
                scene.quads.extend(desc.quads);
                scene.sprites.extend(desc.sprites);
            }
        }

        // Layer 3: Popovers & centered modals strictly on top.
        // Build overlays into a scratch layer first so primary-pane texts/sprites occluded by
        // opaque modal/popover panels are pruned before flat-pass rasterization.
        let mut overlay_scene = RenderScene::new(
            logical_width,
            logical_height,
            scale,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.mode,
        );
        self.append_overlays_and_modals(
            logical_width,
            logical_height,
            &theme,
            &mut overlay_scene,
            &mut hit_rects,
        );
        let occluders: Vec<[f64; 4]> = overlay_scene
            .quads
            .iter()
            .filter(|q| matches!(q.kind.as_str(), "overlay" | "popover") && q.color.a >= 240)
            .map(|q| [q.x, q.y, q.width, q.height])
            .collect();
        if !occluders.is_empty() {
            scene.texts.retain(|t| {
                !occluders
                    .iter()
                    .any(|o| rects_overlap([t.x, t.y, t.width, t.height], *o))
            });
            scene.sprites.retain(|s| {
                !occluders
                    .iter()
                    .any(|o| rects_overlap([s.x, s.y, s.width, s.height], *o))
            });
        }
        scene.quads.extend(overlay_scene.quads);
        scene.sprites.extend(overlay_scene.sprites);
        scene.texts.extend(overlay_scene.texts);

        let canonical_rects = normalize_canonical_rects(hit_rects);
        Ok((scene, canonical_rects))
    }

    /// Captures the Variant `#16` shell through [`HeadlessMuxHost::capture_scene`],
    /// validating `req` and surface fail-closed before triggering any slot bridge frame sync.
    pub fn capture_with_host<T: MuxRenderTarget, C: Clock>(
        &mut self,
        host: &mut HeadlessMuxHost<T, C>,
        req: &CaptureRequest,
    ) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        if let Some(ref surface) = req.surface {
            if surface != "mux" {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surface}'"
                ))));
            }
        }
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(DEFAULT_CAPTURE_SCALE);
        let now_ms = host.clock().now_ms();
        let (scene, layout_rects) = self.build_scene(logical_w, logical_h, scale, now_ms)?;
        host.capture_scene(req, &scene, &layout_rects)
    }

    /// Renders and presents the current shell state to an Adapter A live window host.
    pub fn render_to_window(
        &mut self,
        window: &mut impl WindowSurfaceSeam,
        clock: &impl Clock,
    ) -> Result<Vec<LayoutRect>, RenderError> {
        let (w, h) = window.logical_size();
        let scale = window.backing_scale();
        let (scene, rects) = self.build_scene(w, h, scale, clock.now_ms())?;
        window.present_scene(&scene)?;
        Ok(rects)
    }

    /// Dispatches a batch of `mux.inject` events against canonical `1440x900` logical geometry.
    pub fn inject_batch(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
    ) -> Result<ShellInjectOutcome, RenderError> {
        self.inject_batch_in_viewport(batch, clock, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)
    }

    /// Dispatches a batch of `mux.inject` events against explicit logical `(width, height)` bounds.
    pub fn inject_batch_in_viewport(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
        logical_width: u32,
        logical_height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        batch.validate()?;
        if let Some(ref surface) = batch.surface {
            if surface != "mux" {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surface}'"
                ))));
            }
        }
        self.hold_delete_triggered = false;

        let mut dispatched = Vec::with_capacity(batch.events.len());
        for event in &batch.events {
            let rects = self.build_hit_rects(logical_width, logical_height);
            dispatched.push(self.dispatch_event(event, &rects, clock)?);
        }

        Ok(ShellInjectOutcome {
            dispatched,
            end_clock_ms: clock.now_ms(),
            focused_id: self.focused_id.clone(),
            monitor_overlay: self.monitor_wire.mode(),
            settings_open: self.settings.is_open,
            command_palette_open: self.command_palette_open,
            helper_modal_open: self.helper_modal_open,
            session_picker_open: self.session_picker_open,
            auth_popover_open: self.top_bar.auth_popover_open,
            right_panel_open: self.right_panel.is_open,
            hold_delete_triggered: self.hold_delete_triggered,
        })
    }

    fn dispatch_event(
        &mut self,
        event: &InjectEvent,
        rects: &[LayoutRect],
        clock: &impl Clock,
    ) -> Result<DispatchedInput, RenderError> {
        event.validate()?;
        match event {
            InjectEvent::KeyDown { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                if norm.iter().any(|m| m == "cmd") || key.eq_ignore_ascii_case("cmd") {
                    self.left_rail.cmd_held = true;
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_down:{}", key.to_ascii_lowercase()),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyUp { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                if norm.iter().any(|m| m == "cmd") || key.eq_ignore_ascii_case("cmd") {
                    self.left_rail.cmd_held = false;
                }
                self.left_rail.pressed_key = None;
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_up:{}", key.to_ascii_lowercase()),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyTap {
                key,
                modifiers,
                count,
            } => {
                let key_lower = key.to_ascii_lowercase();
                let norm = normalize_mods(modifiers);
                let now = clock.now_ms();
                let is_double_chord_key = norm.iter().any(|m| m == "cmd")
                    && !norm.iter().any(|m| m == "shift")
                    && matches!(key_lower.as_str(), "k" | "n" | "m");
                let action = if *count >= 2 && is_double_chord_key {
                    self.last_tap = None;
                    self.pending_quick_session = None;
                    self.apply_key_tap(&key_lower, &norm, true, now)
                } else {
                    let mut last_action = String::new();
                    for _ in 0..*count {
                        let is_double = self.last_tap.as_ref().is_some_and(|(lk, lm, lts)| {
                            *lk == key_lower
                                && *lm == norm
                                && is_within_window(*lts, now, DOUBLE_TAP_WINDOW_MS)
                        });
                        if is_double {
                            self.last_tap = None;
                        } else {
                            self.last_tap = Some((key_lower.clone(), norm.clone(), now));
                        }
                        last_action = self.apply_key_tap(&key_lower, &norm, is_double, now);
                    }
                    last_action
                };
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyHold {
                key,
                modifiers,
                duration_ms,
            } => {
                clock.sleep(Duration::from_millis(*duration_ms));
                let key_lower = key.to_ascii_lowercase();
                if modifiers.is_empty()
                    && matches!(key_lower.as_str(), "escape" | "esc")
                    && *duration_ms >= HOLD_DELETE_THRESHOLD_MS
                {
                    self.hold_delete_triggered = true;
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_hold:{key_lower}:{duration_ms}ms"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::Text { text } => {
                let action = if self.left_rail.inline_edit().is_some() {
                    self.left_rail.append_edit_text(text);
                    "text:inline_edit".to_owned()
                } else if self.command_palette_open {
                    self.command_palette_query.push_str(text);
                    "text:command_palette".to_owned()
                } else if self.settings.is_open {
                    self.settings.append_search_text(text);
                    "text:settings_search".to_owned()
                } else if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
                    let mut next = self.monitor_wire.wire_filter().to_owned();
                    next.push_str(text);
                    self.monitor_wire.set_wire_filter(next);
                    "text:wire_filter".to_owned()
                } else if self.terminal.is_attached()
                    && self.focused_id.as_deref() != Some("terminal_composer")
                {
                    self.terminal.scroll_to_bottom();
                    self.terminal
                        .send_input(text.as_bytes())
                        .map_err(|err| RenderError::CommandExecution(err.to_string()))?;
                    "text:pty_stream".to_owned()
                } else {
                    self.terminal.push_composer_text(text);
                    "text:composer".to_owned()
                };
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::PointerClick {
                x,
                y,
                button,
                count,
                target_id,
            } => {
                let resolved_tid = target_id.as_deref().map(resolve_legacy_target_alias);
                let pt =
                    InputInjector::resolve_target_point(rects, *x, *y, resolved_tid.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                let mut action = format!("pointer_click:x{count}");
                if is_primary {
                    self.focused_id.clone_from(&hit);
                    if let Some(ref target) = hit {
                        action = self.apply_pointer_click(target, *count, clock.now_ms());
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerHold {
                x,
                y,
                duration_ms,
                button,
                target_id,
            } => {
                let resolved_tid = target_id.as_deref().map(resolve_legacy_target_alias);
                let pt =
                    InputInjector::resolve_target_point(rects, *x, *y, resolved_tid.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                clock.sleep(Duration::from_millis(*duration_ms));
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                if is_primary && *duration_ms >= HOLD_DELETE_THRESHOLD_MS {
                    if let Some(ref tid) = hit {
                        if let Some(sid) = tid
                            .strip_prefix("session_close_")
                            .or_else(|| tid.strip_prefix("session_tile_"))
                        {
                            let was_active = self.left_rail.active_session_id() == sid;
                            if self.left_rail.delete_session(sid) {
                                self.hold_delete_triggered = true;
                                if was_active {
                                    self.terminal.detach_stream();
                                }
                                self.sync_terminal_session();
                            }
                        }
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_hold:{duration_ms}ms"),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::AdvanceMs { ms } => {
                clock.sleep(Duration::from_millis(*ms));
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("advance_ms:{ms}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::PointerDown {
                x, y, target_id, ..
            } => {
                let resolved_tid = target_id.as_deref().map(resolve_legacy_target_alias);
                let pt =
                    InputInjector::resolve_target_point(rects, *x, *y, resolved_tid.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                self.focused_id.clone_from(&hit);
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_down".into(),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerMove { x, y } | InjectEvent::PointerUp { x, y, .. } => {
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_motion".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::Scroll { x, y, dy, .. } => {
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                if dy.is_finite() && *dy != 0.0 {
                    // Positive `dy` scrolls up into scrollback; negative scrolls down toward live bottom.
                    let lines = if dy.abs() >= 1.0 {
                        dy.round().clamp(-24.0, 24.0) as isize
                    } else if *dy > 0.0 {
                        1
                    } else {
                        -1
                    };
                    self.scroll_terminal(lines);
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("scroll:offset={}", self.terminal.scroll_offset()),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::DropFiles {
                x,
                y,
                paths,
                target_id,
            } => {
                let resolved_tid = target_id.as_deref().map(resolve_legacy_target_alias);
                let pt =
                    InputInjector::resolve_target_point(rects, *x, *y, resolved_tid.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                for p in paths {
                    if !self.terminal.composer_draft().is_empty() {
                        self.terminal.push_composer_text(" ");
                    }
                    self.terminal.push_composer_text(p);
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("drop_files:{}", paths.len()),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::HardwareKey { key_id, pressed } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!(
                    "hardware_key:{key_id}:{}",
                    if *pressed { "down" } else { "up" }
                ),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            InjectEvent::AudioFixture { path } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!("audio_fixture:{path}"),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            _ => Err(RenderError::Ctl(CtlError::InvalidParams(
                "unsupported InjectEvent variant for BoringShell".into(),
            ))),
        }
    }

    fn write_pty_or_mark_offline(&mut self, bytes: &[u8]) {
        if let Err(err) = self.terminal.send_input(bytes) {
            eprintln!("owo-mux pty write error: {err}");
            if !self.terminal.is_attached() {
                let mut tele = *self.terminal.telemetry();
                tele.link_offline = true;
                self.terminal.set_telemetry(tele);
            }
        }
    }

    fn close_all_overlays(&mut self) {
        self.top_bar.close_popovers();
        self.settings.close();
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.helper_modal_open = false;
        self.session_picker_open = false;
        self.monitor_wire.close();
    }

    fn sync_terminal_session(&mut self) {
        let active = self.left_rail.active_session_id().to_owned();
        if !active.is_empty() && self.terminal.session_id() != active {
            self.terminal.set_session_id(active.clone());
            if self.terminal.is_attached() {
                self.pending_pty_actions
                    .push(PtyShellAction::ReconnectActive { session_id: active });
            }
        }
    }

    fn execute_command_palette_action(&mut self, action_id: &str, now_ms: u64) -> String {
        self.command_palette_open = false;
        self.command_palette_query.clear();
        match action_id {
            "new_session" => self.apply_key_tap("n", &["cmd".into()], false, now_ms),
            "toggle_right_panel" => self.apply_key_tap("b", &["cmd".into()], false, now_ms),
            "open_monitor" => self.apply_key_tap("m", &["cmd".into()], false, now_ms),
            "open_wire" => self.apply_key_tap("m", &["cmd".into()], true, now_ms),
            "open_auth" => self.apply_key_tap("u", &["cmd".into()], false, now_ms),
            "open_settings" => self.apply_key_tap("/", &["cmd".into()], false, now_ms),
            "open_session_picker" => self.apply_key_tap("p", &["cmd".into()], false, now_ms),
            "toggle_display_mode" => {
                self.apply_key_tap("f", &["cmd".into(), "shift".into()], false, now_ms)
            }
            other => format!("cmd_palette:{other}"),
        }
    }

    fn apply_key_tap(
        &mut self,
        key: &str,
        mods: &[String],
        is_double: bool,
        now_ms: u64,
    ) -> String {
        let has_cmd = mods.iter().any(|m| m == "cmd");
        let has_shift = mods.iter().any(|m| m == "shift");
        let has_ctrl = mods.iter().any(|m| m == "ctrl" || m == "control");
        if !(has_cmd && key == "n" && !has_shift) {
            self.pending_quick_session = None;
        }

        if has_cmd {
            match key {
                "n" if has_shift => {
                    let name = self.left_rail.create_folder(None);
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owod",
                        "service.call",
                        42,
                        64,
                        json!({ "service_id": "ptyd", "action": "folder_create", "name": name }),
                    );
                    return format!("chord:cmd+shift+n->folder:{name}");
                }
                "n" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdN);
                    if is_double {
                        if let Some((created_id, prev_active)) = self.pending_quick_session.take() {
                            let _ = self.left_rail.delete_session(&created_id);
                            let _ = self.left_rail.select_session(&prev_active);
                            self.sync_terminal_session();
                            self.pending_pty_actions.retain(|a| {
                                !matches!(a, PtyShellAction::CreateSession { session_id, .. } if session_id == &created_id)
                            });
                        }
                        self.session_picker_open = !self.session_picker_open;
                        return format!("chord:cmd+nx2->picker:{}", self.session_picker_open);
                    }
                    let prev_active = self.left_rail.active_session_id().to_owned();
                    let id = self.left_rail.create_quick_session(None);
                    self.pending_quick_session = Some((id.clone(), prev_active));
                    self.sync_terminal_session();
                    self.pending_pty_actions
                        .push(PtyShellAction::CreateSession {
                            session_id: id.clone(),
                            title: id.clone(),
                            cols: self.terminal.screen().cols(),
                            rows: self.terminal.screen().rows(),
                        });
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owod",
                        "service.call",
                        68,
                        96,
                        json!({ "service_id": "ptyd", "action": "session_create", "session": id }),
                    );
                    return format!("chord:cmd+n->session:{id}");
                }
                "k" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdK);
                    if is_double {
                        self.command_palette_open = false;
                        self.command_palette_query.clear();
                        self.helper_modal_open = !self.helper_modal_open;
                        return format!("chord:cmd+kx2->helper:{}", self.helper_modal_open);
                    }
                    self.command_palette_open = !self.command_palette_open;
                    if !self.command_palette_open {
                        self.command_palette_query.clear();
                    }
                    return format!("chord:cmd+k->palette:{}", self.command_palette_open);
                }
                "?" | "/" if has_shift => {
                    self.helper_modal_open = !self.helper_modal_open;
                    return format!("chord:cmd+?->helper:{}", self.helper_modal_open);
                }
                "p" => {
                    self.session_picker_open = !self.session_picker_open;
                    return format!("chord:cmd+p->picker:{}", self.session_picker_open);
                }
                "m" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdM);
                    let next = self.monitor_wire.on_cmd_m(is_double);
                    return format!("chord:cmd+m->mode:{next:?}");
                }
                "u" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdU);
                    self.top_bar.toggle_auth_popover();
                    return format!("chord:cmd+u->auth:{}", self.top_bar.auth_popover_open);
                }
                "/" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdSlash);
                    self.settings.toggle_open();
                    return format!("chord:cmd+/->settings:{}", self.settings.is_open);
                }
                "b" | "\\" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdB);
                    self.right_panel.toggle_open();
                    return format!("chord:cmd+b->right_panel:{}", self.right_panel.is_open);
                }
                "f" if has_shift => {
                    let next = match self.effective_display_mode() {
                        DisplayMode::Boring => self.set_display_mode(DisplayMode::Fun),
                        DisplayMode::Fun => self.set_display_mode(DisplayMode::Boring),
                    };
                    return format!("chord:cmd+shift+f->mode:{next:?}");
                }
                "r" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdR);
                    let sid = self.left_rail.active_session_id().to_owned();
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owod",
                        "service.call",
                        36,
                        64,
                        json!({ "service_id": "ptyd", "action": "session_refresh", "session": sid }),
                    );
                    return "chord:cmd+r->refresh".to_owned();
                }
                "arrowup" | "up" => {
                    if self.left_rail.cycle_session(-1).is_some() {
                        self.sync_terminal_session();
                    }
                    return "chord:cmd+up->session_prev".to_owned();
                }
                "arrowdown" | "down" => {
                    if self.left_rail.cycle_session(1).is_some() {
                        self.sync_terminal_session();
                    }
                    return "chord:cmd+down->session_next".to_owned();
                }
                d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                    let idx = usize::from(d.as_bytes()[0] - b'0');
                    if self.settings.is_open {
                        self.settings.select_category_shortcut(idx);
                        return format!("chord:cmd+{d}->settings_cat");
                    }
                    if idx >= 1 {
                        if let Some(sid) =
                            self.left_rail.sessions().get(idx - 1).map(|s| s.id.clone())
                        {
                            if self.left_rail.select_session(&sid) {
                                self.sync_terminal_session();
                                return format!("chord:cmd+{d}->session:{sid}");
                            }
                        }
                    }
                }
                _ => {}
            }
        } else if has_ctrl {
            if key.len() == 1 {
                let b = key.as_bytes()[0];
                if b.is_ascii_lowercase() {
                    let ctrl_byte = b - b'a' + 1;
                    if self.terminal.is_attached() {
                        self.terminal.scroll_to_bottom();
                        self.write_pty_or_mark_offline(&[ctrl_byte]);
                        return format!("ctrl:{key}->pty");
                    }
                }
            }
        } else {
            match key {
                "escape" | "esc" => {
                    if self.left_rail.cancel_inline_edit() {
                        return "key_tap:escape->cancel_rename".to_owned();
                    }
                    let had_overlay = self.top_bar.auth_popover_open
                        || self.top_bar.palette_popover_open
                        || self.settings.is_open
                        || self.command_palette_open
                        || self.helper_modal_open
                        || self.session_picker_open
                        || self.monitor_wire.mode() != MonitorOverlay::Closed;
                    if had_overlay {
                        self.close_all_overlays();
                        return "key_tap:escape->close_overlays".to_owned();
                    }
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(&[0x1b]);
                        return "key_tap:escape->pty".to_owned();
                    }
                    return "key_tap:escape->close_overlays".to_owned();
                }
                "enter" | "return" => {
                    if let Some(outcome) = self.left_rail.commit_inline_edit() {
                        let action = match outcome {
                            crate::left_rail::RenameOutcome::Session { .. } => "session_rename",
                            crate::left_rail::RenameOutcome::Folder { .. } => "folder_rename",
                        };
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owod",
                            "service.call",
                            34,
                            72,
                            json!({ "service_id": "ptyd", "action": action, "outcome": format!("{outcome:?}") }),
                        );
                        return "key_tap:enter->commit_rename".to_owned();
                    }
                    if self.command_palette_open {
                        let q = self.command_palette_query.trim().to_ascii_lowercase();
                        if let Some(top) = COMMAND_PALETTE_ENTRIES.iter().find(|e| {
                            q.is_empty()
                                || e.label.to_ascii_lowercase().contains(&q)
                                || e.id.contains(&q)
                        }) {
                            return self.execute_command_palette_action(top.id, now_ms);
                        }
                    }
                    if self.terminal.is_attached() {
                        self.terminal.scroll_to_bottom();
                        let draft = self.terminal.take_composer_draft();
                        if !draft.is_empty() {
                            self.write_pty_or_mark_offline(draft.as_bytes());
                        }
                        self.write_pty_or_mark_offline(b"\r");
                        return "key_tap:enter->pty".to_owned();
                    }
                    let draft = self.terminal.take_composer_draft();
                    if !draft.is_empty() {
                        self.terminal
                            .screen_mut()
                            .feed_bytes(format!("$ {draft}\r\n").as_bytes());
                        return "key_tap:enter->composer_echo".to_owned();
                    }
                }
                "backspace" => {
                    if self.left_rail.inline_edit().is_some() {
                        self.left_rail.backspace_edit_text();
                        return "key_tap:backspace->inline_edit".to_owned();
                    }
                    if self.command_palette_open {
                        self.command_palette_query.pop();
                        return "key_tap:backspace->command_palette".to_owned();
                    }
                    if self.settings.is_open {
                        self.settings.backspace_search();
                        return "key_tap:backspace->settings_search".to_owned();
                    }
                    if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
                        self.monitor_wire.pop_wire_filter_char();
                        return "key_tap:backspace->wire_filter".to_owned();
                    }
                    if self.terminal.is_attached()
                        && self.focused_id.as_deref() != Some("terminal_composer")
                    {
                        self.terminal.scroll_to_bottom();
                        self.write_pty_or_mark_offline(&[0x7f]);
                        return "key_tap:backspace->pty".to_owned();
                    }
                    self.terminal.pop_composer_char();
                    return "key_tap:backspace->composer".to_owned();
                }
                "tab" => {
                    if self.terminal.is_attached() {
                        self.terminal.scroll_to_bottom();
                        self.write_pty_or_mark_offline(b"\t");
                        return "key_tap:tab->pty".to_owned();
                    }
                }
                "arrowup" | "up" => {
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(b"\x1b[A");
                        return "key_tap:up->pty".to_owned();
                    }
                }
                "arrowdown" | "down" => {
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(b"\x1b[B");
                        return "key_tap:down->pty".to_owned();
                    }
                }
                "arrowright" | "right" => {
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(b"\x1b[C");
                        return "key_tap:right->pty".to_owned();
                    }
                }
                "arrowleft" | "left" => {
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(b"\x1b[D");
                        return "key_tap:left->pty".to_owned();
                    }
                }
                "pageup" => {
                    self.scroll_terminal(12);
                    return "key_tap:pageup->scroll".to_owned();
                }
                "pagedown" => {
                    self.scroll_terminal(-12);
                    return "key_tap:pagedown->scroll".to_owned();
                }
                _ => {}
            }
        }
        format!("key_tap:{key}")
    }

    fn apply_pointer_click(&mut self, target_id: &str, count: u8, now_ms: u64) -> String {
        match target_id {
            "modal_scrim" => {
                self.close_all_overlays();
                "click:modal_scrim->close".to_owned()
            }
            "top_bar_brand" | "mux_badge" => {
                let next = match self.effective_display_mode() {
                    DisplayMode::Boring => self.set_display_mode(DisplayMode::Fun),
                    DisplayMode::Fun => self.set_display_mode(DisplayMode::Boring),
                };
                format!("click:top_bar_brand->mode:{next:?}")
            }
            "top_bar_auth" | "auth_pill" => {
                self.top_bar.toggle_auth_popover();
                format!(
                    "click:top_bar_auth->open:{}",
                    self.top_bar.auth_popover_open
                )
            }
            "top_bar_palette_picker" | "palette_picker" => {
                self.top_bar.toggle_palette_popover();
                format!(
                    "click:top_bar_palette_picker->open:{}",
                    self.top_bar.palette_popover_open
                )
            }
            "top_bar_palette_prev" => {
                let next = self.step_palette(-1);
                format!("click:top_bar_palette_prev->{next}")
            }
            "top_bar_palette_next" => {
                let next = self.step_palette(1);
                format!("click:top_bar_palette_next->{next}")
            }
            "auth_handoff_confirm" => {
                let confirmed = self.top_bar.confirm_pending_handoff();
                format!("click:auth_handoff_confirm->{confirmed:?}")
            }
            "auth_handoff_cancel" => {
                self.top_bar.cancel_pending_handoff();
                "click:auth_handoff_cancel".to_owned()
            }
            "auth_action_relogin" => {
                let active_id = self.top_bar.active_auth_provider_id.clone();
                if let Some(p) = self
                    .top_bar
                    .auth_providers
                    .iter_mut()
                    .find(|p| p.id == active_id)
                {
                    p.status = AuthProviderStatus::Fresh;
                    p.ttl_label = "7d".to_owned();
                }
                format!("click:auth_action_relogin:{active_id}")
            }
            "auth_action_expire" => {
                let active_id = self.top_bar.active_auth_provider_id.clone();
                if let Some(p) = self
                    .top_bar
                    .auth_providers
                    .iter_mut()
                    .find(|p| p.id == active_id)
                {
                    p.status = AuthProviderStatus::NeedsLogin;
                    p.ttl_label = "expired".to_owned();
                }
                format!("click:auth_action_expire:{active_id}")
            }
            "auth_action_configure" => {
                self.top_bar.close_popovers();
                self.settings.is_open = true;
                self.settings.select_category("auth");
                "click:auth_action_configure->settings".to_owned()
            }
            "habitat_bubble" => {
                if let Some(sid) = self
                    .left_rail
                    .sessions()
                    .iter()
                    .find(|s| s.status == SessionStatus::NeedsAttention)
                    .map(|s| s.id.clone())
                {
                    let _ = self.left_rail.select_session(&sid);
                    self.sync_terminal_session();
                    return format!("click:habitat_bubble->session:{sid}");
                }
                "click:habitat_bubble".to_owned()
            }
            "keycap_k" => self.apply_key_tap("k", &["cmd".into()], count >= 2, now_ms),
            "keycap_n" => self.apply_key_tap("n", &["cmd".into()], count >= 2, now_ms),
            "keycap_m" | "telemetry_bar" => {
                self.apply_key_tap("m", &["cmd".into()], count >= 2, now_ms)
            }
            "keycap_u" => self.apply_key_tap("u", &["cmd".into()], false, now_ms),
            "keycap_nav" => {
                if self.left_rail.cycle_session(1).is_some() {
                    self.sync_terminal_session();
                }
                "click:keycap_nav->cycle".to_owned()
            }
            "keycap_b" => self.apply_key_tap("b", &["cmd".into()], false, now_ms),
            "keycap_r" => self.apply_key_tap("r", &["cmd".into()], false, now_ms),
            "keycap_slash" => self.apply_key_tap("/", &["cmd".into()], false, now_ms),
            "terminal_reconnect" => {
                let sid = self.terminal.session_id().to_owned();
                self.terminal.set_link_state(SessionLinkState::Reconnecting);
                self.pending_pty_actions
                    .push(PtyShellAction::ReconnectActive { session_id: sid });
                "click:terminal_reconnect".to_owned()
            }
            "terminal_viewport" | "terminal_pane" | "terminal_composer" => {
                self.top_bar.close_popovers();
                format!("click:{target_id}")
            }
            "right_tab_tickets" => {
                self.right_panel.set_tab(RightPanelTab::Tickets);
                "click:right_tab_tickets".to_owned()
            }
            "right_tab_speak" => {
                self.right_panel.set_tab(RightPanelTab::Speak);
                "click:right_tab_speak".to_owned()
            }
            "right_tab_files" => {
                self.right_panel.set_tab(RightPanelTab::Files);
                "click:right_tab_files".to_owned()
            }
            "monitor_close" => {
                self.monitor_wire.close();
                "click:monitor_close".to_owned()
            }
            "wire_toggle_pause" => {
                self.monitor_wire.toggle_wire_paused();
                "click:wire_toggle_pause".to_owned()
            }
            "wire_add_frame" => {
                self.monitor_wire.record_wire_frame(
                    now_ms,
                    "owo-mux",
                    "owod",
                    "ping",
                    18,
                    32,
                    json!({ "ts_ms": now_ms }),
                );
                "click:wire_add_frame".to_owned()
            }
            "wire_replay_prev" => {
                self.monitor_wire.scrub_prev();
                "click:wire_replay_prev".to_owned()
            }
            "wire_replay_next" => {
                self.monitor_wire.scrub_next();
                "click:wire_replay_next".to_owned()
            }
            "wire_replay_live" => {
                self.monitor_wire.resume_live();
                "click:wire_replay_live".to_owned()
            }
            "settings_close" => {
                self.settings.close();
                "click:settings_close".to_owned()
            }
            "settings_undo" | "settings_rollback" => {
                let undone = self.settings.undo_last().is_some();
                format!("click:{target_id}->undone:{undone}")
            }
            "cmd_palette_close" => {
                self.command_palette_open = false;
                self.command_palette_query.clear();
                "click:cmd_palette_close".to_owned()
            }
            "helper_modal_close" => {
                self.helper_modal_open = false;
                "click:helper_modal_close".to_owned()
            }
            "session_picker_close" => {
                self.session_picker_open = false;
                "click:session_picker_close".to_owned()
            }
            "session_picker_new" => {
                self.session_picker_open = false;
                self.apply_key_tap("n", &["cmd".into()], false, now_ms)
            }
            other => self.apply_prefixed_click(other, count, now_ms),
        }
    }

    fn apply_prefixed_click(&mut self, other: &str, count: u8, now_ms: u64) -> String {
        if let Some(folder) = other
            .strip_prefix("folder_delete_")
            .or_else(|| other.strip_prefix("folder_del_"))
        {
            if let Some(outcome) = self.left_rail.delete_folder_safe(folder) {
                self.monitor_wire.record_wire_frame(
                    now_ms,
                    "owo-mux",
                    "owod",
                    "service.call",
                    44,
                    88,
                    json!({
                        "service_id": "ptyd",
                        "action": "folder_delete",
                        "folder": outcome.deleted_folder,
                        "delete_mode": "safe_ungroup",
                        "moved_to": outcome.fallback_folder,
                        "moved_count": outcome.moved_session_ids.len(),
                    }),
                );
                return format!("click:folder_del:{folder}->safe_ungroup");
            }
        }
        if let Some(folder) = other.strip_prefix("folder_hdr_") {
            if count >= 2 {
                let _ = self.left_rail.start_rename_folder(folder);
                return format!("dblclick:folder_hdr:{folder}->rename");
            }
            let _ = self.left_rail.toggle_folder_collapsed(folder);
            return format!("click:folder_hdr:{folder}->toggle");
        }
        if let Some(sid) = other
            .strip_prefix("session_tile_")
            .or_else(|| other.strip_prefix("session_picker_item_"))
        {
            if self.left_rail.select_session(sid) {
                self.sync_terminal_session();
                self.session_picker_open = false;
                if other.starts_with("session_tile_") && count >= 2 {
                    let _ = self.left_rail.start_rename_session(sid);
                    return format!("dblclick:session_tile:{sid}->rename");
                }
                return format!("click:session_tile:{sid}");
            }
        }
        if let Some(prov_id) = other
            .strip_prefix("auth_tab_")
            .or_else(|| other.strip_prefix("auth_provider_"))
        {
            if self.top_bar.select_auth_provider(prov_id) {
                return format!("click:auth_provider:{prov_id}");
            }
        }
        if let Some(rest) = other.strip_prefix("auth_profile_") {
            let active_sess = self.left_rail.active_session_id().to_owned();
            let matching_prov = self.top_bar.auth_providers.iter().find_map(|p| {
                let prefix = format!("{}_", p.id);
                rest.strip_prefix(&prefix)
                    .map(|prof| (p.id.clone(), prof.to_owned()))
            });
            if let Some((prov_id, prof)) = matching_prov {
                if let Ok(outcome) =
                    self.top_bar
                        .request_profile_switch(&prov_id, &prof, &active_sess, true)
                {
                    return format!("click:auth_profile:{prov_id}:{prof}->{outcome:?}");
                }
            }
        }
        if let Some(seq_str) = other.strip_prefix("wire_row_") {
            if let Ok(seq) = seq_str.parse::<u64>() {
                self.monitor_wire.select_frame(seq);
                return format!("click:wire_row:{seq}");
            }
        }
        if let Some(opt_id) = other.strip_prefix("palette_opt_") {
            match self.effective_display_mode() {
                DisplayMode::Boring => {
                    let _ = self.select_boring_palette(opt_id);
                }
                DisplayMode::Fun => {
                    let _ = self.select_fun_biome(opt_id);
                }
            }
            self.top_bar.palette_popover_open = false;
            return format!("click:palette_opt:{opt_id}");
        }
        if let Some(cat_id) = other.strip_prefix("settings_cat_") {
            self.settings.select_category(cat_id);
            return format!("click:settings_cat:{cat_id}");
        }
        if let Some(key) = other.strip_prefix("settings_row_") {
            if let Some(entry) = self.settings.entries().iter().find(|e| e.key == key) {
                if let Some(cur) = entry.current_value.as_bool() {
                    let _ = self.settings.set_value(key, json!(!cur), now_ms);
                    return format!("click:settings_toggle:{key}");
                }
                if key == "display.mode" {
                    let next = match self.effective_display_mode() {
                        DisplayMode::Boring => self.set_display_mode(DisplayMode::Fun),
                        DisplayMode::Fun => self.set_display_mode(DisplayMode::Boring),
                    };
                    let _ = self.settings.set_value(key, json!(next.as_str()), now_ms);
                    return format!("click:settings_toggle:{key}->{}", next.as_str());
                }
            }
        }
        if let Some(action_id) = other.strip_prefix("cmd_palette_item_") {
            return self.execute_command_palette_action(action_id, now_ms);
        }
        if let Some(idx_str) = other.strip_prefix("right_speak_insert_") {
            if let Ok(idx) = idx_str.parse::<usize>() {
                if let Some(dict) = self.right_panel.dictations.get(idx) {
                    let text = dict.text.clone();
                    if self.terminal.is_attached() {
                        self.write_pty_or_mark_offline(text.as_bytes());
                    } else {
                        self.terminal.push_composer_text(&text);
                    }
                    return format!("click:right_speak_insert:{idx}");
                }
            }
        }
        format!("click:{other}")
    }
}

fn make_rect(id: &str, kind: &str, x: f64, y: f64, width: f64, height: f64) -> LayoutRect {
    LayoutRect {
        id: id.to_owned(),
        x,
        y,
        width,
        height,
        kind: Some(kind.to_owned()),
        extra: serde_json::Map::new(),
    }
}

fn rects_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[0] + b[2] && a[0] + a[2] > b[0] && a[1] < b[1] + b[3] && a[1] + a[3] > b[1]
}

/// Normalizes exported `canonical_rects` so Boring and Fun modes remain 100% bit-for-bit identical (§3.4).
fn normalize_canonical_rects(hit_rects: Vec<LayoutRect>) -> Vec<LayoutRect> {
    hit_rects
        .into_iter()
        .filter(|r| r.id != "habitat_bubble" && r.id != "modal_scrim")
        .map(|mut r| {
            if r.id == "habitat_stage" {
                r.kind = Some("status_strip".to_owned());
            }
            r
        })
        .collect()
}

/// Maps legacy pre-Wave-B test target IDs to canonical Wave B hit rect IDs.
fn resolve_legacy_target_alias(id: &str) -> String {
    match id {
        "mux_badge" => "top_bar_brand".to_owned(),
        "auth_pill" => "top_bar_auth".to_owned(),
        "palette_picker" => "top_bar_palette_picker".to_owned(),
        other => {
            if let Some(folder) = other.strip_prefix("folder_del_") {
                format!("folder_delete_{folder}")
            } else if let Some(prov) = other.strip_prefix("auth_provider_") {
                format!("auth_tab_{prov}")
            } else {
                other.to_owned()
            }
        }
    }
}

fn cycle_id(ids: &[String], current: &str, delta: isize) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let cur_idx = ids.iter().position(|id| id == current).unwrap_or(0) as isize;
    let len = ids.len() as isize;
    let next_idx = ((cur_idx + delta).rem_euclid(len)) as usize;
    ids.get(next_idx).cloned()
}

/// Hit-tests topmost non-decoration layout rect so labels/swatches never swallow parent clicks.
fn hit_test_interactive(layout_rects: &[LayoutRect], x: f64, y: f64) -> Option<&LayoutRect> {
    layout_rects.iter().rev().find(|rect| {
        rect.kind.as_deref() != Some("decoration")
            && rect.kind.as_deref() != Some("double_tap_pip")
            && x >= rect.x
            && x < rect.x + rect.width
            && y >= rect.y
            && y < rect.y + rect.height
    })
}

fn normalize_mods(modifiers: &[String]) -> Vec<String> {
    let mut norm: Vec<String> = modifiers
        .iter()
        .map(|m| match m.to_ascii_lowercase().as_str() {
            "super" | "meta" | "cmd" => "cmd".to_owned(),
            other => other.to_owned(),
        })
        .collect();
    norm.sort();
    norm.dedup();
    norm
}
