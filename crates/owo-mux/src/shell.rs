//! Variant `#16` 100% Boring GPUI Shell coordinator (`OwO-Workshop/owo-core-v2#10`).
//!
//! Unifies [`PaletteRegistry`], [`TopBarState`], [`LeftRailState`], [`PtyStreamTerminal`],
//! [`RightPanelState`], [`MonitorWireState`], [`SettingsViewState`], and the 6 biome/buddy
//! [`MuxSlotBridge`] slots into a single pure scene builder + `InputInjector` event router
//! ready for both Adapter B ([`HeadlessMuxHost::capture_scene`]) and Adapter A live AppKit
//! window hosts ([`WindowSurfaceSeam`], Wave 6 `#12`).

use std::os::unix::net::UnixStream;
use std::time::Duration;

use owo_ctl::{
    CaptureRequest, CaptureResult, Clock, CtlError, InjectBatchParams, InjectEvent, LayoutRect,
};
use serde_json::json;

use crate::clock::is_within_window;
use crate::headless::{
    DOUBLE_TAP_WINDOW_MS, DispatchedInput, HOLD_DELETE_THRESHOLD_MS, HeadlessMuxHost, InputInjector,
    LEFT_RAIL_WIDTH, RIGHT_PANEL_WIDTH, TOP_BAR_HEIGHT,
};
use crate::left_rail::{KeybarKeyId, LeftRailState};
use crate::monitor_wire::MonitorWireState;
use crate::palette::{
    DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME, PaletteRegistry, ResolvedTheme,
};
use crate::render_target::{
    BoringSlotBridge, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH, MuxRenderTarget,
    MuxSlotBridge, RenderError, RenderScene, SceneQuad,
};
use crate::right_panel::{RightPanelState, RightPanelTab};
use crate::settings_view::SettingsViewState;
use crate::terminal_pane::{PtyStreamTerminal, ResizeRequest, TerminalError};
use crate::top_bar::TopBarState;
use crate::{DisplayMode, MonitorOverlay, resolve_display_mode};

/// Canonical 6 biome/buddy slots delegating strictly through [`MuxSlotBridge`]
/// so Wave 5 `#11` (`MuxSkin` / `SlotCanvas` / `AtlasCache`) plugs in with zero `#10` edits.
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

/// Adapter A live macOS AppKit / `CAMetalLayer` window host seam (wired in Wave 6 `#12`).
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

/// Variant `#16` 100% Boring GPUI Shell state machine and pure scene builder.
pub struct BoringShell {
    palette_registry: PaletteRegistry,
    requested_mode: DisplayMode,
    buddy_installed: bool,
    boring_palette_id: String,
    fun_biome_id: String,
    top_bar: TopBarState,
    left_rail: LeftRailState,
    terminal: PtyStreamTerminal,
    right_panel: RightPanelState,
    monitor_wire: MonitorWireState,
    settings: SettingsViewState,
    command_palette_open: bool,
    helper_modal_open: bool,
    session_picker_open: bool,
    focused_id: Option<String>,
    hold_delete_triggered: bool,
    last_tap: Option<(String, Vec<String>, u64)>,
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
        // Grid `80x24` is statically non-zero, so construction cannot fail.
        let terminal = match PtyStreamTerminal::new(active_id, 80, 24) {
            Ok(t) => t,
            Err(_) => unreachable_fallback_terminal(),
        };
        Self {
            palette_registry: PaletteRegistry::new(),
            requested_mode: DisplayMode::Boring,
            buddy_installed: false,
            boring_palette_id: DEFAULT_BORING_PALETTE.to_owned(),
            fun_biome_id: DEFAULT_FUN_BIOME.to_owned(),
            top_bar: TopBarState::default_boring(),
            left_rail,
            terminal,
            right_panel: RightPanelState::default_seeded(),
            monitor_wire: MonitorWireState::new(),
            settings: SettingsViewState::with_core_defaults(),
            command_palette_open: false,
            helper_modal_open: false,
            session_picker_open: false,
            focused_id: Some("terminal_viewport".into()),
            hold_delete_triggered: false,
            last_tap: None,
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
        if !installed {
            self.requested_mode = DisplayMode::Boring;
        }
    }

