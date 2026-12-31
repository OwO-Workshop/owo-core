//! Variant `#16` `316px` Right Panel (`OwO-Workshop/owo-core-v2#10`, `#64`, `#76`).
//!
//! Renders:
//! - Crisp `.v16-frame` outer panel at `Z_PANEL` with mixed-case `PxIcon` tabs (`Tickets`, `Speak`, `Artifacts`)
//! - **Tickets tab** + biome-overgrown **Ticket Detail Modal** (`Z_MODAL_SCRIM` / `Z_MODAL` / `Z_MODAL_ORNAMENT`)
//! - **Speak tab** with **Dictate** and **Meeting** action buttons and recent transcripts
//!   with `[← Insert into Terminal]` buttons (`speak_insert_<idx>`)
//! - **Artifacts tab** with single-row OwO artifacts and clickable inline preview / external open state
//! - **Contextual Agent** tab-less mode (`Figma 6:587` `RightPanel_ContextAgent (316px)`) for active `SessionKind::Print` sessions

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::PathBuf;

use owo_ctl::{LayoutRect, TccGateBlockReason, TccProtectedFolder};

use crate::anim::{derive_anim_seed, OrganicAnim, SeededAnimation};
use crate::atlas_cache::{BuddyBadge, BuddyCatalog, BuddyPose, BuddyStyle};
use crate::biome_art;
use crate::left_rail::SessionStatus;
use crate::palette::ResolvedTheme;
use crate::print_view::PrintAmsSlot;
use crate::px_icon::{push_px_icon, px_icon_rgba, BuddyAccessory, BuddyHat, PxIcon};
use crate::render_target::{
    push_pixel_scrollbar, ColorRgba, PixelScrollbarParams, Rect, RenderScene, SceneQuad,
    SceneText, TextAlign, Z_MODAL, Z_MODAL_SCRIM, Z_PANEL, PIXEL_SCROLLBAR_WIDTH,
};
use crate::ChromeStyle;

/// Standard workspace tabs when Monitor / Wire Inspector are inactive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelTab {
    #[default]
    Tickets,
    Speak,
    Files,
}

impl RightPanelTab {
    /// Human-facing tab label rendered in the Right Panel tab strip.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tickets => "Tickets",
            Self::Speak => "Speak",
            Self::Files => "Artifacts",
        }
    }

    /// Canonical lowercase slug persisted in `owod` `mux.workspace`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tickets => "tickets",
            Self::Speak => "speak",
            Self::Files => "files",
        }
    }

    /// Parses a persisted right-panel tab slug.
    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tickets" => Some(Self::Tickets),
            "speak" => Some(Self::Speak),
            "files" | "artifacts" => Some(Self::Files),
            _ => None,
        }
    }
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

/// Summary of an open session participating in a ticket's repository or workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSessionRef {
    /// Stable left-rail session ID routed through `mux.session_select` on activation.
    pub session_id: String,
    /// Human-readable session title shown inside the fold-down row.
    pub title: String,
    /// Compact 3-character uppercase monogram (`SHE`, `CLD`, `AGY`, etc.).
    pub monogram: String,
    /// Current session execution status driving the left status pip color.
    pub status: SessionStatus,
    /// `true` when this session is currently active in the left rail.
    pub is_active: bool,
}

/// Ticket entry projected into the Right Panel Tickets tab and Ticket Detail Modal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TicketEntry {
    /// Issue number or local ticket identifier (e.g. `"#597"` or `"local-1"`).
    pub id: String,
    /// Concise ticket title rendered in the collapsed title-only card and modal header.
    pub title: String,
    /// Canonical lowercase ticket status (`"open"`, `"in_progress"`, `"blocked"`, `"closed"`, ...).
    pub status: String,
    /// Repository slug (`"owner/repo"`) or local workspace directory label.
    pub repo: String,
    /// Full or preview description shown inside the Ticket Detail Modal.
    pub body: String,
    /// Optional issue labels rendered as pills inside the Ticket Detail Modal.
    pub labels: Vec<String>,
    /// Optional external GitHub issue URL for copy/open CTAs inside the modal.
    pub url: Option<String>,
    /// Participating open sessions in deterministic left-rail order.
    pub sessions: Vec<TicketSessionRef>,
    /// Stable cross-repo deduplication and fold-down key (e.g. `"owner/repo#597"` or `"{root}#1"`).
    pub stable_key: String,
}

impl TicketEntry {
    /// Returns [`Self::stable_key`] when populated, or derives a canonical fallback from `(repo, id)`
    /// using the same normalized `id_slug` (stripped of leading `#`) as cross-session deduplication.
    #[must_use]
    pub fn stable_key(&self) -> Cow<'_, str> {
        if !self.stable_key.is_empty() {
            return Cow::Borrowed(self.stable_key.as_str());
        }
        let repo = self.repo.trim().to_ascii_lowercase();
        let id_slug = self.id.trim().trim_start_matches('#').to_ascii_lowercase();
        if repo.is_empty() {
            Cow::Owned(id_slug)
        } else {
            Cow::Owned(format!("{repo}#{id_slug}"))
        }
    }
}

/// One row in the Right Panel Tickets tab virtual list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketListRow {
    /// Title-only ticket card at `ticket_idx`.
    Ticket {
        /// Index into [`RightPanelState::tickets`].
        ticket_idx: usize,
    },
    /// One linked session row rendered beneath an expanded ticket card.
    Session {
        /// Parent ticket index into [`RightPanelState::tickets`].
        ticket_idx: usize,
        /// Child session index into [`TicketEntry::sessions`].
        session_idx: usize,
    },
    /// Muted non-interactive placeholder rendered when an expanded ticket has no linked sessions.
    EmptySessions {
        /// Parent ticket index into [`RightPanelState::tickets`].
        ticket_idx: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationEntry {
    pub id: String,
    pub time_label: String,
    pub duration_label: String,
    pub text: String,
}

pub use owo_ctl::artifacts::ArtifactEntry;

const CTX_AGENT_HDR_H: f64 = 40.0;
const CTX_AGENT_SECTION_GAP: f64 = 10.0;

/// Tab-less Contextual Agent panel state (`Figma 6:587` `RightPanel_ContextAgent (316px)`).
///
/// Replaces the workspace `Tickets | Speak | Artifacts` tab strip for active contextual surfaces
/// (such as `SessionKind::Print`) and hosts live status above the embedded terminal slot owned by
/// [`crate::terminal_workspace::TerminalWorkspace`].
#[derive(Debug, Clone, PartialEq)]
pub struct ContextualAgentState {
    /// Device or surface identifier associated with this contextual panel.
    pub device_id: String,
    /// Display name rendered in the contextual panel header and live-context card.
    pub session_name: String,
    /// Short uppercase status badge displayed in the panel header.
    pub status_badge: String,
    /// Primary live context status line.
    pub context_status_line: String,
    /// Optional secondary telemetry line (e.g. nozzle/bed temperatures).
    pub context_temps_line: Option<String>,
    /// Optional AMS filament swatches shown in the live context card.
    pub ams_slots: Vec<PrintAmsSlot>,
    /// Stable contextual surface key such as `print:<device_id>`.
    pub context_key: String,
    /// Projected live `owo-ptyd` session id backing the embedded terminal slot.
    pub pty_session_id: Option<String>,
    /// Projected compact `AGENT · EFFORT` pill rendered while the embedded terminal attaches.
    pub agent_pill: String,
}

impl ContextualAgentState {
    /// Creates a fresh Contextual Agent state for a `print:<device_id>` session.
    #[must_use]
    pub fn for_print(
        device_id: impl Into<String>,
        session_name: impl Into<String>,
    ) -> Self {
        let device_id = device_id.into();
        Self {
            context_key: format!("print:{device_id}"),
            device_id,
            session_name: session_name.into(),
            status_badge: "OFFLINE".to_owned(),
            context_status_line: "Offline · waiting for owo-printd".to_owned(),
            context_temps_line: None,
            ams_slots: Vec::new(),
            pty_session_id: None,
            agent_pill: "AUTO · LOW".to_owned(),
        }
    }

    fn context_card_height(&self, has_quip: bool) -> f64 {
        let mut h = 50.0;
        if self
            .context_temps_line
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            h += 18.0;
        }
        if !self.ams_slots.is_empty() {
            h += 20.0;
        }
        if has_quip {
            h += 17.0;
        }
        h
    }
}

fn ctx_agent_inner_bounds(panel_rect: Rect) -> Option<Rect> {
    if !panel_rect.x.is_finite()
        || !panel_rect.y.is_finite()
        || !panel_rect.width.is_finite()
        || !panel_rect.height.is_finite()
        || panel_rect.width < 44.0
        || panel_rect.height < 64.0
    {
        return None;
    }
    Some(Rect::new(
        panel_rect.x + RIGHT_PANEL_PAD,
        panel_rect.y + RIGHT_PANEL_PAD,
        (panel_rect.width - RIGHT_PANEL_PAD * 2.0).max(24.0),
        (panel_rect.height - RIGHT_PANEL_PAD * 2.0).max(24.0),
    ))
}

const RIGHT_PANEL_SCROLLBAR_GUTTER: f64 = 10.0;
const RIGHT_PANEL_PAD: f64 = 10.0;
const RIGHT_PANEL_TAB_H: f64 = 26.0;
const RIGHT_PANEL_SECTION_HDR_H: f64 = 24.0;
const RIGHT_PANEL_SPEAK_STAGE_H: f64 = 36.0;
const RIGHT_PANEL_SPEAK_STAGE_GAP: f64 = 10.0;
const RIGHT_PANEL_ARTIFACT_PREVIEW_H: f64 = 84.0;
const RIGHT_PANEL_ARTIFACT_PREVIEW_GAP: f64 = 8.0;
const RIGHT_PANEL_TICKETS_FOOTER_H: f64 = 20.0;
const RIGHT_PANEL_TICKETS_FOOTER_GAP: f64 = 6.0;

/// Formats the Tickets tab / Ticket Modal live refresh timestamp into a human-friendly relative label.
#[must_use]
pub fn format_tickets_updated_label(updated_unix_ms: Option<u64>, now_unix_ms: u64) -> String {
    let Some(ts) = updated_unix_ms else {
        return "Not yet updated".to_owned();
    };
    let elapsed_secs = now_unix_ms.saturating_sub(ts) / 1_000;
    if elapsed_secs < 5 {
        "Updated just now".to_owned()
    } else if elapsed_secs < 60 {
        format!("Updated {elapsed_secs}s ago")
    } else if elapsed_secs < 3_600 {
        format!("Updated {}m ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("Updated {}h ago", elapsed_secs / 3_600)
    } else {
        format!("Updated {}d ago", elapsed_secs / 86_400)
    }
}

struct TicketCardLayout {
    lines: Vec<String>,
    card_h: f64,
    title_w: f64,
    show_detail: bool,
    show_count: bool,
}

#[derive(Debug, Clone, Copy)]
struct RightTabScrollLayout {
    content_w: f64,
    content_h: f64,
    viewport_h: f64,
    max_scroll: f64,
    scrollable: bool,
    effective_scroll: f64,
    list_top: f64,
    list_bottom: f64,
    preview_y: Option<f64>,
}

/// Structured macOS TCC pause state rendered as a wrapped 3-part card (`What` / `Cause` / `Fix`)
/// with clickable recovery buttons in the Right Panel Tickets and Artifacts tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RightPanelTccCard {
    /// Protected macOS folder scope that is currently paused (`Documents`, `Downloads`, ...).
    pub folder: TccProtectedFolder,
    /// Concrete fail-closed reason explaining why background scanning is paused.
    pub reason: TccGateBlockReason,
    /// Offending bundle display names when `reason == TccGateBlockReason::DrUnstable`.
    pub unstable_bundles: Vec<String>,
}

/// Update directive for [`RightPanelState::tcc_card`] emitted inside [`WorkspacePanelProjection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveTccCardUpdate {
    /// Authoritatively replace `RightPanelState::tcc_card` (active scope or TCC state changed).
    Replace(Option<RightPanelTccCard>),
    /// Keep any existing `RightPanelState::tcc_card` (steady-state ticket refresh with no scope
    /// or TCC state transition, preserving an already-staged active TCC/audit CTA card).
    PreserveExisting,
}

/// Which Right Panel slices [`RightPanelState::apply_workspace_projection`] updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelProjectionScope {
    /// Atomically update tickets, scope label, active/sibling TCC cards, artifacts, and artifact error.
    Full,
    /// Update only tickets, timestamp, and empty reason (preserves demo artifacts and TCC cards).
    TicketsOnly,
    /// Update only artifacts, inline preview, and artifact error (preserves demo tickets).
    ArtifactsOnly,
    /// Update only active/sibling TCC cards (enforces active-over-sibling and non-empty-tickets invariants).
    TccCardsOnly,
}

/// Unified Right Panel projection emitted by `WorkspaceDataEngine::project_panel` and applied
/// atomically through [`RightPanelState::apply_workspace_projection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePanelProjection {
    /// Deduplicated workspace-wide tickets with linked open sessions in left-rail order.
    pub tickets: Vec<TicketEntry>,
    /// Truthful empty-state, stale-cache, or TCC pause notice for the Tickets tab.
    pub tickets_empty_reason: Option<String>,
    /// Most recent `updated_unix_ms` across contributing ticket roots.
    pub tickets_updated_unix_ms: Option<u64>,
    /// Aggregated workspace/repo scope label (`repo` or `N repos`), if available.
    pub scope_label: Option<String>,
    /// Merged artifacts strictly scoped to the active session (zero cross-session bleed).
    pub artifacts: Vec<ArtifactEntry>,
    /// Clears `preview_artifact_idx` when active session or CWD changed.
    pub reset_artifact_preview: bool,
    /// Truthful artifact-tab error or active-session TCC pause notice.
    pub artifact_list_error: Option<String>,
    /// Directive controlling the private active-session TCC pause card.
    pub active_tcc_card: ActiveTccCardUpdate,
    /// Sibling-session TCC pause card shown only in the Tickets tab when tickets are empty.
    pub sibling_tickets_tcc_card: Option<RightPanelTccCard>,
    /// Representative `(session_id, cwd)` to refresh immediately when a protected folder
    /// transitioned `Paused -> Allowed` during this projection.
    pub unlock_refresh_target: Option<(String, String)>,
}

impl WorkspacePanelProjection {
    /// Constructs a TCC-card-only projection for [`PanelProjectionScope::TccCardsOnly`].
    #[must_use]
    pub const fn tcc_cards(
        active_tcc_card: ActiveTccCardUpdate,
        sibling_tickets_tcc_card: Option<RightPanelTccCard>,
    ) -> Self {
        Self {
            tickets: Vec::new(),
            tickets_empty_reason: None,
            tickets_updated_unix_ms: None,
            scope_label: None,
            artifacts: Vec::new(),
            reset_artifact_preview: false,
            artifact_list_error: None,
            active_tcc_card,
            sibling_tickets_tcc_card,
            unlock_refresh_target: None,
        }
    }
}

/// State for the `316px` Variant `#16` right panel.
#[derive(Debug, Clone)]
pub struct RightPanelState {
    pub is_open: bool,
    pub active_tab: RightPanelTab,
    pub speak_status: SpeakStatus,
    /// Whether an OwO Speak meeting recording is currently active.
    pub speak_meeting_active: bool,
    /// Whether `owo-speak` daemon is currently online (false shows `SPEAK OFFLINE` in live mode).
    pub speak_online: bool,
    /// Truthful empty-state or stale-cache notice shown in the Tickets tab or footer.
    pub tickets_empty_reason: Option<String>,
    /// Active-session structured TCC pause card rendered in Tickets and Artifacts empty states.
    /// Private so all mutations route atomically through [`Self::apply_workspace_projection`].
    tcc_card: Option<RightPanelTccCard>,
    /// Sibling-session TCC pause card shown only in the Tickets tab when aggregated tickets are
    /// empty (never bleeds onto an unrelated session's Artifacts tab). Private so all mutations
    /// route atomically through [`Self::apply_workspace_projection`].
    tickets_tcc_card: Option<RightPanelTccCard>,
    /// Unix epoch milliseconds when live tickets were last refreshed (`None` if never polled).
    pub tickets_updated_unix_ms: Option<u64>,
    /// Aggregated workspace/repo scope label rendered in the Tickets footer (`repo` or `N repos`).
    pub active_workspace_label: Option<String>,
    /// Optional deterministic clock override for relative timestamp formatting in headless/tests.
    pub now_unix_ms_override: Option<u64>,
    pub tickets: Vec<TicketEntry>,
    /// Stable ticket keys whose session fold-down list is currently expanded.
    pub expanded_tickets: BTreeSet<String>,
    pub dictations: Vec<DictationEntry>,
    pub artifacts: Vec<ArtifactEntry>,
    pub artifact_list_error: Option<String>,
    /// Index into `tickets` for the open Ticket Detail Modal (`24-modal-ticket-detail.png`).
    pub open_ticket_idx: Option<usize>,
    /// Index into `artifacts` for the active inline preview state (`26-right-tab-files.png`).
    pub preview_artifact_idx: Option<usize>,
    /// Queued external open request for `.html`/`.png`/`.pdf` artifacts clicked by the user.
    pub pending_artifact_open: Option<PathBuf>,
    /// Queued remote `ptyd.artifact_pull` request when a remote artifact entry is selected.
    pub pending_artifact_pull: Option<owo_ctl::ArtifactRef>,
    /// 8-bar normalized waveform amplitudes (`0..=100`) rendered in the Speak Floating Pill.
    pub speak_bars: [u8; 8],
    /// Whether `speak.encrypt` (`.owoe · keychain`) is enabled vs `0600 · local`.
    pub speak_encrypted: bool,
    /// Buddy species slug shown inside the Right Panel buddy header / Speak pill (`"owo_bot"` default).
    pub speak_buddy_id: String,
    /// Mirrors `buddy.enabled` so World (`display.biome`) and Actor (`buddy.enabled`) stay composable.
    pub show_buddy_avatar: bool,
    /// Live reactive pose mirrored from the active session & habitat buddy.
    pub buddy_pose: BuddyPose,
    /// Live reactive badge mirrored from the active session & habitat buddy.
    pub buddy_badge: BuddyBadge,
    /// Latest live buddy reaction quip surfaced in the Right Panel contextual agent header.
    pub buddy_quip: Option<String>,
    /// Freezes waveform & modal ornament animations when `display.reduce_motion` is `ON`.
    pub reduce_motion: bool,
    /// Keyboard panel focus outline (`.v16-panel-focused`).
    pub is_focused: bool,
    /// Keyboard-focused item index inside the active right-panel tab.
    pub focused_item_idx: Option<usize>,
    /// Optional hovered element ID for accent border highlight.
    pub hovered_id: Option<String>,
    /// When `Some`, replaces the `Tickets | Speak | Artifacts` tab strip with the tab-less
    /// Contextual Agent panel (`Figma 6:587` `RightPanel_ContextAgent (316px)`).
    pub ctx_agent: Option<ContextualAgentState>,
    /// Whether the Contextual Agent terminal viewport (`ctx_agent_terminal`) owns focus.
    pub ctx_agent_focused: bool,
    /// Per-tab vertical scroll offsets in logical pixels (`[Tickets, Speak, Files/Artifacts]`).
    scroll_offsets_px: [f64; 3],
}

