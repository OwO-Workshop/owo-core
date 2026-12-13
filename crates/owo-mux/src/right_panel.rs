//! Variant `#16` `316px` Right Panel (`OwO-Workshop/owo-core-v2#10`, `#64`).
//!
//! Toggleable via `Cmd+B`. When `Cmd+M` (Monitor) or `Cmd+M x2` (Wire Inspector) is active,
//! the `316px` right panel renders the tab-less Monitor/Wire view directly with ZERO tab bar.

use owo_ctl::LayoutRect;

use crate::monitor_wire::MonitorWireState;
use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, RenderScene, SceneQuad, SceneText, TextAlign};
use crate::MonitorOverlay;

/// Standard workspace tabs when Monitor / Wire Inspector is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelTab {
    #[default]
    Tickets,
    Speak,
    Files,
}

/// Live OwO Speak capture status displayed in the Right Panel `Speak` tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeakStatus {
    #[default]
    Idle,
    Listening,
    Transcribing,
}

impl SpeakStatus {
    /// Uppercase status label rendered inside the live Speak pill.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Listening => "LISTENING",
            Self::Transcribing => "TRANSCRIBING",
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }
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
    pub speak_status: SpeakStatus,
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
            speak_status: SpeakStatus::Idle,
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
                kind: "local_file".into(),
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

    /// Appends the full Variant `#16` `316px` Right Panel scene (chrome, tabs, `0xProto` text,
    /// bordered/shadowed cards, and interactive hit rects) to `scene` and `hit_rects`.
    // Why: public signature fixed by Wave B/C (#64/#65) layout bounds + scene/hit_rects sinks (8 args).
    #[allow(clippy::too_many_arguments)]
    pub fn append_right_panel_scene(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !self.is_open
            || !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return;
        }
        let t = &theme.tokens;
        let pad = 10.0;
        let inner_w = width - pad * 2.0;
        if inner_w < 24.0 || height < 64.0 {
            return;
        }
        let border_w = t.border_px.max(1.0);

        let panel_quad = SceneQuad::new("right_panel", "panel", x, y, width, height, t.panel)
            .with_border(t.border, border_w)
            .with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha);
        hit_rects.push(panel_quad.to_layout_rect());
        scene.push_quad(panel_quad);

        // 3 uppercase tab buttons: Tickets / Speak / Files
        let tab_gap = 5.0;
        let tab_w = ((inner_w - tab_gap * 2.0) / 3.0).max(16.0);
        let tab_h = 26.0;
        let tab_y = y + pad;
        let tabs = [
            (RightPanelTab::Tickets, "right_tab_tickets", "TICKETS"),
            (RightPanelTab::Speak, "right_tab_speak", "SPEAK"),
            (RightPanelTab::Files, "right_tab_files", "FILES"),
        ];
        for (idx, (tab, rect_id, label)) in tabs.iter().enumerate() {
            let tx = x + pad + (idx as f64) * (tab_w + tab_gap);
            let is_active = self.active_tab == *tab;
            let tab_quad = SceneQuad::new(
                *rect_id,
                "right_panel_tab",
                tx,
                tab_y,
                tab_w,
                tab_h,
                if is_active { t.panel_2 } else { t.surface },
            )
            .with_border(if is_active { t.accent } else { t.border }, border_w);
            hit_rects.push(tab_quad.to_layout_rect());
            scene.push_quad(tab_quad);
            if is_active {
                scene.push_quad(SceneQuad::new(
                    format!("{rect_id}_top_bar"),
                    "decoration",
                    tx,
                    tab_y,
                    tab_w,
                    2.0,
                    t.accent,
                ));
                scene.push_quad(SceneQuad::new(
                    format!("{rect_id}_bottom_bar"),
                    "decoration",
                    tx,
                    tab_y + tab_h - 2.0,
                    tab_w,
                    2.0,
                    t.accent,
                ));
            }
            scene.push_text(SceneText {
                id: format!("{rect_id}_label"),
                x: tx + 2.0,
                y: tab_y + 2.0,
                width: (tab_w - 4.0).max(8.0),
                height: tab_h - 4.0,
                text: (*label).to_owned(),
                font_size: 9.5,
                bold: true,
                color: if is_active { t.accent } else { t.muted },
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });
        }

        // Section header
        let hdr_y = tab_y + tab_h + 8.0;
        let (sec_title, sec_count) = match self.active_tab {
            RightPanelTab::Tickets => ("ACTIVE TICKETS", format!("{} items", self.tickets.len())),
            RightPanelTab::Speak => ("OWO SPEAK", format!("{} recent", self.dictations.len())),
            RightPanelTab::Files => (
                "WORKSPACE ARTIFACTS",
                format!("{} files", self.artifacts.len()),
            ),
        };
        scene.push_text(SceneText {
            id: "right_section_title".into(),
            x: x + pad + 2.0,
            y: hdr_y,
            width: inner_w * 0.65,
            height: 16.0,
            text: sec_title.to_owned(),
            font_size: 9.5,
            bold: true,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        scene.push_text(SceneText {
            id: "right_section_count".into(),
            x: x + pad + inner_w * 0.65,
            y: hdr_y,
            width: inner_w * 0.35 - 2.0,
            height: 16.0,
            text: sec_count,
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: crate::render_target::Z_PANEL,
        });
        scene.push_quad(SceneQuad::new(
            "right_section_divider",
            "decoration",
            x + pad,
            hdr_y + 18.0,
            inner_w,
            1.0,
            t.border,
        ));

        let body_y = hdr_y + 24.0;
        let max_y = y + height - pad;
        let mut sink = SceneSink {
            theme,
            scene,
            hit_rects,
        };
        match self.active_tab {
            RightPanelTab::Tickets => {
                self.append_tickets_tab(x + pad, body_y, inner_w, max_y, &mut sink);
            }
            RightPanelTab::Speak => {
                self.append_speak_tab(x + pad, body_y, inner_w, max_y, &mut sink);
            }
            RightPanelTab::Files => {
                self.append_files_tab(x + pad, body_y, inner_w, max_y, &mut sink);
            }
        }
    }

    fn append_tickets_tab(
        &self,
        rx: f64,
        mut row_y: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let scene = &mut sink.scene;
        let hit_rects = &mut sink.hit_rects;
        let t = &theme.tokens;
        let border_w = t.border_px.max(1.5);
        let card_h = 62.0;
        let max_chars = ((inner_w - 18.0) / 6.8).floor().max(12.0) as usize;

        for ticket in &self.tickets {
            if row_y + card_h > max_y {
                break;
            }
            let slug = ticket.id.trim_start_matches('#');
            let rect_id = format!("right_ticket_{slug}");
            let card = SceneQuad::new(
                &rect_id,
                "panel_item",
                rx,
                row_y,
                inner_w,
                card_h,
                t.surface,
            )
            .with_border(t.border, border_w);
            hit_rects.push(card.to_layout_rect());
            scene.push_quad(card);

            // Ticket ID
            scene.push_text(SceneText {
                id: format!("{rect_id}_id"),
                x: rx + 9.0,
                y: row_y + 6.0,
                width: 72.0,
                height: 16.0,
                text: ticket.id.clone(),
                font_size: 10.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });

            // Status pill + colored status pip
            let (status_label, pip_color) = ticket_status_style(&ticket.status, theme);
            let max_pill_w = (inner_w - 30.0).max(20.0);
            let pill_w = (status_label.len() as f64 * 5.8 + 14.0)
                .clamp(20.0, 92.0)
                .min(max_pill_w);
            let pip_x = rx + inner_w - 16.0;
            let pill_x = (pip_x - 6.0 - pill_w).max(rx + 8.0);
            let mut local_sink = SceneSink {
                theme,
                scene,
                hit_rects,
            };
            push_pill(
                &mut local_sink,
                format!("{rect_id}_status_pill"),
                format!("{rect_id}_status_txt"),
                [pill_x, row_y + 6.0, pill_w, 16.0],
                status_label,
                pip_color,
                t.border,
            );
            scene.push_quad(SceneQuad::new(
                format!("{rect_id}_pip"),
                "decoration",
                pip_x,
                row_y + 10.0,
                7.0,
                7.0,
                pip_color,
            ));

            // Wrapped title lines (up to 2 lines)
            let lines = wrap_text_lines(&ticket.title, max_chars, 2);
            for (li, line) in lines.into_iter().enumerate() {
                scene.push_text(SceneText {
                    id: format!("{rect_id}_title_{li}"),
                    x: rx + 9.0,
                    y: row_y + 24.0 + (li as f64) * 16.0,
                    width: (inner_w - 18.0).max(16.0),
                    height: 16.0,
                    text: line,
                    font_size: 10.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: crate::render_target::Z_PANEL,
                });
            }

            row_y += card_h + 7.0;
        }
    }

    fn append_speak_tab(
        &self,
        rx: f64,
        mut row_y: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let scene = &mut sink.scene;
        let hit_rects = &mut sink.hit_rects;
        let t = &theme.tokens;
        let border_w = t.border_px.max(1.5);

        // Live Speak status pill card
        let pill_h = 36.0;
        if row_y + pill_h <= max_y {
            let active = self.speak_status.is_active();
            if active {
                scene.push_quad(
                    SceneQuad::new(
                        "right_speak_glow",
                        "glow",
                        rx - 2.0,
                        row_y - 2.0,
                        inner_w + 4.0,
                        pill_h + 4.0,
                        t.glow,
                    )
                    .with_radius(2.0),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    "right_speak_status_card",
                    "decoration",
                    rx,
                    row_y,
                    inner_w,
                    pill_h,
                    if active { t.panel_2 } else { t.surface },
                )
                .with_border(if active { t.accent } else { t.border }, border_w),
            );
            let status_color = match self.speak_status {
                SpeakStatus::Idle => t.idle,
                SpeakStatus::Listening => t.accent,
                SpeakStatus::Transcribing => t.warn,
            };
            scene.push_quad(SceneQuad::new(
                "right_speak_status_pip",
                "decoration",
                rx + 10.0,
                row_y + 14.0,
                8.0,
                8.0,
                status_color,
            ));
            scene.push_text(SceneText {
                id: "right_speak_label".into(),
                x: rx + 24.0,
                y: row_y + 9.0,
                width: 110.0,
                height: 18.0,
                text: "OWO SPEAK".into(),
                font_size: 10.0,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            let badge_txt = self.speak_status.label();
            let max_badge_w = (inner_w - 24.0).max(24.0);
            let badge_w = (badge_txt.len() as f64 * 6.2 + 14.0)
                .clamp(24.0, 108.0)
                .min(max_badge_w);
            let badge_x = (rx + inner_w - 8.0 - badge_w).max(rx + 8.0);
            scene.push_quad(
                SceneQuad::new(
                    "right_speak_pill",
                    "decoration",
                    badge_x,
                    row_y + 8.0,
                    badge_w,
                    20.0,
                    t.panel,
                )
                .with_border(if active { t.accent } else { t.border }, 1.0),
            );
            scene.push_text(SceneText {
                id: "right_speak_pill_txt".into(),
                x: badge_x + 2.0,
                y: row_y + 9.0,
                width: (badge_w - 4.0).max(8.0),
                height: 18.0,
                text: badge_txt.to_owned(),
                font_size: 9.0,
                bold: true,
                color: status_color,
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });
            row_y += pill_h + 8.0;
        }

        // Dictation cards with timestamp, duration pill, transcript, and Insert into Terminal button
        let card_h = 94.0;
        let max_chars = ((inner_w - 18.0) / 6.5).floor().max(12.0) as usize;
        for (idx, dict) in self.dictations.iter().enumerate() {
            if row_y + card_h > max_y {
                break;
            }
            let card_id = format!("right_dict_{idx}");
            scene.push_quad(
                SceneQuad::new(
                    &card_id,
                    "panel_item",
                    rx,
                    row_y,
                    inner_w,
                    card_h,
                    t.surface,
                )
                .with_border(t.border, border_w),
            );
            scene.push_text(SceneText {
                id: format!("{card_id}_time"),
                x: rx + 9.0,
                y: row_y + 6.0,
                width: inner_w * 0.6,
                height: 15.0,
                text: dict.time_label.clone(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            let max_dur_w = (inner_w - 24.0).max(20.0);
            let dur_w = (dict.duration_label.len() as f64 * 6.0 + 12.0)
                .clamp(20.0, 72.0)
                .min(max_dur_w);
            let dur_x = (rx + inner_w - 9.0 - dur_w).max(rx + 9.0);
            let mut dur_sink = SceneSink {
                theme,
                scene,
                hit_rects,
            };
            push_pill(
                &mut dur_sink,
                format!("{card_id}_dur_pill"),
                format!("{card_id}_dur_txt"),
                [dur_x, row_y + 6.0, dur_w, 15.0],
                &dict.duration_label,
                t.text,
                t.border,
            );

            let lines = wrap_text_lines(&dict.text, max_chars, 2);
            for (li, line) in lines.into_iter().enumerate() {
                scene.push_text(SceneText {
                    id: format!("{card_id}_txt_{li}"),
                    x: rx + 9.0,
                    y: row_y + 24.0 + (li as f64) * 16.0,
                    width: (inner_w - 18.0).max(16.0),
                    height: 16.0,
                    text: line,
                    font_size: 10.0,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: crate::render_target::Z_PANEL,
                });
            }

            let btn_id = format!("right_speak_insert_{idx}");
            let btn_w = 166.0_f64.min((inner_w - 18.0).max(16.0));
            let btn_y = row_y + card_h - 28.0;
            let btn = SceneQuad::new(
                &btn_id,
                "panel_button",
                rx + 9.0,
                btn_y,
                btn_w,
                21.0,
                t.panel_2,
            )
            .with_border(t.accent, 1.0);
            hit_rects.push(btn.to_layout_rect());
            scene.push_quad(btn);
            scene.push_text(SceneText {
                id: format!("{btn_id}_txt"),
                x: rx + 13.0,
                y: btn_y + 2.0,
                width: (btn_w - 8.0).max(20.0),
                height: 17.0,
                text: "Insert into Terminal".into(),
                font_size: 9.5,
                bold: true,
                color: t.accent,
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });

            row_y += card_h + 7.0;
        }
    }

    fn append_files_tab(
        &self,
        rx: f64,
        mut row_y: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let scene = &mut sink.scene;
        let hit_rects = &mut sink.hit_rects;
        let t = &theme.tokens;
        let border_w = t.border_px.max(1.5);
        let row_h = 52.0;

        for (idx, art) in self.artifacts.iter().enumerate() {
            if row_y + row_h > max_y {
                break;
            }
            let rect_id = format!("right_artifact_{idx}");
            let row_quad =
                SceneQuad::new(&rect_id, "panel_item", rx, row_y, inner_w, row_h, t.surface)
                    .with_border(t.border, border_w);
            hit_rects.push(row_quad.to_layout_rect());
            scene.push_quad(row_quad);

            let max_title_chars = ((inner_w - 18.0) / 6.8).floor().max(10.0) as usize;
            let title_text = truncate_single_line(&art.title, max_title_chars);
            scene.push_text(SceneText {
                id: format!("{rect_id}_title"),
                x: rx + 9.0,
                y: row_y + 6.0,
                width: (inner_w - 18.0).max(16.0),
                height: 17.0,
                text: title_text,
                font_size: 10.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });

            let avail_badges = (inner_w - 24.0).max(24.0);
            let kind_w = (art.kind.len() as f64 * 5.8 + 12.0)
                .clamp(24.0, 96.0)
                .min(avail_badges * 0.52);
            let ts_w = (art.updated_label.len() as f64 * 5.8 + 12.0)
                .clamp(24.0, 88.0)
                .min((avail_badges - kind_w).max(16.0));
            let badge_y = row_y + 27.0;
            let ts_x = (rx + inner_w - 9.0 - ts_w).max(rx + 12.0 + kind_w);
            let mut art_sink = SceneSink {
                theme,
                scene,
                hit_rects,
            };
            push_pill(
                &mut art_sink,
                format!("{rect_id}_kind_pill"),
                format!("{rect_id}_kind_txt"),
                [rx + 9.0, badge_y, kind_w, 16.0],
                &art.kind,
                t.accent,
                t.border,
            );
            push_pill(
                &mut art_sink,
                format!("{rect_id}_ts_pill"),
                format!("{rect_id}_ts_txt"),
                [ts_x, badge_y, ts_w, 16.0],
                &art.updated_label,
                t.muted,
                t.border,
            );

            row_y += row_h + 7.0;
        }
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
            RightPanelTab::Files => {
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

struct SceneSink<'a> {
    theme: &'a ResolvedTheme,
    scene: &'a mut RenderScene,
    hit_rects: &'a mut Vec<LayoutRect>,
}

fn push_pill(
    sink: &mut SceneSink<'_>,
    quad_id: String,
    text_id: String,
    rect: [f64; 4],
    label: &str,
    fg: ColorRgba,
    border: ColorRgba,
) {
    let [px, py, pw, ph] = rect;
    sink.scene.push_quad(
        SceneQuad::new(
            quad_id,
            "decoration",
            px,
            py,
            pw,
            ph,
            sink.theme.tokens.panel_2,
        )
        .with_border(border, 1.0),
    );
    sink.scene.push_text(SceneText {
        id: text_id,
        x: px + 2.0,
        y: py,
        width: (pw - 4.0).max(8.0),
        height: ph,
        text: label.to_owned(),
        font_size: 8.5,
        bold: true,
        color: fg,
        align: TextAlign::Center,
        z_layer: crate::render_target::Z_PANEL,
    });
}

fn ticket_status_style(status: &str, theme: &ResolvedTheme) -> (&'static str, ColorRgba) {
    let norm = status.trim().to_ascii_lowercase();
    match norm.as_str() {
        "done" | "closed" => ("DONE", theme.tokens.ok),
        "in_progress" | "in progress" | "active" => ("IN PROGRESS", theme.tokens.warn),
        _ => ("OPEN", theme.tokens.idle),
    }
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let max_c = max_chars.max(4);
    let count = text.chars().count();
    if count <= max_c {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_c.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn wrap_text_lines(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let max_c = max_chars.max(6);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let words: Vec<&str> = text.split_whitespace().collect();
    for (wi, word) in words.iter().enumerate() {
        let word_len = word.chars().count();
        let cur_len = cur.chars().count();
        let needed = if cur.is_empty() {
            word_len
        } else {
            cur_len + 1 + word_len
        };
        if needed <= max_c {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
        } else if lines.len() + 1 >= max_lines {
            if cur.is_empty() {
                cur = truncate_single_line(word, max_c);
            } else {
                cur = truncate_single_line(&format!("{cur} {word}"), max_c);
            }
            lines.push(cur);
            return lines;
        } else {
            if !cur.is_empty() {
                lines.push(cur);
                cur = String::new();
            }
            if word_len > max_c {
                cur = truncate_single_line(word, max_c);
                if wi + 1 < words.len() && lines.len() + 1 >= max_lines {
                    lines.push(cur);
                    return lines;
                }
            } else {
                cur.push_str(word);
            }
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}