    /// Switches requested display mode; fails closed to [`DisplayMode::Boring`] when `!buddy_installed`.
    pub fn set_display_mode(&mut self, requested: DisplayMode) -> DisplayMode {
        self.requested_mode = requested;
        self.effective_display_mode()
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

    /// Plugs a custom [`MuxSlotBridge`] into one of the 6 biome/buddy slots (Wave 5 `#11` seam).
    pub fn register_slot_bridge(&mut self, slot: MuxSlotId, bridge: Box<dyn MuxSlotBridge>) {
        self.slots[slot as usize] = bridge;
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        for slot in &mut self.slots {
            slot.on_pack_rev(pack_rev);
        }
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
        self.terminal.attach_stream(stream)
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
        self.terminal.resize(cols, rows)
    }

    /// Pure layout & quad builder (zero side effects on `slots`), preserving §3.4 Strict Layout
    /// Invariance between Boring (`clean-studio`) and Fun (`pixel-biome`) modes.
    #[must_use]
    fn build_canonical_quads(&self, logical_width: u32, logical_height: u32) -> (ResolvedTheme, Vec<SceneQuad>) {
        let theme = self.resolved_theme();
        let w = f64::from(logical_width);
        let h = f64::from(logical_height);
        let content_h = (h - TOP_BAR_HEIGHT).max(1.0);
        let left_w = LEFT_RAIL_WIDTH.min(w * 0.4);
        let show_right =
            self.right_panel.is_open || self.monitor_wire.mode() != MonitorOverlay::Closed;
        let right_w = if show_right {
            RIGHT_PANEL_WIDTH.min(w * 0.4)
        } else {
            0.0
        };
        let center_w = (w - left_w - right_w).max(1.0);

        let mut quads = Vec::with_capacity(96);
        quads.extend(self.top_bar.build_quads(w, &theme));
        quads.extend(self.left_rail.build_quads(
            left_w,
            TOP_BAR_HEIGHT,
            content_h,
            &theme,
            self.top_bar.auth_popover_open,
            self.settings.is_open,
        ));
        quads.extend(self.terminal.build_quads(
            left_w,
            TOP_BAR_HEIGHT,
            center_w,
            content_h,
            &theme,
            self.monitor_wire.mode() != MonitorOverlay::Closed,
        ));
        if show_right {
            quads.extend(self.right_panel.build_quads(
                left_w + center_w,
                TOP_BAR_HEIGHT,
                right_w,
                content_h,
                &theme,
                &self.monitor_wire,
            ));
        }

        // Popovers & centered modals rendered above primary cockpit panes.
        quads.extend(
            self.top_bar
                .build_popover_quads(w, &theme, &self.palette_registry),
        );
        if self.command_palette_open {
            let pal_w = 520.0_f64.min((w - 64.0).max(160.0));
            let pal_h = 240.0_f64.min(content_h * 0.55);
            quads.push(SceneQuad::new(
                "command_palette",
                "overlay",
                ((w - pal_w) * 0.5).floor(),
                TOP_BAR_HEIGHT + 56.0,
                pal_w,
                pal_h,
                theme.tokens.panel,
            ));
        }
        if self.helper_modal_open {
            let hw = 600.0_f64.min((w - 64.0).max(180.0));
            let hh = 320.0_f64.min(content_h * 0.65);
            quads.push(SceneQuad::new(
                "helper_modal",
                "overlay",
                ((w - hw) * 0.5).floor(),
                TOP_BAR_HEIGHT + 48.0,
                hw,
                hh,
                theme.tokens.panel,
            ));
        }
        if self.session_picker_open {
            let sw = 520.0_f64.min((w - 64.0).max(160.0));
            let sh = 280.0_f64.min(content_h * 0.6);
            quads.push(SceneQuad::new(
                "session_picker",
                "overlay",
                ((w - sw) * 0.5).floor(),
                TOP_BAR_HEIGHT + 52.0,
                sw,
                sh,
                theme.tokens.panel,
            ));
        }
        quads.extend(self.settings.build_quads(w, h, &theme));
        (theme, quads)
    }

    /// Builds a [`RenderScene`] and canonical §3.4 invariant [`LayoutRect`]s for the current state,
    /// syncing all 6 [`MuxSlotBridge`] seams strictly after canonical layout extraction.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
        now_ms: u64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let (theme, mut quads) = self.build_canonical_quads(logical_width, logical_height);
        let canonical_rects: Vec<LayoutRect> =
            quads.iter().map(SceneQuad::to_layout_rect).collect();

        // Delegate the 6 biome/buddy slots through MuxSlotBridge (strictly no-op in Boring mode).
        for slot in &mut self.slots {
            if let Some(desc) = slot.sync_frame(now_ms, theme.mode)? {
                quads.extend(desc.quads);
            }
        }

        let scene = RenderScene {
            logical_width,
            logical_height,
            scale,
            clear_color: theme.tokens.bg,
            skin: theme.skin,
            display_mode: theme.mode,
            frame_time_ms: now_ms,
            quads,
        };
        Ok((scene, canonical_rects))
    }