impl Default for RightPanelState {
    fn default() -> Self {
        Self::empty_live()
    }
}

impl RightPanelState {
    #[must_use]
    pub fn default_seeded() -> Self {
        Self {
            is_open: true,
            active_tab: RightPanelTab::Tickets,
            speak_status: SpeakStatus::Idle,
            speak_meeting_active: false,
            speak_online: true,
            tickets_empty_reason: None,
            tcc_card: None,
            tickets_tcc_card: None,
            tickets_updated_unix_ms: None,
            active_workspace_label: None,
            now_unix_ms_override: None,
            tickets: vec![
                TicketEntry {
                    id: "#140".into(),
                    title: "Warm launchd peer handoff".into(),
                    status: "done".into(),
                    repo: "OwO-Workshop/owo-spec".into(),
                    body: "Verify warm launchd socket-activation handoff via LOCAL_PEERTOKEN on macOS so owod.sock never rejects same-UID peers.".into(),
                    labels: Vec::new(),
                    url: None,
                    sessions: Vec::new(),
                    stable_key: "owo-workshop/owo-spec#140".into(),
                },
                TicketEntry {
                    id: "#141".into(),
                    title: "0xProto default mono font".into(),
                    status: "in_progress".into(),
                    repo: "OwO-Workshop/owo-spec".into(),
                    body: "Adopt OFL-1.1 0xProto across tokens, UI-Kit (<30 KiB), schemas, and propagate to downstream OwO repos.".into(),
                    labels: Vec::new(),
                    url: None,
                    sessions: Vec::new(),
                    stable_key: "owo-workshop/owo-spec#141".into(),
                },
                TicketEntry {
                    id: "#139".into(),
                    title: "Control robustness wave".into(),
                    status: "todo".into(),
                    repo: "OwO-Workshop/owo-control".into(),
                    body: "Harden owod reactor offload, .app cold-start paths, auto-bootstrap owo-hw-broker, and clean up legacy launchd plists.".into(),
                    labels: Vec::new(),
                    url: None,
                    sessions: Vec::new(),
                    stable_key: "owo-workshop/owo-control#139".into(),
                },
            ],
            expanded_tickets: BTreeSet::new(),
            dictations: vec![
                DictationEntry {
                    id: "dict-1".into(),
                    time_label: "1m ago".into(),
                    duration_label: "4.2s".into(),
                    text: "cargo test -p owo-mux-core\nowo status --verbose".into(),
                },
                DictationEntry {
                    id: "dict-2".into(),
                    time_label: "6m ago".into(),
                    duration_label: "2.9s".into(),
                    text: "./scripts/test-sync-spec.sh && git status -sb".into(),
                },
                DictationEntry {
                    id: "dict-3".into(),
                    time_label: "14m ago".into(),
                    duration_label: "5.4s".into(),
                    text: "Summarize open tickets #141 and #139, then verify warm launchd handoff across OwO v2 daemons.".into(),
                },
                DictationEntry {
                    id: "dict-4".into(),
                    time_label: "28m ago".into(),
                    duration_label: "3.1s".into(),
                    text: "Inspect 0xProto font rendering and verify layout parity across Fun and Boring modes.".into(),
                },
            ],
            artifact_list_error: None,
            artifacts: vec![
                ArtifactEntry {
                    title: "plan.md".into(),
                    kind: "Plan".into(),
                    updated_label: "2m ago".into(),
                    preview: "Wave 2D right-panel, overgrown monitor/wire, and unified settings parity plan.".into(),
                    path: None,
                    remote_ref: None,
                },
                ArtifactEntry {
                    title: "critique-digest.md".into(),
                    kind: "Design Audit".into(),
                    updated_label: "just now".into(),
                    preview: "Variant #16 visual parity audit across Ancient Temple, Space, and 4 Boring palettes.".into(),
                    path: None,
                    remote_ref: None,
                },
                ArtifactEntry {
                    title: "0xProto Font Spec".into(),
                    kind: "Tokens".into(),
                    updated_label: "5m ago".into(),
                    preview: "Bundled OFL-1.1 0xProto monospace metrics and tabular numerals specification.".into(),
                    path: None,
                    remote_ref: None,
                },
            ],
            open_ticket_idx: None,
            preview_artifact_idx: None,
            pending_artifact_open: None,
            pending_artifact_pull: None,
            speak_bars: [22, 34, 48, 30, 56, 40, 26, 32],
            speak_encrypted: false,
            speak_buddy_id: "owo_bot".into(),
            show_buddy_avatar: true,
            buddy_pose: BuddyPose::Typing,
            buddy_badge: BuddyBadge::None,
            buddy_quip: None,
            reduce_motion: false,
            is_focused: false,
            focused_item_idx: None,
            hovered_id: None,
            ctx_agent: None,
            ctx_agent_focused: false,
            scroll_offsets_px: [0.0; 3],
        }
    }

    /// Creates a 100% truthful empty right panel for live mode (`OwO-Workshop/owo-core-v2#95`):
    /// zero fake tickets, zero fake transcripts, zero fake files, `speak_online = false`.
    #[must_use]
    pub fn empty_live() -> Self {
        Self {
            is_open: true,
            active_tab: RightPanelTab::Tickets,
            speak_status: SpeakStatus::Idle,
            speak_meeting_active: false,
            speak_online: false,
            tickets_empty_reason: Some("No open issues".into()),
            tcc_card: None,
            tickets_tcc_card: None,
            tickets_updated_unix_ms: None,
            active_workspace_label: None,
            now_unix_ms_override: None,
            tickets: Vec::new(),
            expanded_tickets: BTreeSet::new(),
            dictations: Vec::new(),
            artifact_list_error: None,
            artifacts: Vec::new(),
            open_ticket_idx: None,
            preview_artifact_idx: None,
            pending_artifact_open: None,
            pending_artifact_pull: None,
            speak_bars: [16, 16, 16, 16, 16, 16, 16, 16],
            speak_encrypted: false,
            speak_buddy_id: "owo_bot".into(),
            show_buddy_avatar: true,
            buddy_pose: BuddyPose::Typing,
            buddy_badge: BuddyBadge::None,
            buddy_quip: None,
            reduce_motion: false,
            is_focused: false,
            focused_item_idx: None,
            hovered_id: None,
            ctx_agent: None,
            ctx_agent_focused: false,
            scroll_offsets_px: [0.0; 3],
        }
    }

    /// Returns `true` when the tab-less Contextual Agent mode replaces the workspace tabs.
    #[must_use]
    pub const fn is_contextual_agent_active(&self) -> bool {
        self.ctx_agent.is_some()
    }

    const fn tab_scroll_index(tab: RightPanelTab) -> usize {
        match tab {
            RightPanelTab::Tickets => 0,
            RightPanelTab::Speak => 1,
            RightPanelTab::Files => 2,
        }
    }

    /// Current vertical scroll offset in logical pixels for the active tab (0 in contextual mode,
    /// where scrolling is owned by the embedded terminal slot).
    #[must_use]
    pub const fn scroll_offset_px(&self) -> f64 {
        if self.ctx_agent.is_some() {
            0.0
        } else {
            self.scroll_offsets_px[Self::tab_scroll_index(self.active_tab)]
        }
    }

    /// Current vertical scroll offset in logical pixels for a specific tab.
    #[must_use]
    pub const fn scroll_offset_px_for(&self, tab: RightPanelTab) -> f64 {
        self.scroll_offsets_px[Self::tab_scroll_index(tab)]
    }

    /// Sets vertical scroll offset in logical pixels for the active tab.
    pub fn set_scroll_offset_px(&mut self, offset_px: f64) {
        if !offset_px.is_finite() || self.ctx_agent.is_some() {
            return;
        }
        self.scroll_offsets_px[Self::tab_scroll_index(self.active_tab)] = offset_px.max(0.0);
    }

    /// Computes maximum vertical scroll offset in logical pixels for the active tab within
    /// `panel_bounds` (`0.0` in contextual mode where the embedded terminal scrolls itself).
    #[must_use]
    pub fn max_scroll_px(&self, panel_bounds: Rect) -> f64 {
        if self.ctx_agent.is_some() {
            return 0.0;
        }
        let Some((_, list_top, inner_w, max_y)) =
            self.panel_list_region(self.active_tab, panel_bounds)
        else {
            return 0.0;
        };
        self.compute_tab_scroll_layout(self.active_tab, list_top, inner_w, max_y)
            .max_scroll
    }

    /// Scrolls the active tab vertically by `delta_px` (positive scrolls down) clamped to
    /// `0..=max_scroll_px`.
    pub fn scroll_by_px(&mut self, delta_px: f64, panel_bounds: Rect) -> f64 {
        if self.ctx_agent.is_some() {
            return 0.0;
        }
        let idx = Self::tab_scroll_index(self.active_tab);
        if !delta_px.is_finite() {
            return self.scroll_offsets_px[idx];
        }
        let max_scroll = self.max_scroll_px(panel_bounds);
        let base = self.scroll_offsets_px[idx].clamp(0.0, max_scroll);
        self.scroll_offsets_px[idx] = (base + delta_px).clamp(0.0, max_scroll);
        self.scroll_offsets_px[idx]
    }

    /// Minimally adjusts the active tab's scroll offset so `focused_item_idx` stays visible.
    pub fn ensure_focused_item_visible(&mut self, panel_bounds: Rect) {
        let Some(target_idx) = self.focused_item_idx else {
            return;
        };
        let tab = self.active_tab;
        let Some((_, list_top, inner_w, max_y)) = self.panel_list_region(tab, panel_bounds) else {
            return;
        };
        let layout = self.compute_tab_scroll_layout(tab, list_top, inner_w, max_y);
        let Some((top, bottom)) = self.tab_item_span(tab, target_idx, layout.content_w) else {
            return;
        };
        let slot = Self::tab_scroll_index(tab);
        let mut next = self.scroll_offsets_px[slot].clamp(0.0, layout.max_scroll);
        if top < next {
            next = top;
        } else if bottom > next + layout.viewport_h {
            next = (bottom - layout.viewport_h).max(0.0);
        }
        self.scroll_offsets_px[slot] = next.clamp(0.0, layout.max_scroll);
    }

    fn panel_list_region(
        &self,
        tab: RightPanelTab,
        panel_bounds: Rect,
    ) -> Option<(f64, f64, f64, f64)> {
        if !self.is_open
            || self.ctx_agent.is_some()
            || !panel_bounds.x.is_finite()
            || !panel_bounds.y.is_finite()
            || !panel_bounds.width.is_finite()
            || !panel_bounds.height.is_finite()
        {
            return None;
        }
        let inner_w = panel_bounds.width - RIGHT_PANEL_PAD * 2.0;
        if inner_w < 24.0 || panel_bounds.height < 64.0 {
            return None;
        }
        let rx = panel_bounds.x + RIGHT_PANEL_PAD;
        let body_top = panel_bounds.y + RIGHT_PANEL_PAD + RIGHT_PANEL_TAB_H + 8.0;
        let max_y = panel_bounds.y + panel_bounds.height - RIGHT_PANEL_PAD;
        let list_top = match tab {
            RightPanelTab::Tickets | RightPanelTab::Files => body_top + RIGHT_PANEL_SECTION_HDR_H,
            RightPanelTab::Speak => {
                let mut y = body_top + RIGHT_PANEL_SECTION_HDR_H;
                if y + RIGHT_PANEL_SPEAK_STAGE_H <= max_y {
                    y += RIGHT_PANEL_SPEAK_STAGE_H + RIGHT_PANEL_SPEAK_STAGE_GAP;
                }
                y + RIGHT_PANEL_SECTION_HDR_H
            }
        };
        Some((rx, list_top, inner_w, max_y))
    }

    fn ticket_card_title_layout(ticket: &TicketEntry, content_w: f64) -> TicketCardLayout {
        let show_detail = content_w >= 54.0;
        let show_count = !ticket.sessions.is_empty() && content_w >= 76.0;
        let count_w = if show_count {
            let digits = ticket.sessions.len().checked_ilog10().map_or(1, |d| d + 1);
            ((digits as f64) * 5.8 + 8.0).clamp(16.0, 32.0)
        } else {
            0.0
        };
        let detail_reserved = if show_detail { 26.0 } else { 0.0 };
        let title_w =
            (content_w - 22.0 - detail_reserved - count_w - 6.0).clamp(16.0, (content_w - 24.0).max(16.0));
        let max_chars = (title_w / 6.7).floor().max(4.0) as usize;
        let lines = wrap_text_lines(&ticket.title, max_chars, 2);
        let card_h = if lines.len() > 1 { 52.0 } else { 36.0 };
        TicketCardLayout {
            lines,
            card_h,
            title_w,
            show_detail,
            show_count,
        }
    }

    fn ticket_virtual_rows(&self) -> Vec<TicketListRow> {
        let mut rows = Vec::with_capacity(self.tickets.len());
        for (ticket_idx, ticket) in self.tickets.iter().enumerate() {
            rows.push(TicketListRow::Ticket { ticket_idx });
            if self.expanded_tickets.contains(ticket.stable_key().as_ref()) {
                if ticket.sessions.is_empty() {
                    rows.push(TicketListRow::EmptySessions { ticket_idx });
                } else {
                    for session_idx in 0..ticket.sessions.len() {
                        rows.push(TicketListRow::Session {
                            ticket_idx,
                            session_idx,
                        });
                    }
                }
            }
        }
        rows
    }

    fn ticket_row_height_and_gap(
        &self,
        rows: &[TicketListRow],
        row_pos: usize,
        content_w: f64,
    ) -> Option<(f64, f64)> {
        let row = rows.get(row_pos)?;
        let next_row = rows.get(row_pos + 1);
        match row {
            TicketListRow::Ticket { ticket_idx } => {
                let ticket = self.tickets.get(*ticket_idx)?;
                let layout = Self::ticket_card_title_layout(ticket, content_w);
                let gap = match next_row {
                    Some(
                        TicketListRow::Session {
                            ticket_idx: next_t, ..
                        }
                        | TicketListRow::EmptySessions { ticket_idx: next_t },
                    ) if *next_t == *ticket_idx => 3.0,
                    _ => 6.0,
                };
                Some((layout.card_h, gap))
            }
            TicketListRow::Session { ticket_idx, .. } => {
                let gap = match next_row {
                    Some(TicketListRow::Session {
                        ticket_idx: next_t, ..
                    }) if *next_t == *ticket_idx => 3.0,
                    _ => 6.0,
                };
                Some((26.0, gap))
            }
            TicketListRow::EmptySessions { .. } => Some((24.0, 6.0)),
        }
    }

    fn tab_item_height_and_gap(
        &self,
        tab: RightPanelTab,
        idx: usize,
        content_w: f64,
    ) -> Option<(f64, f64)> {
        match tab {
            RightPanelTab::Tickets => None,
            RightPanelTab::Speak => {
                let dict = self.dictations.get(idx)?;
                let max_chars = ((content_w - 18.0) / 6.6).floor().max(12.0) as usize;
                let lines = wrap_multiline_text(&dict.text, max_chars, 4);
                let text_h = (lines.len().max(1) as f64) * 15.0;
                let card_h = 26.0 + text_h + 32.0;
                Some((card_h, 7.0))
            }
            RightPanelTab::Files => {
                let art = self.artifacts.get(idx)?;
                let kind_w = (art.kind.len() as f64 * 5.4 + 12.0).clamp(32.0, 88.0);
                let ts_w = (art.updated_label.len() as f64 * 5.4 + 12.0).clamp(36.0, 68.0);
                let badges_w = kind_w + ts_w + 5.0;
                let title_avail = (content_w - 28.0 - badges_w - 8.0).max(48.0);
                let max_title_chars = (title_avail / 6.4).floor().max(8.0) as usize;
                let title_lines = wrap_text_lines(&art.title, max_title_chars, 2);
                let row_h = if title_lines.len() > 1 { 46.0 } else { 34.0 };
                Some((row_h, 6.0))
            }
        }
    }

    fn tab_content_height(&self, tab: RightPanelTab, content_w: f64) -> f64 {
        let count = match tab {
            RightPanelTab::Tickets => {
                let rows = self.ticket_virtual_rows();
                let mut virtual_y = 0.0;
                let mut last_bottom = 0.0;
                for pos in 0..rows.len() {
                    if let Some((item_h, gap)) =
                        self.ticket_row_height_and_gap(&rows, pos, content_w)
                    {
                        last_bottom = virtual_y + item_h;
                        virtual_y += item_h + gap;
                    }
                }
                return last_bottom;
            }
            RightPanelTab::Speak => self.dictations.len(),
            RightPanelTab::Files => self.artifacts.len(),
        };
        let mut virtual_y = 0.0;
        let mut last_bottom = 0.0;
        for idx in 0..count {
            if let Some((item_h, gap)) = self.tab_item_height_and_gap(tab, idx, content_w) {
                last_bottom = virtual_y + item_h;
                virtual_y += item_h + gap;
            }
        }
        last_bottom
    }

    fn tab_item_span(
        &self,
        tab: RightPanelTab,
        target_idx: usize,
        content_w: f64,
    ) -> Option<(f64, f64)> {
        if tab == RightPanelTab::Tickets {
            let rows = self.ticket_virtual_rows();
            let mut virtual_y = 0.0;
            let mut nav_idx = 0usize;
            for (pos, row) in rows.iter().enumerate() {
                let (item_h, gap) = self.ticket_row_height_and_gap(&rows, pos, content_w)?;
                let is_nav = !matches!(row, TicketListRow::EmptySessions { .. });
                if is_nav {
                    if nav_idx == target_idx {
                        return Some((virtual_y, virtual_y + item_h));
                    }
                    nav_idx += 1;
                }
                virtual_y += item_h + gap;
            }
            return None;
        }
        let mut virtual_y = 0.0;
        for idx in 0..=target_idx {
            let (item_h, gap) = self.tab_item_height_and_gap(tab, idx, content_w)?;
            if idx == target_idx {
                return Some((virtual_y, virtual_y + item_h));
            }
            virtual_y += item_h + gap;
        }
        None
    }

