//! Variant `#16` `316px` Right Panel (`OwO-Workshop/owo-core-v2#10`).
//!
//! Toggleable via `Cmd+B`. When `Cmd+M` (Monitor) or `Cmd+M x2` (Wire Inspector) is active,
//! the `316px` right panel renders the tab-less Monitor/Wire view directly with ZERO tab bar.

use crate::MonitorOverlay;
use crate::monitor_wire::MonitorWireState;
use crate::palette::ResolvedTheme;
use crate::render_target::SceneQuad;

/// Standard workspace tabs when Monitor / Wire Inspector is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelTab {
    #[default]
    Tickets,
    Speak,
    Files,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketEntry {
    pub id: String,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationEntry {
    pub id: String,
    pub time_label: String,
    pub duration_label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactEntry {
    pub title: String,
    pub kind: String,
    pub updated_label: String,
}

/// State for the `316px` Variant `#16` right panel.
#[derive(Debug, Clone)]
pub struct RightPanelState {
    pub is_open: bool,
    pub active_tab: RightPanelTab,
    pub tickets: Vec<TicketEntry>,
    pub dictations: Vec<DictationEntry>,
    pub artifacts: Vec<ArtifactEntry>,
}

impl Default for RightPanelState {
    fn default() -> Self {
        Self::default_seeded()
    }
}

impl RightPanelState {
    #[must_use]
    pub fn default_seeded() -> Self {
        Self {
            is_open: true,
            active_tab: RightPanelTab::Tickets,
            tickets: vec![
                TicketEntry {
                    id: "#10".into(),
                    title: "Variant #16 100% Boring GPUI shell".into(),
                    status: "in_progress".into(),
                },
                TicketEntry {
                    id: "#11".into(),
                    title: "MuxSkin, SlotCanvas, AtlasCache & AudioQueue".into(),
                    status: "queued".into(),
                },
                TicketEntry {
                    id: "#12".into(),
                    title: "Headless dual-capture & 1000-cycle soak".into(),
                    status: "queued".into(),
                },
            ],
            dictations: vec![DictationEntry {
                id: "dict-1".into(),
                time_label: "just now".into(),
                duration_label: "2.4s".into(),
                text: "Verify Variant #16 Boring shell layout invariants.".into(),
            }],
            artifacts: vec![ArtifactEntry {
                title: "CHARTER.md".into(),
                kind: "spec".into(),
                updated_label: "main".into(),
            }],
        }
    }

    pub fn toggle_open(&mut self) {
        self.is_open = !self.is_open;
    }

    pub fn set_tab(&mut self, tab: RightPanelTab) {
        self.active_tab = tab;
    }

    /// Builds canonical `316px` right-panel quads.
    ///
    /// When `monitor_wire.mode() != Closed`, delegates to the tab-less Monitor/Wire renderer.
    #[must_use]
    pub fn build_quads(
        &self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        theme: &ResolvedTheme,
        monitor_wire: &MonitorWireState,
    ) -> Vec<SceneQuad> {
        let t = &theme.tokens;
        let mut quads = vec![
            SceneQuad::new("right_panel", "panel", x, y, w, h, t.panel),
            SceneQuad::new("right_panel_border", "decoration", x, y, 1.0, h, t.border),
        ];

        if monitor_wire.mode() != MonitorOverlay::Closed {
            quads.extend(monitor_wire.build_panel_quads(x, y, w, h, theme));
            return quads;
        }

        // Standard right panel tabs (Tickets / Speak / Files) when Monitor/Wire is closed.
        let pad = 10.0;
        let inner_w = (w - pad * 2.0).max(24.0);
        let tab_gap = 6.0;
        let tab_w = ((inner_w - tab_gap * 2.0) / 3.0).max(16.0);
        let tabs = [
            (RightPanelTab::Tickets, "right_tab_tickets"),
            (RightPanelTab::Speak, "right_tab_speak"),
            (RightPanelTab::Files, "right_tab_files"),
        ];
        for (idx, (tab, rect_id)) in tabs.iter().enumerate() {
            let tx = x + pad + (idx as f64) * (tab_w + tab_gap);
            let is_active = self.active_tab == *tab;
            quads.push(SceneQuad::new(
                *rect_id,
                "right_panel_tab",
                tx,
                y + pad,
                tab_w,
                24.0,
                if is_active { t.accent } else { t.panel_2 },
            ));
        }

        let mut row_y = y + 46.0;
        match self.active_tab {
            RightPanelTab::Tickets => {
                for (idx, ticket) in self.tickets.iter().enumerate() {
                    if row_y + 44.0 > y + h - 10.0 {
                        break;
                    }
                    quads.push(SceneQuad::new(
                        format!("right_ticket_{idx}"),
                        "panel_item",
                        x + pad,
                        row_y,
                        inner_w,
                        42.0,
                        t.panel_2,
                    ));
                    quads.push(SceneQuad::new(
                        format!("right_ticket_pip_{idx}"),
                        "decoration",
                        x + pad + inner_w - 15.0,
                        row_y + 10.0,
                        7.0,
                        7.0,
                        if ticket.status == "done" {
                            t.ok
                        } else if ticket.status == "in_progress" {
                            t.warn
                        } else {
                            t.idle
                        },
                    ));
                    row_y += 50.0;
                }
            }
            RightPanelTab::Speak => {
                for (idx, _dict) in self.dictations.iter().enumerate() {
                    if row_y + 56.0 > y + h - 10.0 {
                        break;
                    }
                    quads.push(SceneQuad::new(
                        format!("right_dict_{idx}"),
                        "panel_item",
                        x + pad,
                        row_y,
                        inner_w,
                        54.0,
                        t.panel_2,
                    ));
                    row_y += 62.0;
                }
            }
            RightPanelTab::Files | RightPanelTab::Agent => {
                for (idx, _art) in self.artifacts.iter().enumerate() {
                    if row_y + 36.0 > y + h - 10.0 {
                        break;
                    }
                    quads.push(SceneQuad::new(
                        format!("right_artifact_{idx}"),
                        "panel_item",
                        x + pad,
                        row_y,
                        inner_w,
                        34.0,
                        t.panel_2,
                    ));
                    row_y += 42.0;
                }
            }
        }

        quads
    }
}