    /// Captures the Variant `#16` shell through [`HeadlessMuxHost::capture_scene`] (Metal offscreen PNG).
    pub fn capture_with_host<T: MuxRenderTarget, C: Clock>(
        &mut self,
        host: &mut HeadlessMuxHost<T, C>,
        req: &CaptureRequest,
    ) -> Result<CaptureResult, RenderError> {
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(1.0);
        let now_ms = host.clock().now_ms();
        let (scene, layout_rects) = self.build_scene(logical_w, logical_h, scale, now_ms)?;
        host.capture_scene(req, &scene, &layout_rects)
    }

    /// Renders and presents the current shell state to an Adapter A live window host (`#12`).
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

    /// Dispatches a batch of `mux.inject` events through real `LayoutRect` hit-testing and
    /// deterministic `Clock` windows (`<= 300ms` double-tap, `>= 1600ms` hold-to-delete).
    pub fn inject_batch(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
    ) -> Result<ShellInjectOutcome, RenderError> {
        batch.validate()?;
        if let Some(ref surface) = batch.surface {
            if surface != "mux" {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surface}'"
                ))));
            }
        }

        let mut dispatched = Vec::with_capacity(batch.events.len());
        for event in &batch.events {
            let (_, quads) =
                self.build_canonical_quads(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT);
            let rects: Vec<LayoutRect> = quads.iter().map(SceneQuad::to_layout_rect).collect();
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
                if norm.iter().any(|m| m == "cmd") {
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
                let mut action = String::new();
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
                    action = self.apply_key_tap(&key_lower, &norm, is_double, now);
                }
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
                } else if self.settings.is_open {
                    self.settings.append_search_text(text);
                    "text:settings_search".to_owned()
                } else if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
                    let mut next = self.monitor_wire.wire_filter().to_owned();
                    next.push_str(text);
                    self.monitor_wire.set_wire_filter(next);
                    "text:wire_filter".to_owned()
                } else if self.terminal.is_attached() {
                    let _ = self.terminal.send_input(text.as_bytes());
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
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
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
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                clock.sleep(Duration::from_millis(*duration_ms));
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                if is_primary && *duration_ms >= HOLD_DELETE_THRESHOLD_MS {
                    if let Some(ref tid) = hit {
                        if let Some(sid) = tid
                            .strip_prefix("session_close_")
                            .or_else(|| tid.strip_prefix("session_tile_"))
                        {
                            if self.left_rail.delete_session(sid) {
                                self.hold_delete_triggered = true;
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
                x,
                y,
                target_id,
                ..
            } => {
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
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
            InjectEvent::Scroll { x, y, .. } => {
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "scroll".into(),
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
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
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
            _ => Err(RenderError::Ctl(CtlError::InvalidParams(
                "unsupported InjectEvent variant for BoringShell".into(),
            ))),
        }
    }

    fn apply_key_tap(&mut self, key: &str, mods: &[String], is_double: bool, now_ms: u64) -> String {
        let has_cmd = mods.iter().any(|m| m == "cmd");
        let has_shift = mods.iter().any(|m| m == "shift");

        if has_cmd {
            match key {
                "n" if has_shift => {
                    let name = self.left_rail.create_folder(None);
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owo-ptyd",
                        "folder.create",
                        42,
                        64,
                        json!({ "name": name }),
                    );
                    return format!("chord:cmd+shift+n->folder:{name}");
                }
                "n" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdN);
                    if is_double {
                        self.session_picker_open = !self.session_picker_open;
                        return format!("chord:cmd+nx2->picker:{}", self.session_picker_open);
                    }
                    let id = self.left_rail.create_quick_session(None);
                    self.terminal.set_session_id(id.clone());
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owo-ptyd",
                        "session.create",
                        68,
                        96,
                        json!({ "session": id }),
                    );
                    return format!("chord:cmd+n->session:{id}");
                }
                "k" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdK);
                    if is_double {
                        self.command_palette_open = false;
                        self.helper_modal_open = !self.helper_modal_open;
                        return format!("chord:cmd+kx2->helper:{}", self.helper_modal_open);
                    }
                    self.command_palette_open = !self.command_palette_open;
                    return format!("chord:cmd+k->palette:{}", self.command_palette_open);
                }
                "m" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdM);
                    let next = self.monitor_wire.on_cmd_m(is_double);
                    if next != MonitorOverlay::Closed {
                        self.right_panel.is_open = true;
                    }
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
                "b" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdB);
                    self.right_panel.toggle_open();
                    if !self.right_panel.is_open {
                        self.monitor_wire.close();
                    }
                    return format!("chord:cmd+b->right_panel:{}", self.right_panel.is_open);
                }
                "r" => {
                    self.left_rail.pressed_key = Some(KeybarKeyId::CmdR);
                    let sid = self.left_rail.active_session_id().to_owned();
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owo-ptyd",
                        "session.refresh",
                        36,
                        64,
                        json!({ "session": sid }),
                    );
                    return "chord:cmd+r->refresh".to_owned();
                }
                "arrowup" | "up" => {
                    let _ = self.left_rail.cycle_session(-1);
                    return "chord:cmd+up->session_prev".to_owned();
                }
                "arrowdown" | "down" => {
                    let _ = self.left_rail.cycle_session(1);
                    return "chord:cmd+down->session_next".to_owned();
                }
                d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() && self.settings.is_open => {
                    let idx = usize::from(d.as_bytes()[0] - b'0');
                    self.settings.select_category_shortcut(idx);
                    return format!("chord:cmd+{d}->settings_cat");
                }
                _ => {}
            }
        } else {
            match key {
                "escape" | "esc" => {
                    if self.left_rail.cancel_inline_edit() {
                        return "key_tap:escape->cancel_rename".to_owned();
                    }
                    self.top_bar.close_popovers();
                    self.settings.close();
                    self.command_palette_open = false;
                    self.helper_modal_open = false;
                    self.session_picker_open = false;
                    self.monitor_wire.close();
                    return "key_tap:escape->close_overlays".to_owned();
                }
                "enter" | "return" => {
                    if let Some(outcome) = self.left_rail.commit_inline_edit() {
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owo-ptyd",
                            "rename.commit",
                            34,
                            72,
                            json!({ "outcome": format!("{outcome:?}") }),
                        );
                        return "key_tap:enter->commit_rename".to_owned();
                    }
                }
                "backspace" => {
                    if self.left_rail.inline_edit().is_some() {
                        self.left_rail.backspace_edit_text();
                        return "key_tap:backspace->inline_edit".to_owned();
                    }
                    if self.settings.is_open {
                        self.settings.backspace_search();
                        return "key_tap:backspace->settings_search".to_owned();
                    }
                }
                _ => {}
            }
        }
        format!("key_tap:{key}")
    }

    fn apply_pointer_click(&mut self, target_id: &str, count: u8, now_ms: u64) -> String {
        match target_id {
            "mux_badge" => {
                let next = match self.effective_display_mode() {
                    DisplayMode::Boring => self.set_display_mode(DisplayMode::Fun),
                    DisplayMode::Fun => self.set_display_mode(DisplayMode::Boring),
                };
                format!("click:mux_badge->mode:{next:?}")
            }
            "auth_pill" => {
                self.top_bar.toggle_auth_popover();
                format!("click:auth_pill->open:{}", self.top_bar.auth_popover_open)
            }
            "palette_picker" => {
                self.top_bar.toggle_palette_popover();
                format!(
                    "click:palette_picker->open:{}",
                    self.top_bar.palette_popover_open
                )
            }
            "keycap_k" => self.apply_key_tap("k", &["cmd".into()], count >= 2, now_ms),
            "keycap_n" => self.apply_key_tap("n", &["cmd".into()], count >= 2, now_ms),
            "keycap_m" | "telemetry_bar" => {
                self.apply_key_tap("m", &["cmd".into()], count >= 2, now_ms)
            }
            "keycap_u" => self.apply_key_tap("u", &["cmd".into()], false, now_ms),
            "keycap_nav" => {
                let _ = self.left_rail.cycle_session(1);
                "click:keycap_nav->cycle".to_owned()
            }
            "keycap_b" => self.apply_key_tap("b", &["cmd".into()], false, now_ms),
            "keycap_r" => self.apply_key_tap("r", &["cmd".into()], false, now_ms),
            "keycap_slash" => self.apply_key_tap("/", &["cmd".into()], false, now_ms),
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
            other => {
                if let Some(folder) = other.strip_prefix("folder_del_") {
                    if let Some(outcome) = self.left_rail.delete_folder_safe(folder) {
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owo-ptyd",
                            "folder.delete",
                            44,
                            88,
                            json!({
                                "folder": outcome.deleted_folder,
                                "mode": "safe_ungroup",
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
                if let Some(sid) = other.strip_prefix("session_tile_") {
                    let _ = self.left_rail.select_session(sid);
                    self.terminal.set_session_id(sid);
                    if count >= 2 {
                        let _ = self.left_rail.start_rename_session(sid);
                        return format!("dblclick:session_tile:{sid}->rename");
                    }
                    return format!("click:session_tile:{sid}");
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
                format!("click:{other}")
            }
        }
    }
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

fn unreachable_fallback_terminal() -> PtyStreamTerminal {
    // 1x1 grid construction is guaranteed non-zero; loop avoids any panic/unwrap lint.
    loop {
        if let Ok(term) = PtyStreamTerminal::new("mux-dev", 1, 1) {
            return term;
        }
    }
}