    fn compute_tab_scroll_layout(
        &self,
        tab: RightPanelTab,
        list_top: f64,
        inner_w: f64,
        max_y: f64,
    ) -> RightTabScrollLayout {
        let has_preview = tab == RightPanelTab::Files
            && self
                .preview_artifact_idx
                .and_then(|i| self.artifacts.get(i))
                .is_some()
            && max_y - list_top >= RIGHT_PANEL_ARTIFACT_PREVIEW_H;
        let has_tickets_footer = tab == RightPanelTab::Tickets
            && max_y - list_top >= RIGHT_PANEL_TICKETS_FOOTER_H + 24.0;
        let (list_bottom, preview_y) = if has_preview {
            let py = max_y - RIGHT_PANEL_ARTIFACT_PREVIEW_H;
            (
                (py - RIGHT_PANEL_ARTIFACT_PREVIEW_GAP).max(list_top),
                Some(py),
            )
        } else if has_tickets_footer {
            (
                (max_y - RIGHT_PANEL_TICKETS_FOOTER_H - RIGHT_PANEL_TICKETS_FOOTER_GAP)
                    .max(list_top),
                None,
            )
        } else {
            (max_y, None)
        };
        let viewport_h = (list_bottom - list_top).max(0.0);
        let raw_content_h = self.tab_content_height(tab, inner_w);
        let scrollable = raw_content_h > viewport_h && viewport_h > 8.0;
        let content_w = if scrollable {
            (inner_w - RIGHT_PANEL_SCROLLBAR_GUTTER).max(32.0)
        } else {
            inner_w
        };
        let content_h = if scrollable {
            self.tab_content_height(tab, content_w)
        } else {
            raw_content_h
        };
        let max_scroll = (content_h - viewport_h).max(0.0);
        let effective_scroll =
            self.scroll_offsets_px[Self::tab_scroll_index(tab)].clamp(0.0, max_scroll);
        RightTabScrollLayout {
            content_w,
            content_h,
            viewport_h,
            max_scroll,
            scrollable,
            effective_scroll,
            list_top,
            list_bottom,
            preview_y,
        }
    }

    pub fn toggle_open(&mut self) {
        self.is_open = !self.is_open;
    }

    /// Returns the formatted relative last-updated label for the Tickets tab / modal footer.
    #[must_use]
    pub fn tickets_updated_label(&self) -> String {
        let now_ms = self
            .now_unix_ms_override
            .unwrap_or_else(crate::live_data::current_unix_ms);
        if !self.tickets.is_empty() && self.tickets_empty_reason.is_some() {
            return "Cached · retry ⌘R".to_owned();
        }
        format_tickets_updated_label(self.tickets_updated_unix_ms, now_ms)
    }

    pub fn set_tab(&mut self, tab: RightPanelTab) {
        self.active_tab = tab;
        if self.focused_item_idx.is_some() {
            let len = self.active_tab_item_len();
            self.focused_item_idx = if len > 0 { Some(0) } else { None };
        }
    }

    /// Steps across `Tickets <-> Speak <-> Files` tabs (wrapping) and resets keyboard item focus.
    pub fn cycle_tab(&mut self, delta: isize) -> RightPanelTab {
        const ORDER: [RightPanelTab; 3] = [
            RightPanelTab::Tickets,
            RightPanelTab::Speak,
            RightPanelTab::Files,
        ];
        let cur = ORDER
            .iter()
            .position(|&t| t == self.active_tab)
            .unwrap_or(0) as isize;
        let next = ORDER[(cur + delta).rem_euclid(ORDER.len() as isize) as usize];
        self.set_tab(next);
        next
    }

    /// Returns `true` when the ticket at `idx` currently has its session fold-down expanded.
    #[must_use]
    pub fn is_ticket_expanded(&self, idx: usize) -> bool {
        self.tickets
            .get(idx)
            .is_some_and(|t| self.expanded_tickets.contains(t.stable_key().as_ref()))
    }

    /// Toggles the session fold-down state for the ticket at `idx`, returning the new expanded state.
    pub fn toggle_ticket_expanded(&mut self, idx: usize) -> bool {
        let Some(key) = self
            .tickets
            .get(idx)
            .map(|t| t.stable_key().into_owned())
        else {
            return false;
        };
        let was_focused_child = matches!(
            self.focused_ticket_row(),
            Some(TicketListRow::Session { ticket_idx, .. }) if ticket_idx == idx
        );
        let expanded = if self.expanded_tickets.remove(&key) {
            false
        } else {
            self.expanded_tickets.insert(key);
            true
        };
        if !expanded && was_focused_child {
            self.focused_item_idx = self.ticket_nav_index_for_ticket(idx);
        }
        self.clamp_ticket_focus();
        expanded
    }

    /// Sets the session fold-down state for the ticket at `idx`, returning `true` if state changed.
    pub fn set_ticket_expanded(&mut self, idx: usize, expanded: bool) -> bool {
        let Some(key) = self
            .tickets
            .get(idx)
            .map(|t| t.stable_key().into_owned())
        else {
            return false;
        };
        let was_focused_child = !expanded
            && matches!(
                self.focused_ticket_row(),
                Some(TicketListRow::Session { ticket_idx, .. }) if ticket_idx == idx
            );
        let changed = if expanded {
            self.expanded_tickets.insert(key)
        } else {
            self.expanded_tickets.remove(&key)
        };
        if changed {
            if was_focused_child {
                self.focused_item_idx = self.ticket_nav_index_for_ticket(idx);
            }
            self.clamp_ticket_focus();
        }
        changed
    }

    /// Resolves a navigable Tickets-tab index (`0..active_tab_item_len()`) into its [`TicketListRow`].
    #[must_use]
    pub fn ticket_nav_row_at(&self, nav_idx: usize) -> Option<TicketListRow> {
        let mut cursor = 0usize;
        for (ticket_idx, ticket) in self.tickets.iter().enumerate() {
            if cursor == nav_idx {
                return Some(TicketListRow::Ticket { ticket_idx });
            }
            cursor += 1;
            if self.expanded_tickets.contains(ticket.stable_key().as_ref()) {
                let child_count = ticket.sessions.len();
                if nav_idx < cursor + child_count {
                    return Some(TicketListRow::Session {
                        ticket_idx,
                        session_idx: nav_idx - cursor,
                    });
                }
                cursor += child_count;
            }
        }
        None
    }

    /// Returns the currently keyboard-focused [`TicketListRow`] when on the Tickets tab.
    #[must_use]
    pub fn focused_ticket_row(&self) -> Option<TicketListRow> {
        if self.active_tab != RightPanelTab::Tickets {
            return None;
        }
        self.ticket_nav_row_at(self.focused_item_idx?)
    }

    /// Returns the navigable Tickets-tab index of the parent card for `ticket_idx`.
    #[must_use]
    pub fn ticket_nav_index_for_ticket(&self, target_ticket_idx: usize) -> Option<usize> {
        if target_ticket_idx >= self.tickets.len() {
            return None;
        }
        let mut cursor = 0usize;
        for (ticket_idx, ticket) in self.tickets.iter().enumerate() {
            if ticket_idx == target_ticket_idx {
                return Some(cursor);
            }
            cursor += 1;
            if self.expanded_tickets.contains(ticket.stable_key().as_ref()) {
                cursor += ticket.sessions.len();
            }
        }
        None
    }

    /// Captures the stable identity `(ticket_stable_key, optional_session_id)` of the currently
    /// keyboard-focused Tickets row so background refreshes can restore focus without drift.
    #[must_use]
    pub(crate) fn focused_ticket_identity(&self) -> Option<(String, Option<String>)> {
        match self.focused_ticket_row()? {
            TicketListRow::Ticket { ticket_idx } => {
                let ticket = self.tickets.get(ticket_idx)?;
                Some((ticket.stable_key().into_owned(), None))
            }
            TicketListRow::Session {
                ticket_idx,
                session_idx,
            } => {
                let ticket = self.tickets.get(ticket_idx)?;
                let sid = ticket.sessions.get(session_idx)?.session_id.clone();
                Some((ticket.stable_key().into_owned(), Some(sid)))
            }
            TicketListRow::EmptySessions { .. } => None,
        }
    }

    /// Restores keyboard focus to a previously captured `(ticket_key, optional_session_id)` after
    /// ticket list reprojection, falling back to the parent ticket or clamping cleanly.
    pub(crate) fn restore_focused_ticket_identity(
        &mut self,
        prev: Option<(String, Option<String>)>,
    ) {
        if self.active_tab != RightPanelTab::Tickets {
            return;
        }
        if let Some((ticket_key, maybe_sid)) = prev {
            if let Some(ticket_idx) = self
                .tickets
                .iter()
                .position(|t| t.stable_key().as_ref() == ticket_key.as_str())
            {
                if let Some(parent_nav) = self.ticket_nav_index_for_ticket(ticket_idx) {
                    if let Some(sid) = maybe_sid {
                        if self.expanded_tickets.contains(&ticket_key) {
                            if let Some(sidx) = self.tickets[ticket_idx]
                                .sessions
                                .iter()
                                .position(|s| s.session_id == sid)
                            {
                                self.focused_item_idx = Some(parent_nav + 1 + sidx);
                                return;
                            }
                        }
                    }
                    self.focused_item_idx = Some(parent_nav);
                    return;
                }
            }
        }
        self.clamp_ticket_focus();
    }

    pub(crate) fn clamp_ticket_focus(&mut self) {
        if self.active_tab != RightPanelTab::Tickets {
            return;
        }
        let len = self.active_tab_item_len();
        if len == 0 {
            self.focused_item_idx = None;
        } else if let Some(cur) = self.focused_item_idx {
            if cur >= len {
                self.focused_item_idx = Some(len - 1);
            }
        }
    }

    /// Returns the number of navigable items in the active tab.
    #[must_use]
    pub fn active_tab_item_len(&self) -> usize {
        match self.active_tab {
            RightPanelTab::Tickets => self
                .tickets
                .iter()
                .map(|t| {
                    1 + if self.expanded_tickets.contains(t.stable_key().as_ref()) {
                        t.sessions.len()
                    } else {
                        0
                    }
                })
                .sum(),
            RightPanelTab::Speak => self.dictations.len(),
            RightPanelTab::Files => self.artifacts.len(),
        }
    }

    /// Moves `focused_item_idx` by `delta` within the active tab, initializing to `0` if unset.
    pub fn step_focused_item(&mut self, delta: isize) -> Option<usize> {
        let len = self.active_tab_item_len();
        if len == 0 {
            self.focused_item_idx = None;
            return None;
        }
        let next = match self.focused_item_idx {
            Some(cur) => ((cur as isize + delta).rem_euclid(len as isize)) as usize,
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        self.focused_item_idx = Some(next);
        Some(next)
    }

    /// Cycles the open Ticket Detail Modal index by `delta`.
    pub fn cycle_open_ticket(&mut self, delta: isize) -> Option<usize> {
        let cur = self.open_ticket_idx?;
        if self.tickets.is_empty() {
            return None;
        }
        let len = self.tickets.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        self.open_ticket_idx = Some(next);
        Some(next)
    }

    /// Returns `false`: title-only ticket cards do not render blinking status pips.
    #[must_use]
    pub const fn has_blinking_pip(&self) -> bool {
        false
    }

    pub fn open_ticket(&mut self, idx: usize) {
        if idx < self.tickets.len() {
            self.open_ticket_idx = Some(idx);
        }
    }

    pub fn open_ticket_by_id(&mut self, id_or_slug: &str) -> bool {
        let norm = id_or_slug.trim().trim_start_matches('#');
        if let Some(idx) = self
            .tickets
            .iter()
            .position(|t| t.id.trim_start_matches('#') == norm)
        {
            self.open_ticket_idx = Some(idx);
            return true;
        }
        false
    }

    pub fn close_ticket(&mut self) {
        self.open_ticket_idx = None;
    }

    pub fn select_artifact(&mut self, idx: usize) {
        if idx < self.artifacts.len() {
            if self.preview_artifact_idx == Some(idx) {
                self.preview_artifact_idx = None;
            } else {
                if let Some(art) = self.artifacts.get_mut(idx) {
                    if let Some(remote) = art.remote_ref.clone() {
                        let host = remote.host_id.as_deref().unwrap_or("remote");
                        art.preview = format!("Pulling {} from {host}...", art.title);
                        self.pending_artifact_pull = Some(remote);
                        self.pending_artifact_open = None;
                    } else if let Some(ref path) = art.path {
                        if crate::live_data::is_external_open_artifact(path) {
                            art.preview =
                                format!("Opening {} externally ({})", art.title, art.kind);
                            self.pending_artifact_open = Some(path.clone());
                        } else {
                            art.preview = "Loading preview…".to_owned();
                            self.pending_artifact_open = Some(path.clone());
                        }
                    }
                }
                self.preview_artifact_idx = Some(idx);
            }
        }
    }

    /// Read-only view of the active-session macOS TCC pause card (Tickets and Artifacts tabs).
    #[must_use]
    pub const fn tcc_card(&self) -> Option<&RightPanelTccCard> {
        self.tcc_card.as_ref()
    }

    /// Read-only view of the sibling-session macOS TCC pause card (Tickets tab only when empty).
    #[must_use]
    pub const fn tickets_tcc_card(&self) -> Option<&RightPanelTccCard> {
        self.tickets_tcc_card.as_ref()
    }

    /// Returns `true` when either the active-session or sibling-session TCC pause card is displayed.
    #[must_use]
    pub const fn is_showing_tcc_card(&self) -> bool {
        self.tcc_card.is_some() || self.tickets_tcc_card.is_some()
    }

    /// Applies a [`WorkspacePanelProjection`] produced by `WorkspaceDataEngine::project_panel`
    /// atomically onto the panel slices selected by `scope`:
    /// - [`PanelProjectionScope::Full`]: updates tickets, scope label, active/sibling TCC cards,
    ///   artifacts, inline preview state, and artifact error notice (live workspace mode).
    /// - [`PanelProjectionScope::TicketsOnly`]: updates only tickets, timestamp, and empty notice
    ///   (demo mode ticket updates preserve seeded artifacts, scope label, and TCC cards).
    /// - [`PanelProjectionScope::ArtifactsOnly`]: updates only artifacts, inline preview state,
    ///   and artifact error notice (demo mode artifact updates preserve seeded tickets).
    /// - [`PanelProjectionScope::TccCardsOnly`]: updates only active/sibling TCC cards while
    ///   enforcing `tcc_card.is_some() || !tickets.is_empty() => tickets_tcc_card.is_none()`.
    ///
    /// Preserves ticket keyboard focus, expanded session fold-downs, open modal target, and
    /// matching artifact inline preview text across steady-state refreshes; resets artifact preview
    /// when `projection.reset_artifact_preview` is set. Returns `true` when any visible panel state
    /// changed.
    pub fn apply_workspace_projection(
        &mut self,
        projection: WorkspacePanelProjection,
        scope: PanelProjectionScope,
    ) -> bool {
        let mut changed = false;

        if matches!(
            scope,
            PanelProjectionScope::Full | PanelProjectionScope::TicketsOnly
        ) {
            let prev_focus = self.focused_ticket_identity();
            let prev_open_key = self
                .open_ticket_idx
                .and_then(|i| self.tickets.get(i))
                .map(|t| t.stable_key().into_owned());
            let next_scope_label = if scope == PanelProjectionScope::Full {
                projection.scope_label
            } else {
                self.active_workspace_label.clone()
            };

            if self.tickets != projection.tickets
                || self.tickets_updated_unix_ms != projection.tickets_updated_unix_ms
                || self.tickets_empty_reason != projection.tickets_empty_reason
                || self.active_workspace_label != next_scope_label
            {
                changed = true;
            }

            self.tickets = projection.tickets;
            self.tickets_updated_unix_ms = projection.tickets_updated_unix_ms;
            self.tickets_empty_reason = projection.tickets_empty_reason;
            self.active_workspace_label = next_scope_label;

            if !self.tickets.is_empty() {
                let live_keys: std::collections::HashSet<String> = self
                    .tickets
                    .iter()
                    .map(|t| t.stable_key().into_owned())
                    .collect();
                self.expanded_tickets.retain(|k| live_keys.contains(k));
            } else if self.tickets_empty_reason.as_deref() != Some("Refreshing issues…") {
                self.expanded_tickets.clear();
            }
            self.open_ticket_idx = prev_open_key.and_then(|k| {
                self.tickets
                    .iter()
                    .position(|t| t.stable_key().as_ref() == k.as_str())
            });
            self.restore_focused_ticket_identity(prev_focus);
        }

        if matches!(
            scope,
            PanelProjectionScope::Full | PanelProjectionScope::TccCardsOnly
        ) {
            match projection.active_tcc_card {
                ActiveTccCardUpdate::Replace(next_card) => {
                    if self.tcc_card != next_card {
                        self.tcc_card = next_card;
                        changed = true;
                    }
                }
                ActiveTccCardUpdate::PreserveExisting => {}
            }
            let next_sibling_card = if self.tcc_card.is_some() || !self.tickets.is_empty() {
                None
            } else {
                projection.sibling_tickets_tcc_card
            };
            if self.tickets_tcc_card != next_sibling_card {
                self.tickets_tcc_card = next_sibling_card;
                changed = true;
            }
        }

        if matches!(
            scope,
            PanelProjectionScope::Full | PanelProjectionScope::ArtifactsOnly
        ) {
            let mut next_artifacts = projection.artifacts;
            let next_preview_idx = if projection.reset_artifact_preview {
                None
            } else if let Some(prev) = self
                .preview_artifact_idx
                .and_then(|i| self.artifacts.get(i))
                .and_then(|a| a.path.clone())
            {
                let previous_preview = self
                    .preview_artifact_idx
                    .and_then(|idx| self.artifacts.get(idx))
                    .map(|art| art.preview.clone());
                next_artifacts
                    .iter()
                    .position(|a| a.path.as_ref() == Some(&prev))
                    .inspect(|&new_idx| {
                        if let Some(preview) = previous_preview {
                            next_artifacts[new_idx].preview = preview;
                        }
                        if next_artifacts[new_idx].remote_ref.is_none() {
                            if let Some(ref path) = next_artifacts[new_idx].path {
                                if crate::live_data::is_external_open_artifact(path) {
                                    next_artifacts[new_idx].preview = format!(
                                        "External {} artifact ({})",
                                        next_artifacts[new_idx].kind,
                                        next_artifacts[new_idx].title
                                    );
                                }
                            }
                        }
                    })
            } else {
                None
            };
            if self.artifacts != next_artifacts || self.preview_artifact_idx != next_preview_idx {
                changed = true;
            }
            self.artifacts = next_artifacts;
            self.preview_artifact_idx = next_preview_idx;
            if self.artifact_list_error != projection.artifact_list_error {
                self.artifact_list_error = projection.artifact_list_error;
                changed = true;
            }
        }

        changed
    }

    /// Refreshes the selected artifact preview in place during background refreshes without
    /// re-triggering external open actions.
    pub fn refresh_selected_artifact_preview(&mut self, idx: usize) {
        if let Some(art) = self.artifacts.get_mut(idx) {
            if art.remote_ref.is_none() {
                if let Some(ref path) = art.path {
                    if crate::live_data::is_external_open_artifact(path) {
                        art.preview = format!("External {} artifact ({})", art.kind, art.title);
                    }
                }
            }
            self.preview_artifact_idx = Some(idx);
        }
    }

    /// Drains a pending open or preview intent for the artifact owner.
    pub fn take_pending_artifact_open(&mut self) -> Option<PathBuf> {
        self.pending_artifact_open.take()
    }

    /// Drains any pending remote `ptyd.artifact_pull` request queued by selecting a remote artifact.
    pub fn take_pending_artifact_pull(&mut self) -> Option<owo_ctl::ArtifactRef> {
        self.pending_artifact_pull.take()
    }

    /// Applies a completed `ptyd.artifact_pull` result, updating the entry to its cached local path
    /// and loading an inline preview or queuing an external open for `.html`/`.png`/`.pdf`.
    pub fn apply_pulled_artifact(&mut self, artifact_id: &str, local_path: PathBuf) -> bool {
        let Some((idx, art)) = self.artifacts.iter_mut().enumerate().find(|(_, a)| {
            a.remote_ref
                .as_ref()
                .is_some_and(|r| r.artifact_id == artifact_id)
        }) else {
            return false;
        };
        art.path = Some(local_path.clone());
        art.remote_ref = None;
        if crate::live_data::is_external_open_artifact(&local_path) {
            art.preview = format!("Opening {} externally ({})", art.title, art.kind);
            self.pending_artifact_open = Some(local_path);
        } else {
            art.preview = "Loading preview…".to_owned();
            self.pending_artifact_open = Some(local_path);
        }
        self.preview_artifact_idx = Some(idx);
        true
    }

    /// Records a remote `ptyd.artifact_pull` error cleanly on the matching artifact preview.
    pub fn apply_artifact_pull_error(&mut self, artifact_id: &str, reason: &str) -> bool {
        let Some((idx, art)) = self.artifacts.iter_mut().enumerate().find(|(_, a)| {
            a.remote_ref
                .as_ref()
                .is_some_and(|r| r.artifact_id == artifact_id)
        }) else {
            return false;
        };
        art.preview = format!("Remote pull failed: {reason}");
        self.preview_artifact_idx = Some(idx);
        true
    }

    pub fn clear_artifact_preview(&mut self) {
        self.preview_artifact_idx = None;
    }

    /// Appends the full Variant `#16` `316px` Right Panel scene (`.v16-frame`, `PxIcon` tabs,
    /// `0xProto` text, biome status pips, Speak Floating Pill + 4 transcripts, Files + preview,
    /// or tab-less Contextual Agent mode) to `scene` and `hit_rects`.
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
        static EMPTY: std::sync::OnceLock<BuddyCatalog> = std::sync::OnceLock::new();
        self.append_right_panel_scene_with_catalog(
            x,
            y,
            width,
            height,
            theme,
            EMPTY.get_or_init(BuddyCatalog::new_empty),
            scene,
            hit_rects,
        );
    }

    /// Appends the Variant `#16` Right Panel scene using an explicit [`BuddyCatalog`].
    #[allow(clippy::too_many_arguments)]
    pub fn append_right_panel_scene_with_catalog(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        theme: &ResolvedTheme,
        buddy_catalog: &BuddyCatalog,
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
        let is_pixel = theme.is_pixel();
        let panel_border = if self.is_focused { t.accent } else { t.border };
        let panel_quad = SceneQuad::v16_frame_for_theme(
            "right_panel",
            Rect::new(x, y, width, height),
            t.panel,
            panel_border,
            theme,
        )
        .with_z_layer(Z_PANEL);
        hit_rects.push(panel_quad.to_layout_rect());
        scene.push_quad(panel_quad);
        if is_pixel {
            biome_art::append_biome_frame_texture(
                scene,
                theme.biome_art(),
                Rect::new(x, y, width, height),
                Z_PANEL,
            );
        }

        if let Some(agent) = &self.ctx_agent {
            if let Some(bounds) = ctx_agent_inner_bounds(Rect::new(x, y, width, height)) {
                let mut sink = SceneSink {
                    theme,
                    scene,
                    hit_rects,
                };
                self.append_contextual_agent(agent, bounds, buddy_catalog, &mut sink);
            }
            return;
        }

        // Top 3 mixed-case tab buttons with real 10x10 PxIcons: Tickets / Speak / Artifacts
        let tab_gap = 4.0;
        let tab_w = ((inner_w - tab_gap * 2.0) / 3.0).max(16.0);
        let tab_h = 26.0;
        let tab_y = y + pad;
        let inactive_bg = if is_light_theme(theme) {
            ColorRgba::rgb(0xd8, 0xdd, 0xe7)
        } else {
            card_bg(theme)
        };
        let tabs = [
            (
                RightPanelTab::Tickets,
                "right_tab_tickets",
                RightPanelTab::Tickets.label(),
                PxIcon::Ticket,
            ),
            (
                RightPanelTab::Speak,
                "right_tab_speak",
                RightPanelTab::Speak.label(),
                PxIcon::Mic,
            ),
            (
                RightPanelTab::Files,
                "right_tab_files",
                RightPanelTab::Files.label(),
                PxIcon::Files,
            ),
        ];
        for (idx, (tab, rect_id, label, icon)) in tabs.iter().enumerate() {
            let tx = x + pad + (idx as f64) * (tab_w + tab_gap);
            let is_active = self.active_tab == *tab;
            let is_hovered = self.hovered_id.as_deref() == Some(*rect_id);
            let fg = if is_active { t.accent } else { t.muted };
            let border = if is_active || is_hovered {
                t.accent
            } else {
                t.border
            };
            let bg = if is_active { t.panel_2 } else { inactive_bg };
            let tab_quad = SceneQuad::new(*rect_id, "right_panel_tab", tx, tab_y, tab_w, tab_h, bg)
                .with_border(border, 2.0)
                .with_z_layer(Z_PANEL);
            hit_rects.push(tab_quad.to_layout_rect());
            scene.push_quad(tab_quad);

            let icon_sz = 10.0;
            let text_w_est = (label.len() as f64) * 5.8;
            let content_w = (icon_sz + 4.0 + text_w_est).min((tab_w - 6.0).max(10.0));
            let content_x = (tx + (tab_w - content_w) * 0.5).max(tx + 3.0);
            push_px_icon_themed(
                scene,
                theme.chrome_style,
                &format!("{rect_id}_icon"),
                *icon,
                Rect::new(content_x, tab_y + (tab_h - icon_sz) * 0.5, icon_sz, icon_sz),
                Some(fg),
                Z_PANEL,
            );
            scene.push_text(SceneText {
                id: format!("{rect_id}_label"),
                x: content_x + icon_sz + 4.0,
                y: tab_y + 2.0,
                width: (tx + tab_w - (content_x + icon_sz + 6.0)).max(8.0),
                height: tab_h - 4.0,
                text: (*label).to_owned(),
                font_size: 9.5,
                bold: true,
                color: fg,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });
        }

        let body_top = tab_y + tab_h + 8.0;
        let max_y = y + height - pad;
        let mut sink = SceneSink {
            theme,
            scene,
            hit_rects,
        };
        match self.active_tab {
            RightPanelTab::Tickets => {
                let next_y = append_section_header(
                    &mut sink,
                    "right_section",
                    x + pad,
                    body_top,
                    inner_w,
                    "ACTIVE TICKETS",
                    &format!("{} ITEMS", self.tickets.len()),
                );
                self.append_tickets_tab(x + pad, next_y, inner_w, max_y, &mut sink);
            }
            RightPanelTab::Speak => {
                self.append_speak_tab(x + pad, body_top, inner_w, max_y, &mut sink);
            }
            RightPanelTab::Files => {
                let next_y = append_section_header(
                    &mut sink,
                    "right_section",
                    x + pad,
                    body_top,
                    inner_w,
                    "ARTIFACTS",
                    &format!("{} ITEMS", self.artifacts.len()),
                );
                self.append_files_tab(x + pad, next_y, inner_w, max_y, &mut sink);
            }
        }
    }

    /// Appends the centered `520px` Ticket Detail Modal (`24-modal-ticket-detail.png`) at
    /// `Z_MODAL_SCRIM` / `Z_MODAL` with Fun-mode `biome_art::append_modal_ornaments` at
    /// `Z_MODAL_ORNAMENT` whenever [`Self::open_ticket_idx`] references a valid ticket.
    pub fn append_ticket_detail_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let Some(ticket) = self.open_ticket_idx.and_then(|i| self.tickets.get(i)) else {
            return;
        };
        if !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w < 120.0
            || viewport_h < 120.0
        {
            return;
        }
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let modal_w = (viewport_w * 0.92).min(520.0).min(viewport_w);
        if modal_w < 120.0 {
            return;
        }

        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let max_modal_h = (viewport_h - my - 16.0).max(120.0);
        let has_updated_footer = self.tickets_updated_unix_ms.is_some();
        let updated_row_h = if has_updated_footer { 16.0 } else { 0.0 };
        let chrome_h = 134.0 + updated_row_h;
        let body_max_chars = ((modal_w - 32.0) / 7.0).floor().max(18.0) as usize;
        let max_body_lines = (((max_modal_h - chrome_h).max(18.0)) / 18.0)
            .floor()
            .clamp(1.0, 32.0) as usize;
        let body_lines = wrap_multiline_text(&ticket.body, body_max_chars, max_body_lines);
        let body_text_h = (body_lines.len().max(1) as f64) * 18.0;
        let desired_h = (chrome_h + body_text_h).max(176.0);
        let modal_h = desired_h.min(max_modal_h);
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        let scrim_quad = SceneQuad::new(
            "ticket_modal_scrim",
            "scrim",
            0.0,
            0.0,
            viewport_w,
            viewport_h,
            modal_scrim_color(theme),
        )
        .with_z_layer(Z_MODAL_SCRIM);
        hit_rects.push(scrim_quad.to_layout_rect());
        scene.push_quad(scrim_quad);

        let modal_border = if is_pixel { t.accent } else { t.border };
        let modal_quad = SceneQuad::v16_modal_frame_for_theme(
            "ticket_detail_modal",
            modal_rect,
            t.panel,
            modal_border,
            theme,
        );
        hit_rects.push(modal_quad.to_layout_rect());
        scene.push_quad(modal_quad);

        // Header bar: 12x12 PxIcon::Ticket + uppercase "#ID TITLE" + 26x26 PxIcon::Close
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "ticket_modal_header",
                "decoration",
                mx + 2.0,
                my + 2.0,
                (modal_w - 4.0).max(12.0),
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "ticket_modal_header_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                (modal_w - 4.0).max(12.0),
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "ticket_modal_title_icon",
            PxIcon::Ticket,
            Rect::new(mx + 14.0, my + 14.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        let hdr_title = format!("{} {}", ticket.id, ticket.title).to_ascii_uppercase();
        scene.push_text(SceneText {
            id: "ticket_modal_title".into(),
            x: mx + 32.0,
            y: my + 10.0,
            width: (modal_w - 76.0).max(32.0),
            height: 20.0,
            text: hdr_title,
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close_quad = SceneQuad::new(
            "ticket_modal_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close_quad.to_layout_rect());
        scene.push_quad(close_quad);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "ticket_modal_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.text),
            Z_MODAL,
        );

        // Body: repo pill + status badge pill + labels + body text + optional URL + Open on GitHub CTA
        let bx = mx + 14.0;
        let mut cy = my + hdr_h + 14.0;
        let repo_label = if ticket.repo.is_empty() {
            "local"
        } else {
            &ticket.repo
        };
        let repo_w = (repo_label.len() as f64 * 6.0 + 14.0)
            .clamp(60.0, 220.0)
            .min((modal_w - 110.0).max(60.0));
        let status_raw = ticket.status.trim();
        let status_w = (status_raw.len() as f64 * 6.0 + 14.0).clamp(36.0, 108.0);
        let mut modal_sink = SceneSink {
            theme,
            scene,
            hit_rects,
        };
        push_pill_at_z(
            &mut modal_sink,
            ["ticket_modal_repo_pill", "ticket_modal_repo_txt"],
            [bx, cy, repo_w, 19.0],
            repo_label,
            [t.muted, t.border],
            Z_MODAL,
        );
        push_pill_at_z(
            &mut modal_sink,
            ["ticket_modal_status_pill", "ticket_modal_status_txt"],
            [bx + repo_w + 6.0, cy, status_w, 19.0],
            status_raw,
            [t.muted, t.border],
            Z_MODAL,
        );
        let mut lx = bx + repo_w + 6.0 + status_w + 6.0;
        let right_lim = mx + modal_w - 14.0;
        for (li, lbl) in ticket.labels.iter().take(3).enumerate() {
            let lw = (lbl.len() as f64 * 5.6 + 12.0).clamp(28.0, 110.0);
            if lx + lw > right_lim {
                break;
            }
            let pid = format!("ticket_modal_label_pill_{li}");
            let tid = format!("ticket_modal_label_txt_{li}");
            push_pill_at_z(
                &mut modal_sink,
                [pid.as_str(), tid.as_str()],
                [lx, cy, lw, 19.0],
                lbl,
                [t.accent, t.border],
                Z_MODAL,
            );
            lx += lw + 5.0;
        }
        cy += 30.0;

        let cta_h = 28.0;
        let cta_y = (my + modal_h - 14.0 - cta_h).max(my + hdr_h + 10.0);
        let body_bottom_lim = cta_y - updated_row_h - 6.0;
        for (li, line) in body_lines.into_iter().enumerate() {
            if cy + 16.0 > body_bottom_lim {
                break;
            }
            scene.push_text(SceneText {
                id: format!("ticket_modal_body_{li}"),
                x: bx,
                y: cy,
                width: (modal_w - 28.0).max(40.0),
                height: 18.0,
                text: line,
                font_size: 11.5,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            cy += 18.0;
        }

        if has_updated_footer && cta_y - 16.0 >= my + hdr_h + 10.0 {
            scene.push_text(SceneText {
                id: "ticket_modal_updated_txt".into(),
                x: bx,
                y: cta_y - 16.0,
                width: (modal_w - 28.0).max(40.0),
                height: 14.0,
                text: self.tickets_updated_label(),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }

        let avail_footer_w = (modal_w - 28.0).max(80.0);
        let (cta_w, copy_layout) = if ticket.url.is_some() {
            if avail_footer_w >= 266.0 {
                let gw = 136.0;
                let cw = 122.0;
                let gx = mx + modal_w - 14.0 - gw;
                (gw, Some((gx - 8.0 - cw, cw)))
            } else {
                let gap = 6.0;
                let cw = ((avail_footer_w - gap) * 0.48).floor().max(40.0);
                let gw = (avail_footer_w - gap - cw).max(40.0);
                let gx = mx + modal_w - 14.0 - gw;
                (gw, Some((gx - gap - cw, cw)))
            }
        } else {
            (136.0_f64.min(avail_footer_w), None)
        };
        let cta_x = mx + modal_w - 14.0 - cta_w;

        if let (Some(ref url), Some((copy_x, copy_w))) = (&ticket.url, copy_layout) {
            let url_w = (copy_x - bx - 10.0).max(0.0);
            if url_w >= 48.0 {
                scene.push_text(SceneText {
                    id: "ticket_modal_url".into(),
                    x: bx,
                    y: cta_y + 6.0,
                    width: url_w,
                    height: 16.0,
                    text: truncate_single_line(url, (url_w / 5.8).floor().max(12.0) as usize),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
            }
            let copy_quad = SceneQuad::new(
                "ticket_modal_copy_url",
                "modal_action",
                copy_x,
                cta_y,
                copy_w,
                cta_h,
                pill_bg(theme),
            )
            .with_border(t.border, 2.0)
            .with_z_layer(Z_MODAL);
            hit_rects.push(copy_quad.to_layout_rect());
            scene.push_quad(copy_quad);
            push_px_icon_themed(
                scene,
                theme.chrome_style,
                "ticket_modal_copy_url_icon",
                PxIcon::Files,
                Rect::new(copy_x + 9.0, cta_y + 8.5, 11.0, 11.0),
                Some(t.text),
                Z_MODAL,
            );
            scene.push_text(SceneText {
                id: "ticket_modal_copy_url_txt".into(),
                x: copy_x + 23.0,
                y: cta_y + 4.0,
                width: (copy_w - 28.0).max(16.0),
                height: 20.0,
                text: "Copy Issue URL".into(),
                font_size: 10.0,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }
        let cta_fg = contrast_on_accent(theme);
        let cta_quad = SceneQuad::new(
            "ticket_modal_open_github",
            "modal_action",
            cta_x,
            cta_y,
            cta_w,
            cta_h,
            t.accent,
        )
        .with_border(t.accent, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(cta_quad.to_layout_rect());
        scene.push_quad(cta_quad);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "ticket_modal_open_github_icon",
            PxIcon::Insert,
            Rect::new(cta_x + 10.0, cta_y + 8.5, 11.0, 11.0),
            Some(cta_fg),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "ticket_modal_open_github_txt".into(),
            x: cta_x + 24.0,
            y: cta_y + 4.0,
            width: (cta_w - 30.0).max(20.0),
            height: 20.0,
            text: "Open on GitHub".into(),
            font_size: 10.5,
            bold: true,
            color: cta_fg,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        if is_pixel {
            biome_art::append_modal_ornaments(
                scene,
                theme.biome_art(),
                modal_rect,
                scene.frame_time_ms,
                self.reduce_motion,
            );
        }
    }

    /// Renders either a structured 3-part (`What` / `Cause` / `Fix`) TCC pause card with inline
    /// recovery CTAs (`tcc_card.is_some()`) or a wrapped empty/error message card strictly
    /// inside `bounds` without horizontal overflow, footer overlap, or short-height panics.
    fn append_empty_or_error_card(
        &self,
        card_prefix: &str,
        fallback_msg: &str,
        tcc_card: Option<&RightPanelTccCard>,
        bounds: Rect,
        sink: &mut SceneSink<'_>,
    ) {
        let rx = bounds.x;
        let list_top = bounds.y;
        let inner_w = bounds.width;
        let avail_h = bounds.height;
        if !rx.is_finite()
            || !list_top.is_finite()
            || !avail_h.is_finite()
            || !inner_w.is_finite()
            || avail_h < 44.0
            || inner_w < 40.0
        {
            return;
        }
        let theme = sink.theme;
        let t = &theme.tokens;
        let pad_x = 10.0;
        let pad_y = 10.0;
        let text_w = (inner_w - pad_x * 2.0).max(24.0);
        // Conservative character width for bundled 0xProto monospace so wrapped lines never clip.
        let body_max_chars = (text_w / 6.3).floor().max(12.0) as usize;
        let title_max_chars = (text_w / 6.7).floor().max(12.0) as usize;

        if let Some(card) = tcc_card {
            let label = card.folder.display_name().unwrap_or("Protected folder");
            let is_err = matches!(
                card.reason,
                TccGateBlockReason::DrUnstable
                    | TccGateBlockReason::PermissionDenied
                    | TccGateBlockReason::PermissionRestricted
            );
            let accent_col = if is_err { t.err } else { t.warn };
            let (headline, cause_text, fix_text) = match card.reason {
                TccGateBlockReason::DrUnaudited => (
                    format!("{label} access paused"),
                    "Cause: Code signature has not been verified yet.".to_owned(),
                    "Fix: Click Audit & Unlock (or press ⌘R) to verify signing and unlock."
                        .to_owned(),
                ),
                TccGateBlockReason::DrUnstable => {
                    let cause = if card.unstable_bundles.is_empty() {
                        "Cause: Unstable or ad-hoc code signature detected.".to_owned()
                    } else {
                        format!(
                            "Cause: Unstable/ad-hoc signature on {}.",
                            card.unstable_bundles.join(", ")
                        )
                    };
                    (
                        format!("{label} blocked · unstable signature"),
                        cause,
                        "Fix: Re-sign with your Apple Team ID, then click Re-Audit DR or open ⌘M Health."
                            .to_owned(),
                    )
                }
                TccGateBlockReason::PermissionUnapproved => (
                    format!("{label} access paused"),
                    format!("Cause: {label} Folder access requires an explicit unlock."),
                    "Fix: Click Unlock & Retry (or press ⌘R) to check access and load data."
                        .to_owned(),
                ),
                TccGateBlockReason::EpermLatched => (
                    format!("{label} access denied by macOS"),
                    "Cause: macOS returned EPERM; background scans paused to prevent prompt storms."
                        .to_owned(),
                    format!("Fix: Open ⌘M Health to unlock {label} Access in System Settings."),
                ),
                TccGateBlockReason::PermissionDenied => (
                    format!("{label} permission denied"),
                    format!("Cause: {label} Folder access is disabled in macOS Privacy settings."),
                    format!("Fix: Open ⌘M Health to open System Settings and grant {label} Access."),
                ),
                TccGateBlockReason::PermissionNotDetermined => (
                    format!("{label} permission required"),
                    format!("Cause: macOS has not yet granted {label} Folder access."),
                    format!("Fix: Open ⌘M Health to approve {label} Access."),
                ),
                TccGateBlockReason::PermissionRestricted => (
                    format!("{label} access restricted"),
                    format!("Cause: macOS policy restricts {label} Folder access on this device."),
                    "Fix: Open ⌘M Health to review host permission details.".to_owned(),
                ),
            };

            let title_lines = wrap_multiline_text(&headline, title_max_chars, 3);
            let cause_lines = wrap_multiline_text(&cause_text, body_max_chars, 5);
            let fix_lines = wrap_multiline_text(&fix_text, body_max_chars, 5);

            let buttons: Vec<(String, &'static str, bool)> = match card.reason {
                TccGateBlockReason::DrUnaudited => vec![
                    (format!("{card_prefix}_cta"), "Audit & Unlock", true),
                    (format!("{card_prefix}_health"), "Open ⌘M Health", false),
                ],
                TccGateBlockReason::PermissionUnapproved => vec![
                    (format!("{card_prefix}_cta"), "Unlock & Retry", true),
                    (format!("{card_prefix}_health"), "Open ⌘M Health", false),
                ],
                TccGateBlockReason::DrUnstable => vec![
                    (format!("{card_prefix}_audit"), "Re-Audit DR", true),
                    (format!("{card_prefix}_health"), "Open ⌘M Health", false),
                ],
                TccGateBlockReason::EpermLatched
                | TccGateBlockReason::PermissionDenied
                | TccGateBlockReason::PermissionNotDetermined
                | TccGateBlockReason::PermissionRestricted => {
                    vec![(format!("{card_prefix}_health"), "Open ⌘M Health", true)]
                }
            };

            let title_lh = 15.0;
            let body_lh = 14.0;
            let btn_h = 24.0;
            let btn_gap = 6.0;
            let btns_h = if buttons.is_empty() {
                0.0
            } else {
                8.0 + (buttons.len() as f64) * btn_h + ((buttons.len() - 1) as f64) * btn_gap
            };
            let text_h = (title_lines.len().max(1) as f64) * title_lh
                + 4.0
                + (cause_lines.len() as f64) * body_lh
                + 4.0
                + (fix_lines.len() as f64) * body_lh;
            let card_h = (pad_y * 2.0 + text_h + btns_h).clamp(44.0, avail_h);

            sink.scene.push_quad(
                SceneQuad::new(
                    card_prefix,
                    "decoration",
                    rx,
                    list_top,
                    inner_w,
                    card_h,
                    card_bg(theme),
                )
                .with_border(accent_col, 1.5)
                .with_z_layer(Z_PANEL),
            );

            let card_bottom = list_top + card_h - pad_y;
            let btns_top = (card_bottom - (btns_h - 8.0).max(0.0)).max(list_top + pad_y);
            let text_limit_y = if buttons.is_empty() {
                card_bottom
            } else {
                (btns_top - 6.0).max(list_top + pad_y)
            };

            let mut cy = list_top + pad_y;
            let mut line_seq = 0usize;
            for line in title_lines {
                if cy + title_lh > text_limit_y && line_seq > 0 {
                    break;
                }
                let id = if line_seq == 0 {
                    format!("{card_prefix}_txt")
                } else {
                    format!("{card_prefix}_line_{line_seq}")
                };
                sink.scene.push_text(SceneText {
                    id,
                    x: rx + pad_x,
                    y: cy,
                    width: text_w,
                    height: title_lh,
                    text: line,
                    font_size: 10.0,
                    bold: true,
                    color: accent_col,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
                cy += title_lh;
                line_seq += 1;
            }
            cy += 4.0;
            for line in cause_lines {
                if cy + body_lh > text_limit_y {
                    break;
                }
                sink.scene.push_text(SceneText {
                    id: format!("{card_prefix}_line_{line_seq}"),
                    x: rx + pad_x,
                    y: cy,
                    width: text_w,
                    height: body_lh,
                    text: line,
                    font_size: 9.5,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
                cy += body_lh;
                line_seq += 1;
            }
            cy += 4.0;
            for line in fix_lines {
                if cy + body_lh > text_limit_y {
                    break;
                }
                sink.scene.push_text(SceneText {
                    id: format!("{card_prefix}_line_{line_seq}"),
                    x: rx + pad_x,
                    y: cy,
                    width: text_w,
                    height: body_lh,
                    text: line,
                    font_size: 9.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
                cy += body_lh;
                line_seq += 1;
            }

            let mut by = btns_top.max(cy + 6.0);
            for (btn_id, btn_label, primary) in buttons {
                if by + btn_h > list_top + card_h - 4.0 {
                    break;
                }
                let is_hov = self.hovered_id.as_deref() == Some(btn_id.as_str());
                let (bg, border, fg) = if primary {
                    let bg_col = if is_hov { t.accent } else { accent_col };
                    (bg_col, bg_col, contrast_on_accent(theme))
                } else if is_hov {
                    (t.panel_2, t.accent, t.text)
                } else {
                    (t.panel_2, t.border, t.text)
                };
                let btn_quad = SceneQuad::new(
                    &btn_id,
                    "panel_button",
                    rx + pad_x,
                    by,
                    text_w,
                    btn_h,
                    bg,
                )
                .with_border(border, 1.0)
                .with_z_layer(Z_PANEL);
                sink.hit_rects.push(btn_quad.to_layout_rect());
                sink.scene.push_quad(btn_quad);
                sink.scene.push_text(SceneText {
                    id: format!("{btn_id}_txt"),
                    x: rx + pad_x + 8.0,
                    y: by + 4.0,
                    width: (text_w - 16.0).max(16.0),
                    height: 16.0,
                    text: btn_label.to_owned(),
                    font_size: 9.5,
                    bold: true,
                    color: fg,
                    align: TextAlign::Center,
                    z_layer: Z_PANEL,
                });
                by += btn_h + btn_gap;
            }
            return;
        }

        let max_lines = (((avail_h - pad_y * 2.0) / 15.0).floor() as usize).clamp(1, 10);
        let wrapped = wrap_multiline_text(fallback_msg, body_max_chars, max_lines);
        let lines = if wrapped.is_empty() {
            vec![fallback_msg.to_owned()]
        } else {
            wrapped
        };
        let is_single = lines.len() == 1 && lines[0].chars().count() <= body_max_chars;
        let line_h = 15.0;
        let card_h = if is_single {
            44.0_f64.min(avail_h)
        } else {
            (pad_y * 2.0 + (lines.len() as f64) * line_h)
                .clamp(44.0, avail_h)
        };
        sink.scene.push_quad(
            SceneQuad::new(
                card_prefix,
                "decoration",
                rx,
                list_top,
                inner_w,
                card_h,
                card_bg(theme),
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_PANEL),
        );
        let start_y = if is_single {
            list_top + ((card_h - 18.0) * 0.5).max(4.0)
        } else {
            list_top + pad_y
        };
        for (li, line) in lines.into_iter().enumerate() {
            let y = start_y + (li as f64) * line_h;
            if y + line_h > list_top + card_h - 2.0 && li > 0 {
                break;
            }
            sink.scene.push_text(SceneText {
                id: if li == 0 {
                    format!("{card_prefix}_txt")
                } else {
                    format!("{card_prefix}_line_{li}")
                },
                x: rx + pad_x,
                y,
                width: text_w,
                height: if is_single { 18.0 } else { line_h },
                text: line,
                font_size: 10.0,
                bold: false,
                color: t.muted,
                align: if is_single {
                    TextAlign::Center
                } else {
                    TextAlign::Left
                },
                z_layer: Z_PANEL,
            });
        }
    }

    fn append_tickets_tab(
        &self,
        rx: f64,
        list_top: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        if self.tickets.is_empty() {
            let msg = self
                .tickets_empty_reason
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("No open issues");
            let card_max_y = if max_y - list_top >= RIGHT_PANEL_TICKETS_FOOTER_H + 12.0 {
                max_y - RIGHT_PANEL_TICKETS_FOOTER_H - 4.0
            } else {
                max_y
            };
            self.append_empty_or_error_card(
                "right_tickets_empty",
                msg,
                self.tcc_card.as_ref().or(self.tickets_tcc_card.as_ref()),
                Rect::new(rx, list_top, inner_w, (card_max_y - list_top).max(0.0)),
                sink,
            );
            self.append_tickets_updated_footer(rx, list_top, inner_w, max_y, sink);
            return;
        }

        let scroll =
            self.compute_tab_scroll_layout(RightPanelTab::Tickets, list_top, inner_w, max_y);
        let content_w = scroll.content_w;
        let rows = self.ticket_virtual_rows();
        let mut virtual_y = 0.0;
        let mut nav_idx = 0usize;

        for (pos, row) in rows.iter().enumerate() {
            let next_row = rows.get(pos + 1);
            let (row_h, gap, ticket_layout) = match *row {
                TicketListRow::Ticket { ticket_idx } => {
                    let Some(ticket) = self.tickets.get(ticket_idx) else {
                        continue;
                    };
                    let layout = Self::ticket_card_title_layout(ticket, content_w);
                    let gap = match next_row {
                        Some(
                            TicketListRow::Session {
                                ticket_idx: next_t, ..
                            }
                            | TicketListRow::EmptySessions { ticket_idx: next_t },
                        ) if *next_t == ticket_idx => 3.0,
                        _ => 6.0,
                    };
                    (layout.card_h, gap, Some(layout))
                }
                TicketListRow::Session { ticket_idx, .. } => {
                    let gap = match next_row {
                        Some(TicketListRow::Session {
                            ticket_idx: next_t, ..
                        }) if *next_t == ticket_idx => 3.0,
                        _ => 6.0,
                    };
                    (26.0, gap, None)
                }
                TicketListRow::EmptySessions { .. } => (24.0, 6.0, None),
            };
            let is_nav = !matches!(row, TicketListRow::EmptySessions { .. });
            let current_nav = nav_idx;
            if is_nav {
                nav_idx += 1;
            }
            let draw_y = scroll.list_top + virtual_y - scroll.effective_scroll;
            virtual_y += row_h + gap;
            let Some(row_y) = clamped_visible_y(draw_y, row_h, scroll.list_top, scroll.list_bottom)
            else {
                continue;
            };

            match *row {
                TicketListRow::Ticket { ticket_idx } => {
                    let (Some(ticket), Some(layout)) = (self.tickets.get(ticket_idx), ticket_layout)
                    else {
                        continue;
                    };
                    let expanded = self.expanded_tickets.contains(ticket.stable_key().as_ref());
                    let fold_id = format!("right_ticket_fold_{ticket_idx}");
                    let detail_id = format!("right_ticket_detail_{ticket_idx}");
                    let is_kb = self.focused_item_idx == Some(current_nav);
                    let is_hov = self.hovered_id.as_deref() == Some(fold_id.as_str());
                    let bg = if is_hov || is_kb {
                        t.panel_2
                    } else {
                        card_bg(theme)
                    };
                    let border = if is_kb || is_hov || expanded {
                        t.accent
                    } else {
                        t.border
                    };

                    if is_kb {
                        sink.scene.push_quad(
                            SceneQuad::new(
                                format!("{fold_id}_kb_glow"),
                                "glow",
                                rx - 2.0,
                                row_y - 2.0,
                                content_w + 4.0,
                                row_h + 4.0,
                                t.glow,
                            )
                            .with_z_layer(Z_PANEL),
                        );
                    }

                    let card =
                        SceneQuad::new(&fold_id, "panel_item", rx, row_y, content_w, row_h, bg)
                            .with_border(border, 2.0)
                            .with_z_layer(Z_PANEL);
                    sink.hit_rects.push(card.to_layout_rect());
                    sink.scene.push_quad(card);

                    let chev_icon = if expanded {
                        PxIcon::ChevronDown
                    } else {
                        PxIcon::ChevronRight
                    };
                    let chev_tint = if expanded || is_kb || is_hov {
                        t.accent
                    } else {
                        t.muted
                    };
                    push_px_icon_themed(
                        sink.scene,
                        theme.chrome_style,
                        &format!("{fold_id}_chevron"),
                        chev_icon,
                        Rect::new(rx + 8.0, row_y + (row_h - 10.0) * 0.5, 10.0, 10.0),
                        Some(chev_tint),
                        Z_PANEL,
                    );

                    let text_start_y = row_y + 10.0;
                    for (li, line) in layout.lines.into_iter().enumerate() {
                        sink.scene.push_text(SceneText {
                            id: format!("{fold_id}_title_{li}"),
                            x: rx + 22.0,
                            y: text_start_y + (li as f64) * 16.0,
                            width: layout.title_w,
                            height: 16.0,
                            text: line,
                            font_size: 11.0,
                            bold: true,
                            color: t.text,
                            align: TextAlign::Left,
                            z_layer: Z_PANEL,
                        });
                    }

                    if layout.show_detail {
                        let detail_sz = 20.0;
                        let detail_x = rx + content_w - detail_sz - 6.0;
                        let detail_y = row_y + (row_h - detail_sz) * 0.5;
                        if layout.show_count {
                            let count_str = ticket.sessions.len().to_string();
                            let count_w = ((count_str.len() as f64) * 5.8 + 6.0).clamp(14.0, 28.0);
                            sink.scene.push_text(SceneText {
                                id: format!("{fold_id}_count"),
                                x: (detail_x - count_w - 4.0).max(rx + 22.0),
                                y: row_y + (row_h - 14.0) * 0.5,
                                width: count_w,
                                height: 14.0,
                                text: count_str,
                                font_size: 9.0,
                                bold: false,
                                color: t.muted,
                                align: TextAlign::Right,
                                z_layer: Z_PANEL,
                            });
                        }

                        let detail_hov = self.hovered_id.as_deref() == Some(detail_id.as_str());
                        let detail_quad = SceneQuad::new(
                            &detail_id,
                            "panel_button",
                            detail_x,
                            detail_y,
                            detail_sz,
                            detail_sz,
                            if detail_hov { t.panel_2 } else { pill_bg(theme) },
                        )
                        .with_border(if detail_hov { t.accent } else { t.border }, 1.0)
                        .with_z_layer(Z_PANEL);
                        sink.hit_rects.push(detail_quad.to_layout_rect());
                        sink.scene.push_quad(detail_quad);
                        sink.scene.push_text(SceneText {
                            id: format!("{detail_id}_glyph"),
                            x: detail_x,
                            y: detail_y + 2.0,
                            width: detail_sz,
                            height: detail_sz - 4.0,
                            text: "↗".into(),
                            font_size: 10.0,
                            bold: true,
                            color: if detail_hov { t.accent } else { t.muted },
                            align: TextAlign::Center,
                            z_layer: Z_PANEL,
                        });
                    }
                }
                TicketListRow::Session {
                    ticket_idx,
                    session_idx,
                } => {
                    let Some(sess) = self
                        .tickets
                        .get(ticket_idx)
                        .and_then(|tk| tk.sessions.get(session_idx))
                    else {
                        continue;
                    };
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("right_ticket_guide_{ticket_idx}_{session_idx}"),
                            "decoration",
                            rx + 5.0,
                            row_y,
                            1.0,
                            row_h,
                            t.border,
                        )
                        .with_z_layer(Z_PANEL),
                    );
                    let row_x = rx + 12.0;
                    let row_w = (content_w - 12.0).max(24.0);
                    let sess_rect_id =
                        format!("right_ticket_session_{ticket_idx}_{}", sess.session_id);
                    let is_kb = self.focused_item_idx == Some(current_nav);
                    let is_hov = self.hovered_id.as_deref() == Some(sess_rect_id.as_str());
                    let highlight = sess.is_active || is_kb || is_hov;
                    let border = if highlight { t.accent } else { t.border };
                    let bg = if highlight { t.panel_2 } else { card_bg(theme) };

                    if is_kb {
                        sink.scene.push_quad(
                            SceneQuad::new(
                                format!("right_ticket_session_glow_{ticket_idx}_{session_idx}"),
                                "glow",
                                row_x - 2.0,
                                row_y - 2.0,
                                row_w + 4.0,
                                row_h + 4.0,
                                t.glow,
                            )
                            .with_z_layer(Z_PANEL),
                        );
                    }

                    let sess_quad = SceneQuad::new(
                        &sess_rect_id,
                        "panel_item",
                        row_x,
                        row_y,
                        row_w,
                        row_h,
                        bg,
                    )
                    .with_border(border, if highlight { 1.5 } else { 1.0 })
                    .with_z_layer(Z_PANEL);
                    sink.hit_rects.push(sess_quad.to_layout_rect());
                    sink.scene.push_quad(sess_quad);

                    let pip_sz = if is_pixel { 8.0 } else { 7.0 };
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("right_ticket_session_status_{ticket_idx}_{session_idx}"),
                            "decoration",
                            row_x + 8.0,
                            row_y + (row_h - pip_sz) * 0.5,
                            pip_sz,
                            pip_sz,
                            sess.status.pip_color(theme),
                        )
                        .with_z_layer(Z_PANEL),
                    );

                    let mono_w = 28.0;
                    let mono_x = (row_x + row_w - mono_w - 6.0).max(row_x + 22.0);
                    sink.scene.push_text(SceneText {
                        id: format!("right_ticket_session_mono_{ticket_idx}_{session_idx}"),
                        x: mono_x,
                        y: row_y + 5.0,
                        width: mono_w,
                        height: 15.0,
                        text: truncate_single_line(&sess.monogram, 4),
                        font_size: 9.0,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Right,
                        z_layer: Z_PANEL,
                    });

                    let title_x = row_x + 8.0 + pip_sz + 7.0;
                    let title_w = (mono_x - title_x - 6.0).max(16.0);
                    let max_chars = ((title_w / 6.2).floor() as usize).max(4);
                    sink.scene.push_text(SceneText {
                        id: format!("right_ticket_session_title_{ticket_idx}_{session_idx}"),
                        x: title_x,
                        y: row_y + 5.0,
                        width: title_w,
                        height: 15.0,
                        text: truncate_single_line(&sess.title, max_chars),
                        font_size: 10.0,
                        bold: sess.is_active,
                        color: t.text,
                        align: TextAlign::Left,
                        z_layer: Z_PANEL,
                    });
                }
                TicketListRow::EmptySessions { ticket_idx } => {
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("right_ticket_guide_{ticket_idx}_empty"),
                            "decoration",
                            rx + 5.0,
                            row_y,
                            1.0,
                            row_h,
                            t.border,
                        )
                        .with_z_layer(Z_PANEL),
                    );
                    let row_x = rx + 12.0;
                    let row_w = (content_w - 12.0).max(24.0);
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("right_ticket_empty_sessions_{ticket_idx}"),
                            "decoration",
                            row_x,
                            row_y,
                            row_w,
                            row_h,
                            card_bg(theme),
                        )
                        .with_border(t.border, 1.0)
                        .with_z_layer(Z_PANEL),
                    );
                    sink.scene.push_text(SceneText {
                        id: format!("right_ticket_empty_sessions_{ticket_idx}_txt"),
                        x: row_x + 8.0,
                        y: row_y + 4.0,
                        width: (row_w - 16.0).max(16.0),
                        height: 15.0,
                        text: "No linked sessions".into(),
                        font_size: 9.5,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Left,
                        z_layer: Z_PANEL,
                    });
                }
            }
        }

        if scroll.scrollable {
            append_right_scrollbar(sink, rx + inner_w, scroll);
        }
        self.append_tickets_updated_footer(rx, list_top, inner_w, max_y, sink);
    }

    fn append_tickets_updated_footer(
        &self,
        rx: f64,
        list_top: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        if max_y - list_top < RIGHT_PANEL_TICKETS_FOOTER_H + 12.0 {
            return;
        }
        let t = &sink.theme.tokens;
        let footer_y = max_y - RIGHT_PANEL_TICKETS_FOOTER_H;
        sink.scene.push_quad(
            SceneQuad::new(
                "right_tickets_footer_rule",
                "decoration",
                rx,
                footer_y - 2.0,
                inner_w,
                1.0,
                t.border,
            )
            .with_z_layer(Z_PANEL),
        );
        let scope = self
            .active_workspace_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let left_w = if scope.is_some() {
            ((inner_w - 8.0) * 0.52).max(64.0)
        } else {
            (inner_w - 4.0).max(16.0)
        };
        sink.scene.push_text(SceneText {
            id: "right_tickets_updated_txt".into(),
            x: rx + 2.0,
            y: footer_y + 3.0,
            width: left_w,
            height: 15.0,
            text: self.tickets_updated_label(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
        if let Some(scope_label) = scope {
            let right_w = (inner_w - left_w - 8.0).max(32.0);
            let max_chars = ((right_w / 5.7).floor() as usize).max(4);
            let truncated = if scope_label.chars().count() > max_chars {
                let mut s: String = scope_label
                    .chars()
                    .take(max_chars.saturating_sub(1))
                    .collect();
                s.push('…');
                s
            } else {
                scope_label.to_owned()
            };
            sink.scene.push_text(SceneText {
                id: "right_tickets_scope_txt".into(),
                x: rx + inner_w - right_w - 2.0,
                y: footer_y + 3.0,
                width: right_w,
                height: 15.0,
                text: truncated,
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_PANEL,
            });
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
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();

        // Section 1: OWO SPEAK | status tag + Dictate / Meeting action buttons
        let status_tag = if !self.speak_online {
            "OFFLINE"
        } else if self.speak_meeting_active {
            "MEETING"
        } else {
            match self.speak_status {
                SpeakStatus::Idle => "READY",
                SpeakStatus::Listening => "LISTENING",
                SpeakStatus::Transcribing => "TRANSCRIBING",
            }
        };
        row_y = append_section_header(
            sink,
            "right_speak_controls_sec",
            rx,
            row_y,
            inner_w,
            "OWO SPEAK",
            status_tag,
        );

        let stage_h = RIGHT_PANEL_SPEAK_STAGE_H;
        if row_y + stage_h <= max_y {
            let btn_gap = 8.0;
            let btn_w = ((inner_w - btn_gap) * 0.5).floor().max(60.0);
            let btn_h = stage_h;
            let btn_radius = if is_pixel { 0.0 } else { 6.0 };

            let dictate_active = self.speak_status.is_active();
            let dictate_hovered = self.hovered_id.as_deref() == Some("right_speak_dictate_btn");
            let dictate_x = rx;
            let dictate_bg = if dictate_active {
                t.accent
            } else {
                card_bg(theme)
            };
            let dictate_border = if dictate_active || dictate_hovered {
                t.accent
            } else {
                t.border_hi
            };
            let dictate_fg = if dictate_active { t.bg } else { t.text };

            let dictate_quad = SceneQuad::new(
                "right_speak_dictate_btn",
                "button",
                dictate_x,
                row_y,
                btn_w,
                btn_h,
                dictate_bg,
            )
            .with_border(dictate_border, if dictate_active { 1.5 } else { 1.0 })
            .with_radius(btn_radius)
            .with_z_layer(Z_PANEL);
            sink.hit_rects.push(dictate_quad.to_layout_rect());
            sink.scene.push_quad(dictate_quad);
            push_px_icon_themed(
                sink.scene,
                theme.chrome_style,
                "right_speak_dictate_icon",
                PxIcon::Mic,
                Rect::new(dictate_x + 10.0, row_y + (btn_h - 11.0) * 0.5, 11.0, 11.0),
                Some(if dictate_active { t.bg } else { t.accent }),
                Z_PANEL,
            );
            sink.scene.push_text(SceneText {
                id: "right_speak_dictate_label".into(),
                x: dictate_x + 24.0,
                y: row_y + 10.0,
                width: (btn_w - 30.0).max(32.0),
                height: 16.0,
                text: if dictate_active {
                    "Stop Dictate".into()
                } else {
                    "Dictate".into()
                },
                font_size: 11.0,
                bold: true,
                color: dictate_fg,
                align: TextAlign::Center,
                z_layer: Z_PANEL,
            });

            let meeting_active = self.speak_meeting_active;
            let meeting_hovered = self.hovered_id.as_deref() == Some("right_speak_meeting_btn");
            let meeting_x = dictate_x + btn_w + btn_gap;
            let meeting_w = (inner_w - btn_w - btn_gap).max(60.0);
            let meeting_bg = if meeting_active {
                t.accent
            } else {
                card_bg(theme)
            };
            let meeting_border = if meeting_active || meeting_hovered {
                t.accent
            } else {
                t.border_hi
            };
            let meeting_fg = if meeting_active { t.bg } else { t.text };

            let meeting_quad = SceneQuad::new(
                "right_speak_meeting_btn",
                "button",
                meeting_x,
                row_y,
                meeting_w,
                btn_h,
                meeting_bg,
            )
            .with_border(meeting_border, if meeting_active { 1.5 } else { 1.0 })
            .with_radius(btn_radius)
            .with_z_layer(Z_PANEL);
            sink.hit_rects.push(meeting_quad.to_layout_rect());
            sink.scene.push_quad(meeting_quad);
            sink.scene.push_text(SceneText {
                id: "right_speak_meeting_label".into(),
                x: meeting_x + 8.0,
                y: row_y + 10.0,
                width: (meeting_w - 16.0).max(32.0),
                height: 16.0,
                text: if meeting_active {
                    "Stop Meeting".into()
                } else {
                    "Meeting".into()
                },
                font_size: 11.0,
                bold: true,
                color: meeting_fg,
                align: TextAlign::Center,
                z_layer: Z_PANEL,
            });

            row_y += stage_h + RIGHT_PANEL_SPEAK_STAGE_GAP;
        }

        // Section 2: OWO SPEAK TRANSCRIPTS | N RECENT
        row_y = append_section_header(
            sink,
            "right_speak_list_sec",
            rx,
            row_y,
            inner_w,
            "OWO SPEAK TRANSCRIPTS",
            &format!("{} RECENT", self.dictations.len()),
        );

        let list_top = row_y;
        if self.dictations.is_empty() {
            if list_top + 44.0 <= max_y {
                sink.scene.push_quad(
                    SceneQuad::new(
                        "right_speak_empty",
                        "decoration",
                        rx,
                        list_top,
                        inner_w,
                        44.0,
                        card_bg(theme),
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_PANEL),
                );
                sink.scene.push_text(SceneText {
                    id: "right_speak_empty_txt".into(),
                    x: rx + 10.0,
                    y: list_top + 14.0,
                    width: (inner_w - 20.0).max(16.0),
                    height: 18.0,
                    text: "No dictations yet".into(),
                    font_size: 10.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_PANEL,
                });
            }
            return;
        }

        let scroll = self.compute_tab_scroll_layout(RightPanelTab::Speak, list_top, inner_w, max_y);
        let content_w = scroll.content_w;
        let max_chars = ((content_w - 18.0) / 6.6).floor().max(12.0) as usize;
        let mut virtual_y = 0.0;

        for (idx, dict) in self.dictations.iter().enumerate() {
            let lines = wrap_multiline_text(&dict.text, max_chars, 4);
            let text_h = (lines.len().max(1) as f64) * 15.0;
            let card_h = 26.0 + text_h + 32.0;
            let draw_y = scroll.list_top + virtual_y - scroll.effective_scroll;
            virtual_y += card_h + 7.0;
            let Some(row_y) =
                clamped_visible_y(draw_y, card_h, scroll.list_top, scroll.list_bottom)
            else {
                continue;
            };
            let card_id = format!("right_dict_{idx}");
            let is_kb = self.focused_item_idx == Some(idx);
            if is_kb {
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("{card_id}_kb_glow"),
                        "glow",
                        rx - 2.0,
                        row_y - 2.0,
                        content_w + 4.0,
                        card_h + 4.0,
                        t.glow,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
            let card_quad = SceneQuad::new(
                &card_id,
                "panel_item",
                rx,
                row_y,
                content_w,
                card_h,
                if is_kb { t.panel_2 } else { card_bg(theme) },
            )
            .with_border(if is_kb { t.accent } else { t.border }, 2.0)
            .with_z_layer(Z_PANEL);
            sink.scene.push_quad(card_quad);

            // Meta row: 10x10 PxIcon::Mic + relative time left, duration pill right
            push_px_icon_themed(
                sink.scene,
                theme.chrome_style,
                &format!("{card_id}_mic"),
                PxIcon::Mic,
                Rect::new(rx + 9.0, row_y + 9.0, 10.0, 10.0),
                Some(t.muted),
                Z_PANEL,
            );
            sink.scene.push_text(SceneText {
                id: format!("{card_id}_time"),
                x: rx + 23.0,
                y: row_y + 7.0,
                width: content_w * 0.52,
                height: 15.0,
                text: dict.time_label.clone(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });

            let max_dur_w = (content_w - 24.0).max(20.0);
            let dur_w = (dict.duration_label.len() as f64 * 5.8 + 12.0)
                .clamp(22.0, 68.0)
                .min(max_dur_w);
            let dur_x = (rx + content_w - 9.0 - dur_w).max(rx + 9.0);
            let dur_id = format!("{card_id}_dur_pill");
            let dur_txt_id = format!("{card_id}_dur_txt");
            push_pill_at_z(
                sink,
                [dur_id.as_str(), dur_txt_id.as_str()],
                [dur_x, row_y + 6.0, dur_w, 16.0],
                &dict.duration_label,
                [t.muted, t.border],
                Z_PANEL,
            );

            // Multi-line transcript text (preserving explicit newlines)
            let mut ty = row_y + 25.0;
            for (li, line) in lines.into_iter().enumerate() {
                sink.scene.push_text(SceneText {
                    id: format!("{card_id}_txt_{li}"),
                    x: rx + 9.0,
                    y: ty,
                    width: (content_w - 18.0).max(16.0),
                    height: 15.0,
                    text: line,
                    font_size: 10.5,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
                ty += 15.0;
            }

            // Amber-bordered [← Insert into Terminal] button with hit target `speak_insert_<idx>`
            let btn_id = format!("speak_insert_{idx}");
            let btn_w = 160.0_f64.min((content_w - 18.0).max(24.0));
            let btn_h = 22.0;
            let btn_y = row_y + card_h - btn_h - 7.0;
            let btn_hov = self.hovered_id.as_deref() == Some(btn_id.as_str());
            let btn_fg = if btn_hov {
                contrast_on_accent(theme)
            } else {
                t.accent
            };
            let btn = SceneQuad::new(
                &btn_id,
                "panel_button",
                rx + 9.0,
                btn_y,
                btn_w,
                btn_h,
                if btn_hov { t.accent } else { t.panel_2 },
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_PANEL);
            let btn_rect = btn.to_layout_rect();
            // Emit `speak_insert_<idx>` plus trailing `right_speak_insert_<idx>` alias for shell.rs reverse hit-test.
            let mut compat_rect = btn_rect.clone();
            compat_rect.id = format!("right_speak_insert_{idx}");
            sink.hit_rects.push(btn_rect);
            sink.hit_rects.push(compat_rect);
            sink.scene.push_quad(btn);
            push_px_icon_themed(
                sink.scene,
                theme.chrome_style,
                &format!("{btn_id}_icon"),
                PxIcon::Insert,
                Rect::new(rx + 16.0, btn_y + 5.5, 11.0, 11.0),
                Some(btn_fg),
                Z_PANEL,
            );
            sink.scene.push_text(SceneText {
                id: format!("{btn_id}_txt"),
                x: rx + 31.0,
                y: btn_y + 3.0,
                width: (btn_w - 36.0).max(20.0),
                height: 16.0,
                text: "Insert into Terminal".into(),
                font_size: 9.5,
                bold: true,
                color: btn_fg,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });
        }

        if scroll.scrollable {
            append_right_scrollbar(sink, rx + inner_w, scroll);
        }
    }

    fn append_files_tab(
        &self,
        rx: f64,
        list_top: f64,
        inner_w: f64,
        max_y: f64,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let t = &theme.tokens;
        if self.artifacts.is_empty() {
            let msg = self
                .artifact_list_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("No artifacts yet");
            self.append_empty_or_error_card(
                "right_files_empty",
                msg,
                self.tcc_card.as_ref(),
                Rect::new(rx, list_top, inner_w, (max_y - list_top).max(0.0)),
                sink,
            );
            return;
        }

        let scroll = self.compute_tab_scroll_layout(RightPanelTab::Files, list_top, inner_w, max_y);
        let content_w = scroll.content_w;
        let mut virtual_y = 0.0;

        for (idx, art) in self.artifacts.iter().enumerate() {
            let kind_w = (art.kind.len() as f64 * 5.4 + 12.0).clamp(32.0, 88.0);
            let ts_w = (art.updated_label.len() as f64 * 5.4 + 12.0).clamp(36.0, 68.0);
            let badges_w = kind_w + ts_w + 5.0;
            let title_avail = (content_w - 28.0 - badges_w - 8.0).max(48.0);
            let max_title_chars = (title_avail / 6.4).floor().max(8.0) as usize;
            let title_lines = wrap_text_lines(&art.title, max_title_chars, 2);
            let row_h = if title_lines.len() > 1 { 46.0 } else { 34.0 };
            let draw_y = scroll.list_top + virtual_y - scroll.effective_scroll;
            virtual_y += row_h + 6.0;
            let Some(row_y) = clamped_visible_y(draw_y, row_h, scroll.list_top, scroll.list_bottom)
            else {
                continue;
            };
            let rect_id = format!("right_artifact_{idx}");
            let is_selected = self.preview_artifact_idx == Some(idx);
            let is_kb = self.focused_item_idx == Some(idx);
            let is_hov = self.hovered_id.as_deref() == Some(rect_id.as_str());
            let border = if is_selected || is_kb || is_hov {
                t.accent
            } else {
                t.border
            };
            let bg = if is_selected || is_kb || is_hov {
                t.panel_2
            } else {
                card_bg(theme)
            };
            if is_kb {
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("{rect_id}_kb_glow"),
                        "glow",
                        rx - 2.0,
                        row_y - 2.0,
                        content_w + 4.0,
                        row_h + 4.0,
                        t.glow,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }

            let row_quad = SceneQuad::new(&rect_id, "panel_item", rx, row_y, content_w, row_h, bg)
                .with_border(border, 2.0)
                .with_z_layer(Z_PANEL);
            sink.hit_rects.push(row_quad.to_layout_rect());
            sink.scene.push_quad(row_quad);

            // Left: 11x11 PxIcon::Files + bold wrapping filename
            push_px_icon_themed(
                sink.scene,
                theme.chrome_style,
                &format!("{rect_id}_icon"),
                PxIcon::Files,
                Rect::new(rx + 8.0, row_y + (row_h - 11.0) * 0.5, 11.0, 11.0),
                Some(if is_selected { t.accent } else { t.muted }),
                Z_PANEL,
            );
            let text_start_y = if title_lines.len() > 1 {
                row_y + 7.0
            } else {
                row_y + 9.0
            };
            for (li, line) in title_lines.into_iter().enumerate() {
                sink.scene.push_text(SceneText {
                    id: if li == 0 {
                        format!("{rect_id}_title")
                    } else {
                        format!("{rect_id}_title_{li}")
                    },
                    x: rx + 24.0,
                    y: text_start_y + (li as f64) * 15.0,
                    width: title_avail,
                    height: 15.0,
                    text: line,
                    font_size: 10.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
            }

            // Right: type pill + relative time pill side-by-side
            let pill_y = row_y + (row_h - 16.0) * 0.5;
            let ts_x = (rx + content_w - 8.0 - ts_w).max(rx + 26.0);
            let kind_x = (ts_x - 5.0 - kind_w).max(rx + 26.0);
            let kind_id = format!("{rect_id}_kind_pill");
            let kind_txt_id = format!("{rect_id}_kind_txt");
            let ts_id = format!("{rect_id}_ts_pill");
            let ts_txt_id = format!("{rect_id}_ts_txt");
            push_pill_at_z(
                sink,
                [kind_id.as_str(), kind_txt_id.as_str()],
                [kind_x, pill_y, kind_w, 16.0],
                &art.kind,
                [t.muted, t.border],
                Z_PANEL,
            );
            push_pill_at_z(
                sink,
                [ts_id.as_str(), ts_txt_id.as_str()],
                [ts_x, pill_y, ts_w, 16.0],
                &art.updated_label,
                [t.muted, t.border],
                Z_PANEL,
            );
        }

        if scroll.scrollable {
            append_right_scrollbar(sink, rx + inner_w, scroll);
        }

        // Pinned, bounded bottom artifact preview card — stays visible even with 25+ artifacts.
        if let (Some(preview_y), Some(sel)) = (
            scroll.preview_y,
            self.preview_artifact_idx
                .and_then(|i| self.artifacts.get(i)),
        ) {
            let preview_h = RIGHT_PANEL_ARTIFACT_PREVIEW_H;
            let preview_quad = SceneQuad::new(
                "right_artifact_preview",
                "panel_item",
                rx,
                preview_y,
                inner_w,
                preview_h,
                t.panel_2,
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_PANEL);
            sink.hit_rects.push(preview_quad.to_layout_rect());
            sink.scene.push_quad(preview_quad);

            sink.scene.push_text(SceneText {
                id: "right_artifact_preview_hdr".into(),
                x: rx + 9.0,
                y: preview_y + 6.0,
                width: (inner_w - 18.0).max(16.0),
                height: 15.0,
                text: format!("{} · {} ({})", sel.title, sel.kind, sel.updated_label),
                font_size: 9.5,
                bold: true,
                color: t.accent,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });
            let max_chars = ((inner_w - 18.0) / 6.3).floor().max(12.0) as usize;
            for (li, line) in wrap_text_lines(&sel.preview, max_chars, 3)
                .into_iter()
                .enumerate()
            {
                sink.scene.push_text(SceneText {
                    id: format!("right_artifact_preview_line_{li}"),
                    x: rx + 9.0,
                    y: preview_y + 24.0 + (li as f64) * 15.0,
                    width: (inner_w - 18.0).max(16.0),
                    height: 15.0,
                    text: line,
                    font_size: 10.0,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
            }
        }
    }

    fn append_contextual_agent(
        &self,
        agent: &ContextualAgentState,
        bounds: Rect,
        buddy_catalog: &BuddyCatalog,
        sink: &mut SceneSink<'_>,
    ) {
        let theme = sink.theme;
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let rx = bounds.x;
        let inner_w = bounds.width;

        // 1. Header bar (`Figma 6:588`, 40px tall, zero tabs)
        let hdr_y = bounds.y;
        sink.scene.push_quad(
            SceneQuad::new(
                "right_ctx_agent_hdr",
                "panel_item",
                rx,
                hdr_y,
                inner_w,
                CTX_AGENT_HDR_H,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_PANEL),
        );

        let title_x = if is_pixel && self.show_buddy_avatar {
            let pose = self.buddy_pose;
            let ctx_anim = OrganicAnim::new(pose.frame_duration_ms().saturating_mul(8), 10);
            let ctx_seed = derive_anim_seed(sink.scene.anim_seed, "ctx_agent_buddy");
            let frame_idx =
                ctx_anim.step(sink.scene.frame_time_ms, ctx_seed, 8, self.reduce_motion) as u32;
            buddy_catalog.push_buddy_composite(
                sink.scene,
                "right_ctx_agent_buddy",
                &self.speak_buddy_id,
                (pose, frame_idx),
                Rect::new(rx + 8.0, hdr_y + 9.0, 22.0, 22.0),
                BuddyStyle {
                    hat: BuddyHat::Auto,
                    accessory: BuddyAccessory::None,
                    badge: self.buddy_badge,
                    biome_id: &theme.palette_id,
                    flip_x: false,
                    z_layer: Z_PANEL,
                    rim_glow: Some(theme.presentation().rim_glow),
                },
            );
            rx + 36.0
        } else {
            sink.scene.push_quad(
                SceneQuad::new(
                    "right_ctx_agent_pip",
                    "decoration",
                    rx + 11.0,
                    hdr_y + 15.0,
                    10.0,
                    10.0,
                    t.accent,
                )
                .with_z_layer(Z_PANEL),
            );
            rx + 28.0
        };

        let badge_raw = agent.status_badge.trim();
        let badge_label = if badge_raw.is_empty() {
            "CONTEXT"
        } else {
            badge_raw
        };
        let badge_color = ctx_agent_badge_color(badge_label, theme);
        let badge_w = (badge_label.chars().count() as f64 * 5.6 + 16.0)
            .clamp(54.0, 92.0)
            .min((inner_w * 0.36).max(48.0));
        let badge_x = rx + inner_w - badge_w - 9.0;
        let badge_y = hdr_y + (CTX_AGENT_HDR_H - 20.0) * 0.5;
        sink.scene.push_quad(
            SceneQuad::new(
                "right_ctx_agent_badge",
                "decoration",
                badge_x,
                badge_y,
                badge_w,
                20.0,
                t.bg,
            )
            .with_border(badge_color, 1.0)
            .with_z_layer(Z_PANEL),
        );
        sink.scene.push_text(SceneText {
            id: "right_ctx_agent_badge_txt".into(),
            x: badge_x + 2.0,
            y: badge_y + 3.0,
            width: (badge_w - 4.0).max(16.0),
            height: 14.0,
            text: truncate_single_line(&badge_label.to_ascii_uppercase(), 12),
            font_size: 8.5,
            bold: true,
            color: badge_color,
            align: TextAlign::Center,
            z_layer: Z_PANEL,
        });

        let pop_w = 36.0;
        let rst_w = 36.0;
        let pop_x = badge_x - pop_w - 6.0;
        let rst_x = pop_x - rst_w - 4.0;
        let ctrl_y = hdr_y + (CTX_AGENT_HDR_H - 18.0) * 0.5;
        for (id, label, x, w) in [
            ("ctx_agent_reset", "RST", rst_x, rst_w),
            ("ctx_agent_pop_out", "POP", pop_x, pop_w),
        ] {
            let quad = SceneQuad::new(id, "button", x, ctrl_y, w, 18.0, t.bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_PANEL);
            sink.hit_rects.push(quad.to_layout_rect());
            sink.scene.push_quad(quad);
            sink.scene.push_text(SceneText {
                id: format!("{id}_txt"),
                x,
                y: ctrl_y + 3.0,
                width: w,
                height: 12.0,
                text: label.to_owned(),
                font_size: 8.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_PANEL,
            });
        }

        let title_w = (rst_x - title_x - 8.0).max(32.0);
        let title_max_chars = ((title_w / 6.8).floor() as usize).max(6);
        let title_full = format!("{} Agent", agent.session_name);
        sink.scene.push_text(SceneText {
            id: "right_ctx_agent_title".into(),
            x: title_x,
            y: hdr_y + 12.0,
            width: title_w,
            height: 16.0,
            text: truncate_single_line(&title_full, title_max_chars),
            font_size: 11.0,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });

        // 2. LIVE CONTEXT card (`Figma 6:593`)
        let quip_opt = self
            .buddy_quip
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let ctx_y = hdr_y + CTX_AGENT_HDR_H + CTX_AGENT_SECTION_GAP;
        let ctx_h = agent.context_card_height(quip_opt.is_some());

        if ctx_y + ctx_h + 30.0 <= bounds.bottom() {
            sink.scene.push_quad(
                SceneQuad::new(
                    "right_ctx_agent_context",
                    "panel_item",
                    rx,
                    ctx_y,
                    inner_w,
                    ctx_h,
                    card_bg(theme),
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_PANEL),
            );

            let line_w = (inner_w - 22.0).max(24.0);
            let max_line_chars = ((line_w / 6.2).floor() as usize).max(12);
            let mut cy = ctx_y + 9.0;

            sink.scene.push_text(SceneText {
                id: "right_ctx_agent_context_hdr".into(),
                x: rx + 11.0,
                y: cy,
                width: line_w,
                height: 14.0,
                text: truncate_single_line(
                    &format!("LIVE CONTEXT · {}", agent.session_name),
                    max_line_chars,
                ),
                font_size: 9.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });
            cy += 17.0;

            sink.scene.push_text(SceneText {
                id: "right_ctx_agent_context_status".into(),
                x: rx + 11.0,
                y: cy,
                width: line_w,
                height: 15.0,
                text: truncate_single_line(&agent.context_status_line, max_line_chars),
                font_size: 10.0,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_PANEL,
            });
            cy += 18.0;

            if let Some(temps) = agent
                .context_temps_line
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sink.scene.push_text(SceneText {
                    id: "right_ctx_agent_context_temps".into(),
                    x: rx + 11.0,
                    y: cy,
                    width: line_w,
                    height: 15.0,
                    text: truncate_single_line(temps, max_line_chars),
                    font_size: 10.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
                cy += 18.0;
            }

            if !agent.ams_slots.is_empty() {
                let mut sx = rx + 11.0;
                let max_sx = rx + inner_w - 11.0;
                for slot in agent.ams_slots.iter().take(8) {
                    if sx + 12.0 > max_sx {
                        break;
                    }
                    let swatch_sz = 9.0;
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("right_ctx_agent_ams_swatch_{}", slot.slot),
                            "decoration",
                            sx,
                            cy + 3.0,
                            swatch_sz,
                            swatch_sz,
                            slot.color,
                        )
                        .with_border(t.border, 1.0)
                        .with_z_layer(Z_PANEL),
                    );
                    sx += swatch_sz + 4.0;
                    let lbl_raw = format!("{}:{}", slot.slot, slot.material);
                    let lbl = truncate_single_line(&lbl_raw, 9);
                    let lbl_w = (lbl.chars().count() as f64 * 5.6).clamp(24.0, 56.0);
                    if sx + lbl_w <= max_sx {
                        sink.scene.push_text(SceneText {
                            id: format!("right_ctx_agent_ams_label_{}", slot.slot),
                            x: sx,
                            y: cy,
                            width: lbl_w,
                            height: 15.0,
                            text: lbl,
                            font_size: 9.0,
                            bold: false,
                            color: t.muted,
                            align: TextAlign::Left,
                            z_layer: Z_PANEL,
                        });
                        sx += lbl_w + 8.0;
                    } else {
                        sx += 4.0;
                    }
                }
                cy += 20.0;
            }

            if let Some(quip) = quip_opt {
                sink.scene.push_text(SceneText {
                    id: "right_ctx_agent_quip".into(),
                    x: rx + 11.0,
                    y: cy,
                    width: line_w,
                    height: 14.0,
                    text: truncate_single_line(quip, max_line_chars),
                    font_size: 9.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_PANEL,
                });
            }
        }

        // 3. Embedded PTY viewport.
        let term_top = (ctx_y + ctx_h + 6.0).min(bounds.bottom() - 24.0);
        let term_h = (bounds.bottom() - term_top - 6.0).max(24.0);
        let term_quad = SceneQuad::new(
            "ctx_agent_terminal",
            "terminal_viewport",
            rx,
            term_top,
            inner_w,
            term_h,
            t.bg,
        )
        .with_border(
            if self.ctx_agent_focused {
                t.accent
            } else {
                t.border
            },
            1.0,
        )
        .with_z_layer(Z_PANEL);
        sink.hit_rects.push(term_quad.to_layout_rect());
        sink.scene.push_quad(term_quad);
        sink.scene.push_text(SceneText {
            id: "ctx_agent_terminal_placeholder".into(),
            x: rx + 10.0,
            y: term_top + 10.0,
            width: (inner_w - 20.0).max(20.0),
            height: 14.0,
            text: if agent.pty_session_id.is_some() {
                agent.agent_pill.clone()
            } else {
                "Starting contextual terminal…".to_owned()
            },
            font_size: 10.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_PANEL,
        });
    }

    /// Returns the embedded contextual terminal rect inside `panel_rect`, if active.
    #[must_use]
    pub fn ctx_agent_terminal_rect(&self, panel_rect: Rect) -> Option<Rect> {
        let agent = self.ctx_agent.as_ref()?;
        let bounds = ctx_agent_inner_bounds(panel_rect)?;
        let quip = self
            .buddy_quip
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let ctx_y = bounds.y + CTX_AGENT_HDR_H + CTX_AGENT_SECTION_GAP;
        let ctx_h = agent.context_card_height(quip.is_some());
        let term_top = (ctx_y + ctx_h + 6.0).min(bounds.bottom() - 24.0);
        let term_h = (bounds.bottom() - term_top - 6.0).max(24.0);
        Some(Rect::new(bounds.x, term_top, bounds.width, term_h))
    }
}

fn ctx_agent_badge_color(status: &str, theme: &ResolvedTheme) -> ColorRgba {
    let norm = status.trim().to_ascii_lowercase();
    let t = &theme.tokens;
    if norm.contains("error") || norm.contains("fail") || norm.contains("fault") {
        t.err
    } else if norm.contains("pause")
        || norm.contains("prep")
        || norm.contains("heat")
        || norm.contains("calib")
        || norm.contains("warn")
    {
        t.warn
    } else if norm.contains("print") || norm.contains("run") || norm.contains("finish") {
        t.ok
    } else if norm.contains("offline") {
        t.muted
    } else {
        t.accent
    }
}

struct SceneSink<'a> {
    theme: &'a ResolvedTheme,
    scene: &'a mut RenderScene,
    hit_rects: &'a mut Vec<LayoutRect>,
}

pub(crate) fn push_px_icon_themed(
    scene: &mut RenderScene,
    chrome_style: ChromeStyle,
    id: &str,
    icon: PxIcon,
    rect: Rect,
    tint: Option<ColorRgba>,
    z_layer: u8,
) {
    if chrome_style == ChromeStyle::Pixel {
        push_px_icon(scene, id, icon, rect, tint, z_layer);
        return;
    }
    let (tw, th, rgba) = px_icon_rgba(icon, tint);
    if tw == 0 || th == 0 {
        return;
    }
    let sx = rect.width / f64::from(tw);
    let sy = rect.height / f64::from(th);
    let mut span_idx = 0usize;
    for py in 0..th {
        let mut px = 0u32;
        while px < tw {
            let base = ((py * tw + px) * 4) as usize;
            let a = rgba[base + 3];
            if a == 0 {
                px += 1;
                continue;
            }
            let col = ColorRgba::rgba(rgba[base], rgba[base + 1], rgba[base + 2], a);
            let start = px;
            px += 1;
            while px < tw {
                let b2 = ((py * tw + px) * 4) as usize;
                if rgba[b2] == col.r
                    && rgba[b2 + 1] == col.g
                    && rgba[b2 + 2] == col.b
                    && rgba[b2 + 3] == col.a
                {
                    px += 1;
                } else {
                    break;
                }
            }
            scene.push_quad(
                SceneQuad::new(
                    format!("{id}_px_{span_idx}"),
                    "decoration",
                    rect.x + f64::from(start) * sx,
                    rect.y + f64::from(py) * sy,
                    f64::from(px - start) * sx,
                    sy,
                    col,
                )
                .with_z_layer(z_layer),
            );
            span_idx += 1;
        }
    }
}

/// Returns `true` when the active theme background has high perceptual luminance (light theme).
pub(crate) fn is_light_theme(theme: &ResolvedTheme) -> bool {
    let bg = theme.tokens.bg;
    0.2126 * f64::from(bg.r) + 0.7152 * f64::from(bg.g) + 0.0722 * f64::from(bg.b) > 128.0
}

pub(crate) fn card_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 87)
    }
}

pub(crate) fn pill_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgb(0xe2, 0xe6, 0xee)
    } else {
        ColorRgba::rgba(0, 0, 0, 97)
    }
}

pub(crate) fn modal_scrim_color(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 82)
    } else {
        ColorRgba::rgba(4, 6, 10, 189)
    }
}

pub(crate) fn contrast_on_accent(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgb(0xff, 0xff, 0xff)
    } else {
        ColorRgba::rgb(0x0b, 0x0d, 0x12)
    }
}

fn append_section_header(
    sink: &mut SceneSink<'_>,
    id_prefix: &str,
    x: f64,
    y: f64,
    width: f64,
    title: &str,
    count_label: &str,
) -> f64 {
    let t = &sink.theme.tokens;
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_title"),
        x: x + 2.0,
        y,
        width: width * 0.68,
        height: 16.0,
        text: title.to_owned(),
        font_size: 9.5,
        bold: true,
        color: t.muted,
        align: TextAlign::Left,
        z_layer: Z_PANEL,
    });
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_count"),
        x: x + width * 0.68,
        y,
        width: (width * 0.32 - 2.0).max(20.0),
        height: 16.0,
        text: count_label.to_owned(),
        font_size: 9.5,
        bold: true,
        color: t.muted,
        align: TextAlign::Right,
        z_layer: Z_PANEL,
    });
    sink.scene.push_quad(
        SceneQuad::new(
            format!("{id_prefix}_divider"),
            "decoration",
            x,
            y + 18.0,
            width,
            1.0,
            t.border,
        )
        .with_z_layer(Z_PANEL),
    );
    y + 24.0
}

fn clamped_visible_y(draw_y: f64, item_h: f64, list_top: f64, list_bottom: f64) -> Option<f64> {
    const EPS: f64 = 0.01;
    if item_h > (list_bottom - list_top) + EPS {
        return None;
    }
    if draw_y >= list_top - EPS && draw_y + item_h <= list_bottom + EPS {
        Some(draw_y.clamp(list_top, (list_bottom - item_h).max(list_top)))
    } else {
        None
    }
}

fn append_right_scrollbar(sink: &mut SceneSink<'_>, right_edge: f64, scroll: RightTabScrollLayout) {
    if !scroll.scrollable {
        return;
    }
    let t = &sink.theme.tokens;
    let is_pixel = sink.theme.is_pixel();
    let track_rect = Rect::new(
        right_edge - PIXEL_SCROLLBAR_WIDTH,
        scroll.list_top,
        PIXEL_SCROLLBAR_WIDTH,
        scroll.viewport_h,
    );
    let _ = push_pixel_scrollbar(
        sink.scene,
        "right_panel_scrollbar",
        PixelScrollbarParams {
            track_rect,
            total: scroll.content_h,
            visible: scroll.viewport_h,
            offset: scroll.effective_scroll,
            border: t.border,
            thumb: t.accent,
            is_pixel,
            z_layer: Z_PANEL,
        },
    );
}

fn push_pill_at_z(
    sink: &mut SceneSink<'_>,
    ids: [&str; 2],
    rect: [f64; 4],
    label: &str,
    colors: [ColorRgba; 2],
    z_layer: u8,
) {
    let [quad_id, text_id] = ids;
    let [px, py, pw, ph] = rect;
    let [fg, border] = colors;
    sink.scene.push_quad(
        SceneQuad::new(quad_id, "decoration", px, py, pw, ph, pill_bg(sink.theme))
            .with_border(border, 1.0)
            .with_z_layer(z_layer),
    );
    sink.scene.push_text(SceneText {
        id: text_id.to_owned(),
        x: px + 2.0,
        y: py,
        width: (pw - 4.0).max(8.0),
        height: ph,
        text: label.to_owned(),
        font_size: 8.5,
        bold: false,
        color: fg,
        align: TextAlign::Center,
        z_layer,
    });
}

pub(crate) fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let max_c = max_chars.max(4);
    let count = text.chars().count();
    if count <= max_c {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_c.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// Splits `text` on newlines and word-wraps each paragraph into at most `max_lines` lines
/// with at most `max_chars` characters per line.
pub(crate) fn wrap_multiline_text(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for para in text.split('\n') {
        if out.len() >= max_lines {
            break;
        }
        let rem = max_lines - out.len();
        let wrapped = wrap_text_lines(para, max_chars, rem);
        if wrapped.is_empty() && !para.is_empty() {
            out.push(truncate_single_line(para, max_chars));
        } else {
            out.extend(wrapped);
        }
    }
    out
}

/// Word-wraps a single paragraph into at most `max_lines` lines of at most `max_chars` characters,
/// truncating the final line with `"..."` when the text exceeds the line cap.
pub(crate) fn wrap_text_lines(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::is_light_theme;
    use crate::palette::PaletteRegistry;

    #[test]
    fn luminance_based_is_light_theme_detects_custom_light_and_dark_palettes() {
        let mut reg = PaletteRegistry::new();
        let light_ok = reg.register_custom_boring_json(
            r##"{"id":"custom-ivory","label":"Custom Ivory","bg":"#f7f5ee","panel":"#ebe8de","accent":"#2563eb"}"##,
        );
        assert!(light_ok.is_ok());
        let dark_ok = reg.register_custom_boring_json(
            r##"{"id":"custom-midnight","label":"Custom Midnight","bg":"#111827","panel":"#1f2937","accent":"#60a5fa"}"##,
        );
        assert!(dark_ok.is_ok());

        let custom_light = reg.resolve("custom-ivory");
        assert!(
            is_light_theme(&custom_light),
            "custom light bg must be classified as light via luminance, not hardcoded paper-light"
        );
        let custom_dark = reg.resolve("custom-midnight");
        assert!(!is_light_theme(&custom_dark));
        let paper_light = reg.resolve("paper-light");
        assert!(is_light_theme(&paper_light));
    }

    #[test]
    fn contextual_agent_replaces_workspace_tabs() {
        use super::{ContextualAgentState, RightPanelState};
        use crate::print_view::PrintAmsSlot;
        use crate::render_target::{ColorRgba, Rect, RenderScene};

        let reg = PaletteRegistry::new();
        let theme = reg.resolve("slate-dark");
        let mut panel = RightPanelState::empty_live();
        let mut agent = ContextualAgentState::for_print("h2c", "Bambu H2C");
        agent.status_badge = "PRINTING".to_owned();
        agent.context_status_line = "Printing 42% · L48/120 · benchy.3mf".to_owned();
        agent.context_temps_line = Some("Nozzle 220/220C · Bed 60/60C".to_owned());
        agent.ams_slots = vec![
            PrintAmsSlot {
                slot: 1,
                material: "PLA".to_owned(),
                color_hex: "#FF5500".to_owned(),
                color: ColorRgba::rgb(0xff, 0x55, 0x00),
                remaining_pct: None,
            },
            PrintAmsSlot {
                slot: 2,
                material: "PETG".to_owned(),
                color_hex: "#00AAFF".to_owned(),
                color: ColorRgba::rgb(0x00, 0xaa, 0xff),
                remaining_pct: None,
            },
        ];
        panel.ctx_agent = Some(agent);

        let bounds = Rect::new(8.0, 8.0, 316.0, 760.0);
        let mut scene = RenderScene::new(
            340,
            780,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            &theme,
            &mut scene,
            &mut hits,
        );

        assert!(!hits.iter().any(|h| h.id == "right_tab_tickets"));
        assert!(!hits.iter().any(|h| h.id == "right_tab_speak"));
        assert!(!hits.iter().any(|h| h.id == "right_tab_files"));
        assert!(!scene.texts.iter().any(|t| t.text == "ACTIVE TICKETS"));
        assert!(hits.iter().any(|h| h.id == "ctx_agent_terminal"));
        assert!(hits.iter().any(|h| h.id == "ctx_agent_pop_out"));
        assert!(hits.iter().any(|h| h.id == "ctx_agent_reset"));
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_title" && t.text == "Bambu H2C Agent"));
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_badge_txt" && t.text == "PRINTING"));
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_context_hdr" && t.text == "LIVE CONTEXT · Bambu H2C"));
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_context_temps"
                && t.text == "Nozzle 220/220C · Bed 60/60C"));
        assert!(scene
            .quads
            .iter()
            .any(|q| q.id == "right_ctx_agent_ams_swatch_1"));
        assert!(scene
            .texts
            .iter()
            .any(|t| t.id == "ctx_agent_terminal_placeholder"));
        assert!(!scene
            .texts
            .iter()
            .any(|t| t.id == "right_ctx_agent_composer_hint"));
        assert!(!panel.has_blinking_pip());

        // Compact & non-finite panel heights must never panic (ratchet for f64::clamp min > max).
        for h in [64.0_f64, 160.0, 210.0, f64::NAN] {
            let mut compact_scene = RenderScene::new(
                340,
                260,
                1.0,
                theme.tokens.bg,
                theme.skin.clone(),
                theme.chrome_style,
            );
            let mut compact_hits = Vec::new();
            panel.append_right_panel_scene(
                8.0,
                8.0,
                316.0,
                h,
                &theme,
                &mut compact_scene,
                &mut compact_hits,
            );
            let _ = panel.max_scroll_px(Rect::new(8.0, 8.0, 316.0, h));
            let _ = panel.ctx_agent_terminal_rect(Rect::new(8.0, 8.0, 316.0, h));
        }
    }

    #[test]
    fn title_only_ticket_card_and_individually_clipped_session_fold_down(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::{RightPanelState, RightPanelTab, TicketEntry, TicketListRow, TicketSessionRef};
        use crate::left_rail::SessionStatus;
        use crate::render_target::{Rect, RenderScene};

        let reg = PaletteRegistry::new();
        let theme = reg.resolve("slate-dark");
        let mut panel = RightPanelState::empty_live();
        panel.active_tab = RightPanelTab::Tickets;
        panel.tickets = vec![
            TicketEntry {
                id: "#1".into(),
                title: "Cross-session tickets".into(),
                status: "in_progress".into(),
                repo: "OwO-Workshop/alpha".into(),
                body: "Body alpha".into(),
                labels: Vec::new(),
                url: None,
                sessions: vec![
                    TicketSessionRef {
                        session_id: "sess-a1".into(),
                        title: "alpha-main".into(),
                        monogram: "CLD".into(),
                        status: SessionStatus::Running,
                        is_active: true,
                    },
                    TicketSessionRef {
                        session_id: "sess-a2".into(),
                        title: "alpha-wt".into(),
                        monogram: "SHE".into(),
                        status: SessionStatus::NeedsAttention,
                        is_active: false,
                    },
                ],
                stable_key: "owo-workshop/alpha#1".into(),
            },
            TicketEntry {
                id: "#1".into(),
                title: "Second repo ticket with a longer title that wraps onto two lines cleanly".into(),
                status: "open".into(),
                repo: "OwO-Workshop/beta".into(),
                body: "Body beta".into(),
                labels: Vec::new(),
                url: None,
                sessions: Vec::new(),
                stable_key: "owo-workshop/beta#1".into(),
            },
        ];

        assert!(!panel.has_blinking_pip(), "title-only ticket cards must never blink");

        let bounds = Rect::new(10.0, 10.0, 316.0, 600.0);
        let mut scene = RenderScene::new(
            340,
            640,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        panel.append_right_panel_scene(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            &theme,
            &mut scene,
            &mut hits,
        );

        let card0 = hits
            .iter()
            .find(|h| h.id == "right_ticket_fold_0")
            .ok_or("fold hit rect for ticket 0")?;
        let card1 = hits
            .iter()
            .find(|h| h.id == "right_ticket_fold_1")
            .ok_or("fold hit rect for ticket 1")?;
        assert!((card0.height - 36.0).abs() < 0.01);
        assert!((card1.height - 52.0).abs() < 0.01);
        assert!(((card1.y - (card0.y + card0.height)) - 6.0).abs() < 0.01);
        assert!(hits.iter().any(|h| h.id == "right_ticket_detail_0"));
        assert!(hits.iter().any(|h| h.id == "right_ticket_detail_1"));

        assert!(!scene.texts.iter().any(|t| t.text == "#1"));
        assert!(!scene.texts.iter().any(|t| t.text == "in_progress"));
        assert!(!scene.quads.iter().any(|q| q.id.contains("_pip")));
        assert!(scene.texts.iter().any(|t| t.text == "Cross-session tickets"));
        assert!(scene.texts.iter().any(|t| t.text == "2"));

        assert!(panel.toggle_ticket_expanded(0));
        assert!(panel.is_ticket_expanded(0));
        assert!(!panel.is_ticket_expanded(1));
        assert_eq!(panel.active_tab_item_len(), 4);
        assert_eq!(
            panel.ticket_nav_row_at(1),
            Some(TicketListRow::Session {
                ticket_idx: 0,
                session_idx: 0,
            })
        );

        let mut exp_scene = RenderScene::new(
            340,
            640,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut exp_hits = Vec::new();
        panel.append_right_panel_scene(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            &theme,
            &mut exp_scene,
            &mut exp_hits,
        );
        let sess0 = exp_hits
            .iter()
            .find(|h| h.id == "right_ticket_session_0_sess-a1")
            .ok_or("session row 0 hit rect")?;
        let sess1 = exp_hits
            .iter()
            .find(|h| h.id == "right_ticket_session_0_sess-a2")
            .ok_or("session row 1 hit rect")?;
        assert!((sess0.height - 26.0).abs() < 0.01);
        assert!((sess1.height - 26.0).abs() < 0.01);
        assert!(((sess1.y - (sess0.y + sess0.height)) - 3.0).abs() < 0.01);
        assert!(exp_scene.texts.iter().any(|t| t.text == "alpha-main" && t.bold));
        assert!(exp_scene.texts.iter().any(|t| t.text == "CLD"));
        assert!(exp_scene.quads.iter().any(|q| q.id == "right_ticket_guide_0_0"));
        assert!(exp_scene.quads.iter().any(|q| {
            q.id == "right_ticket_session_0_sess-a1" && q.border_color == Some(theme.tokens.accent)
        }));

        assert!(panel.toggle_ticket_expanded(1));
        assert_eq!(panel.active_tab_item_len(), 4);
        let mut empty_scene = RenderScene::new(
            340,
            640,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut empty_hits = Vec::new();
        panel.append_right_panel_scene(
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            &theme,
            &mut empty_scene,
            &mut empty_hits,
        );
        assert!(empty_scene
            .texts
            .iter()
            .any(|t| t.text == "No linked sessions"));
        assert!(!empty_hits.iter().any(|h| h.id.contains("empty_sessions")));

        let mut big = RightPanelState::empty_live();
        big.active_tab = RightPanelTab::Tickets;
        big.tickets = vec![TicketEntry {
            id: "#99".into(),
            title: "Many sessions ticket".into(),
            status: "open".into(),
            repo: "OwO-Workshop/big".into(),
            body: String::new(),
            labels: Vec::new(),
            url: None,
            sessions: (0..22)
                .map(|i| TicketSessionRef {
                    session_id: format!("s-{i:02}"),
                    title: format!("worker-{i:02}"),
                    monogram: "SHE".into(),
                    status: SessionStatus::Running,
                    is_active: i == 0,
                })
                .collect(),
            stable_key: "owo-workshop/big#99".into(),
        }];
        big.toggle_ticket_expanded(0);
        let short_bounds = Rect::new(10.0, 10.0, 316.0, 280.0);
        assert!(big.max_scroll_px(short_bounds) > 300.0);
        let mut short_scene = RenderScene::new(
            340,
            300,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut short_hits = Vec::new();
        big.append_right_panel_scene(
            short_bounds.x,
            short_bounds.y,
            short_bounds.width,
            short_bounds.height,
            &theme,
            &mut short_scene,
            &mut short_hits,
        );
        assert!(short_hits.iter().any(|h| h.id == "right_ticket_fold_0"));
        assert!(
            short_hits
                .iter()
                .any(|h| h.id == "right_ticket_session_0_s-00"),
            "first expanded session row must render individually inside short viewport"
        );
        assert!(!short_hits
            .iter()
            .any(|h| h.id == "right_ticket_session_0_s-21"));
        big.scroll_by_px(10_000.0, short_bounds);
        let mut scrolled_hits = Vec::new();
        big.append_right_panel_scene(
            short_bounds.x,
            short_bounds.y,
            short_bounds.width,
            short_bounds.height,
            &theme,
            &mut RenderScene::new(
                340,
                300,
                1.0,
                theme.tokens.bg,
                theme.skin.clone(),
                theme.chrome_style,
            ),
            &mut scrolled_hits,
        );
        assert!(
            scrolled_hits
                .iter()
                .any(|h| h.id == "right_ticket_session_0_s-21"),
            "scrolling short viewport must reveal bottom session row #21"
        );

        big.toggle_ticket_expanded(0);
        assert_eq!(big.max_scroll_px(short_bounds), 0.0);
        assert_eq!(big.scroll_by_px(-20.0, short_bounds), 0.0);

        let mut focus_panel = RightPanelState::empty_live();
        focus_panel.tickets = vec![
            TicketEntry {
                id: "#1".into(),
                title: "First".into(),
                sessions: vec![
                    TicketSessionRef {
                        session_id: "s1_status".into(),
                        title: "S1".into(),
                        monogram: "SHE".into(),
                        status: SessionStatus::Running,
                        is_active: true,
                    },
                    TicketSessionRef {
                        session_id: "s2_kb_glow".into(),
                        title: "S2".into(),
                        monogram: "CLD".into(),
                        status: SessionStatus::Idle,
                        is_active: false,
                    },
                ],
                stable_key: "org/a#1".into(),
                ..TicketEntry::default()
            },
            TicketEntry {
                id: "#2".into(),
                title: "Second".into(),
                stable_key: "org/a#2".into(),
                ..TicketEntry::default()
            },
        ];
        focus_panel.toggle_ticket_expanded(0);
        focus_panel.focused_item_idx = Some(2); // child s2_kb_glow of ticket 0
        assert_eq!(
            focus_panel.focused_ticket_identity(),
            Some(("org/a#1".to_owned(), Some("s2_kb_glow".to_owned())))
        );
        focus_panel.toggle_ticket_expanded(0);
        assert_eq!(
            focus_panel.focused_item_idx,
            Some(0),
            "collapsing parent while focused on child must return focus to parent ticket 0"
        );

        let mut tcc_panel = RightPanelState::empty_live();
        tcc_panel.tickets_tcc_card = Some(super::RightPanelTccCard {
            folder: owo_ctl::TccProtectedFolder::Documents,
            reason: owo_ctl::TccGateBlockReason::DrUnaudited,
            unstable_bundles: Vec::new(),
        });
        tcc_panel.active_tab = RightPanelTab::Tickets;
        let mut tkt_hits = Vec::new();
        tcc_panel.append_right_panel_scene(
            10.0,
            10.0,
            316.0,
            500.0,
            &theme,
            &mut RenderScene::new(340, 520, 1.0, theme.tokens.bg, theme.skin.clone(), theme.chrome_style),
            &mut tkt_hits,
        );
        assert!(tkt_hits.iter().any(|h| h.id == "right_tickets_empty_cta"));
        tcc_panel.active_tab = RightPanelTab::Files;
        let mut files_hits = Vec::new();
        tcc_panel.append_right_panel_scene(
            10.0,
            10.0,
            316.0,
            500.0,
            &theme,
            &mut RenderScene::new(340, 520, 1.0, theme.tokens.bg, theme.skin.clone(), theme.chrome_style),
            &mut files_hits,
        );
        assert!(
            !files_hits.iter().any(|h| h.id.starts_with("right_files_empty_cta")),
            "sibling tickets_tcc_card must never bleed onto Artifacts tab"
        );

        let mut narrow_scene = RenderScene::new(
            100,
            300,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut narrow_hits = Vec::new();
        focus_panel.append_right_panel_scene(
            0.0,
            0.0,
            60.0,
            260.0,
            &theme,
            &mut narrow_scene,
            &mut narrow_hits,
        );
        assert!(!narrow_hits.iter().any(|h| h.id.starts_with("right_ticket_detail_")));
        Ok(())
    }
}
