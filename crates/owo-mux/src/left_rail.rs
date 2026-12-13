//! Variant `#16` Left Rail: `92px` status strip, `62px` `<host> · <workspace>` tiles,
//! inline session/folder rename, `Cmd+Shift+N` new folder, safe-ungroup folder delete,
//! and consolidated `4x2` keybar with twin `3x2` pixel pips (`OwO-Workshop/owo-core-v2#10`).

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};

use crate::headless::{SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT};
use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, RenderScene, SceneQuad, SceneSprite, SceneText, TextAlign};
use crate::{resolve_display_mode, DisplayMode};

/// Keybar grid columns (`4x2` symmetrical cluster).
pub const KEYBAR_COLS: usize = 4;

/// Keybar grid rows (`4x2` symmetrical cluster).
pub const KEYBAR_ROWS: usize = 2;

/// Total keycaps in the Variant `#16` `4x2` keybar.
pub const KEYBAR_KEY_COUNT: usize = KEYBAR_COLS * KEYBAR_ROWS;

/// Individual keycap height in logical points (`prototype-16.html` line 2507).
pub const KEYCAP_HEIGHT: f64 = 24.0;

/// Gap between keycaps in logical points (`prototype-16.html` line 2494).
pub const KEYCAP_GAP: f64 = 5.0;

/// Twin double-tap pixel pip width (`3px`) and height (`2px`) (`prototype-16.html` lines 2554-2557).
pub const TWIN_PIP_WIDTH: f64 = 3.0;
pub const TWIN_PIP_HEIGHT: f64 = 2.0;
pub const TWIN_PIP_STEP_X: f64 = 5.0;

/// Default primary folder name matching Variant `#16`.
pub const DEFAULT_FOLDER_NAME: &str = "OwO";

/// Safe-ungroup fallback folder name when the final folder containing sessions is deleted.
pub const FALLBACK_UNFILED_FOLDER: &str = "Unfiled";

/// Session execution health pip state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    NeedsAttention,
    Idle,
    Error,
}

impl SessionStatus {
    #[must_use]
    pub const fn pip_color(self, theme: &ResolvedTheme) -> ColorRgba {
        match self {
            Self::Running => theme.tokens.ok,
            Self::NeedsAttention => theme.tokens.warn,
            Self::Error => theme.tokens.err,
            Self::Idle => theme.tokens.idle,
        }
    }
}

/// Orthogonal multi-box transport link state (`CHARTER.md` §3 / `owo-ptyd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLinkState {
    #[default]
    Connected,
    Reconnecting,
    Disconnected,
}

/// Session entry rendered as a `62px` `<host> · <workspace>` tile in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionItem {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub host: String,
    pub workspace: String,
    pub agent_type: String,
    pub status: SessionStatus,
    pub link_state: SessionLinkState,
    pub ctx_pct: Option<u8>,
}

impl SessionItem {
    /// Canonical Variant `#16` `<host> · <workspace>` tile subtitle.
    #[must_use]
    pub fn address_label(&self) -> String {
        format!("{} · {}", self.host, self.workspace)
    }

    /// Crisp 3-character Boring monogram replacing Fun sprites inside the `38x38` tile slot.
    #[must_use]
    pub fn monogram(&self) -> String {
        self.agent_type
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(3)
            .collect::<String>()
            .to_ascii_uppercase()
    }
}

/// Collapsible session folder group in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderGroup {
    pub name: String,
    pub collapsed: bool,
}

/// Active inline rename target (session tile or folder header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineEditTarget {
    Session { id: String },
    Folder { original_name: String },
}

/// In-flight inline rename state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineEditState {
    pub target: InlineEditTarget,
    pub draft: String,
}

/// Result of committing an inline rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameOutcome {
    Session {
        id: String,
        from: String,
        to: String,
    },
    Folder {
        from: String,
        to: String,
    },
}

/// Safe-ungroup folder deletion report proving zero sessions were destroyed or orphaned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDeleteOutcome {
    pub deleted_folder: String,
    pub fallback_folder: Option<String>,
    pub moved_session_ids: Vec<String>,
}

/// Canonical 8 keys in the Variant `#16` `4x2` keybar (`prototype-16.html` lines 9678-9687).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybarKeyId {
    CmdK,
    CmdN,
    CmdM,
    CmdU,
    CmdNav,
    CmdB,
    CmdR,
    CmdSlash,
}

/// Static layout descriptor for one keycap in the `4x2` keybar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeycapSpec {
    pub id: KeybarKeyId,
    pub rect_id: &'static str,
    pub label: &'static str,
    pub has_double_tap: bool,
    pub row: usize,
    pub col: usize,
}

/// Exact Variant `#16` `4x2` keybar specification with twin `3x2` pixel pips on `Cmd+K`,
/// `Cmd+N`, and `Cmd+M`, plus `Cmd+U`, `Cmd+Nav`, `Cmd+B`, `Cmd+R`, and `Cmd+/`.
pub const KEYBAR_SPECS: [KeycapSpec; KEYBAR_KEY_COUNT] = [
    KeycapSpec {
        id: KeybarKeyId::CmdK,
        rect_id: "keycap_k",
        label: "⌘K",
        has_double_tap: true,
        row: 0,
        col: 0,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdN,
        rect_id: "keycap_n",
        label: "⌘N",
        has_double_tap: true,
        row: 0,
        col: 1,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdM,
        rect_id: "keycap_m",
        label: "⌘M",
        has_double_tap: true,
        row: 0,
        col: 2,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdU,
        rect_id: "keycap_u",
        label: "⌘U",
        has_double_tap: false,
        row: 0,
        col: 3,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdNav,
        rect_id: "keycap_nav",
        label: "⌘↕",
        has_double_tap: false,
        row: 1,
        col: 0,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdB,
        rect_id: "keycap_b",
        label: "⌘B",
        has_double_tap: false,
        row: 1,
        col: 1,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdR,
        rect_id: "keycap_r",
        label: "⌘R",
        has_double_tap: false,
        row: 1,
        col: 2,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdSlash,
        rect_id: "keycap_slash",
        label: "⌘/",
        has_double_tap: false,
        row: 1,
        col: 3,
    },
];

/// State for the Variant `#16` `288px` Left Rail.
#[derive(Debug, Clone)]
pub struct LeftRailState {
    folders: Vec<FolderGroup>,
    sessions: Vec<SessionItem>,
    active_session_id: String,
    inline_edit: Option<InlineEditState>,
    pub cmd_held: bool,
    pub pressed_key: Option<KeybarKeyId>,
    next_session_seq: u64,
}

impl Default for LeftRailState {
    fn default() -> Self {
        Self::default_seeded()
    }
}

impl LeftRailState {
    /// Seeds the left rail with canonical Variant `#16` folders and `<host> · <workspace>` sessions.
    #[must_use]
    pub fn default_seeded() -> Self {
        Self {
            folders: vec![
                FolderGroup {
                    name: DEFAULT_FOLDER_NAME.into(),
                    collapsed: false,
                },
                FolderGroup {
                    name: "Lab".into(),
                    collapsed: false,
                },
            ],
            sessions: vec![
                SessionItem {
                    id: "mux-dev".into(),
                    name: "owo-mux".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mbp".into(),
                    workspace: "owo-core-v2".into(),
                    agent_type: "claude".into(),
                    status: SessionStatus::Running,
                    link_state: SessionLinkState::Connected,
                    ctx_pct: Some(34),
                },
                SessionItem {
                    id: "spec-ci".into(),
                    name: "owo-spec".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mini".into(),
                    workspace: "owo-spec".into(),
                    agent_type: "agy".into(),
                    status: SessionStatus::NeedsAttention,
                    link_state: SessionLinkState::Connected,
                    ctx_pct: Some(52),
                },
                SessionItem {
                    id: "hw-lab".into(),
                    name: "owo-hardware".into(),
                    folder: "Lab".into(),
                    host: "mbp".into(),
                    workspace: "hw-studio".into(),
                    agent_type: "codex".into(),
                    status: SessionStatus::Idle,
                    link_state: SessionLinkState::Connected,
                    ctx_pct: Some(19),
                },
            ],
            active_session_id: "mux-dev".into(),
            inline_edit: None,
            cmd_held: false,
            pressed_key: None,
            next_session_seq: 1,
        }
    }

    #[must_use]
    pub fn folders(&self) -> &[FolderGroup] {
        &self.folders
    }

    #[must_use]
    pub fn sessions(&self) -> &[SessionItem] {
        &self.sessions
    }

    #[must_use]
    pub fn active_session_id(&self) -> &str {
        &self.active_session_id
    }

    #[must_use]
    pub fn active_session(&self) -> Option<&SessionItem> {
        self.sessions
            .iter()
            .find(|s| s.id == self.active_session_id)
            .or_else(|| self.sessions.first())
    }

    #[must_use]
    pub fn inline_edit(&self) -> Option<&InlineEditState> {
        self.inline_edit.as_ref()
    }

    pub fn select_session(&mut self, id: &str) -> bool {
        if self.sessions.iter().any(|s| s.id == id) {
            self.active_session_id = id.to_owned();
            true
        } else {
            false
        }
    }

    /// Hydrates folders and sessions from live `owo-ptyd` `session_list` projections (Wave 6 `#12`).
    pub fn replace_sessions(
        &mut self,
        folders: Vec<FolderGroup>,
        sessions: Vec<SessionItem>,
        active_id: Option<&str>,
    ) {
        self.folders = folders;
        self.sessions = sessions;
        for s in &mut self.sessions {
            s.folder = ensure_folder_in(&mut self.folders, &s.folder);
        }
        if self.folders.is_empty() {
            self.folders.push(FolderGroup {
                name: DEFAULT_FOLDER_NAME.to_owned(),
                collapsed: false,
            });
        }
        self.inline_edit = None;
        self.active_session_id = active_id
            .filter(|id| self.sessions.iter().any(|s| s.id == *id))
            .map(str::to_owned)
            .or_else(|| self.sessions.first().map(|s| s.id.clone()))
            .unwrap_or_default();
    }

    pub fn cycle_session(&mut self, delta: isize) -> Option<String> {
        if self.sessions.is_empty() {
            return None;
        }
        let len = self.sessions.len() as i128;
        let idx = self
            .sessions
            .iter()
            .position(|s| s.id == self.active_session_id)
            .unwrap_or(0) as i128;
        let next = (idx + i128::from(delta as i64)).rem_euclid(len) as usize;
        self.active_session_id = self.sessions[next].id.clone();
        Some(self.active_session_id.clone())
    }

    /// Creates a new quick shell session (`Cmd+N`) in the target or active session's folder.
    pub fn create_quick_session(&mut self, folder: Option<&str>) -> String {
        let seq = self.next_session_seq;
        self.next_session_seq = self.next_session_seq.saturating_add(1);
        let raw_folder = folder
            .map(str::to_owned)
            .or_else(|| self.active_session().map(|s| s.folder.clone()))
            .unwrap_or_else(|| DEFAULT_FOLDER_NAME.to_owned());
        let target_folder = self.ensure_folder_exists(&raw_folder);
        let id = format!("scratch-{seq}");
        let item = SessionItem {
            id: id.clone(),
            name: id.clone(),
            folder: target_folder,
            host: "mbp".into(),
            workspace: format!("scratch-{seq}"),
            agent_type: "shell".into(),
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            ctx_pct: None,
        };
        self.sessions.push(item);
        self.active_session_id = id.clone();
        id
    }

    /// Removes a session safely (used by `1600ms` hold-to-delete) and updates active selection.
    pub fn delete_session(&mut self, id: &str) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == id) else {
            return false;
        };
        self.sessions.remove(pos);
        if matches!(
            self.inline_edit,
            Some(InlineEditState {
                target: InlineEditTarget::Session { id: ref edit_id },
                ..
            }) if edit_id == id
        ) {
            self.inline_edit = None;
        }
        if self.active_session_id == id {
            self.active_session_id = self
                .sessions
                .get(pos.min(self.sessions.len().saturating_sub(1)))
                .map(|s| s.id.clone())
                .unwrap_or_default();
        }
        true
    }

    /// Creates a new uniquely named folder (`Cmd+Shift+N`), expands it, and enters inline rename.
    pub fn create_folder(&mut self, seed_name: Option<&str>) -> String {
        let base = seed_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("New Folder");
        let mut candidate = base.to_owned();
        let mut suffix = 2u32;
        while self
            .folders
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case(&candidate))
        {
            candidate = format!("{base} {suffix}");
            suffix = suffix.saturating_add(1);
        }
        self.folders.push(FolderGroup {
            name: candidate.clone(),
            collapsed: false,
        });
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Folder {
                original_name: candidate.clone(),
            },
            draft: candidate.clone(),
        });
        candidate
    }

    pub fn toggle_folder_collapsed(&mut self, name: &str) -> bool {
        if let Some(folder) = self.folders.iter_mut().find(|f| f.name == name) {
            folder.collapsed = !folder.collapsed;
            true
        } else {
            false
        }
    }

    /// Safe-ungroup folder deletion: NEVER destroys or orphans child sessions!
    /// Moves any sessions inside `folder_name` to a valid fallback folder (`OwO` if remaining,
    /// else first remaining folder, else creates `Unfiled`).
    pub fn delete_folder_safe(&mut self, folder_name: &str) -> Option<FolderDeleteOutcome> {
        let pos = self.folders.iter().position(|f| f.name == folder_name)?;
        self.folders.remove(pos);

        let moved_session_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.folder == folder_name)
            .map(|s| s.id.clone())
            .collect();

        let fallback_folder = if !moved_session_ids.is_empty() {
            let chosen = if self.folders.iter().any(|f| f.name == DEFAULT_FOLDER_NAME) {
                DEFAULT_FOLDER_NAME.to_owned()
            } else if let Some(first) = self.folders.first() {
                first.name.clone()
            } else {
                let fallback = if folder_name == FALLBACK_UNFILED_FOLDER {
                    DEFAULT_FOLDER_NAME.to_owned()
                } else {
                    FALLBACK_UNFILED_FOLDER.to_owned()
                };
                self.folders.insert(
                    0,
                    FolderGroup {
                        name: fallback.clone(),
                        collapsed: false,
                    },
                );
                fallback
            };
            if let Some(folder) = self.folders.iter_mut().find(|f| f.name == chosen) {
                folder.collapsed = false;
            }
            for sess in &mut self.sessions {
                if sess.folder == folder_name {
                    sess.folder = chosen.clone();
                }
            }
            Some(chosen)
        } else {
            if self.folders.is_empty() {
                self.folders.push(FolderGroup {
                    name: DEFAULT_FOLDER_NAME.to_owned(),
                    collapsed: false,
                });
            }
            None
        };

        if matches!(
            self.inline_edit,
            Some(InlineEditState {
                target: InlineEditTarget::Folder {
                    ref original_name
                },
                ..
            }) if original_name == folder_name
        ) {
            self.inline_edit = None;
        }

        Some(FolderDeleteOutcome {
            deleted_folder: folder_name.to_owned(),
            fallback_folder,
            moved_session_ids,
        })
    }

    pub fn move_session_to_folder(&mut self, session_id: &str, folder_name: &str) -> bool {
        if !self.sessions.iter().any(|s| s.id == session_id) {
            return false;
        }
        let canonical = self.ensure_folder_exists(folder_name);
        if let Some(folder) = self.folders.iter_mut().find(|f| f.name == canonical) {
            folder.collapsed = false;
        }
        if let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            sess.folder = canonical;
            return true;
        }
        false
    }

    pub fn start_rename_session(&mut self, id: &str) -> bool {
        let Some(sess) = self.sessions.iter().find(|s| s.id == id) else {
            return false;
        };
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Session { id: id.to_owned() },
            draft: sess.name.clone(),
        });
        true
    }

    pub fn start_rename_folder(&mut self, name: &str) -> bool {
        if !self.folders.iter().any(|f| f.name == name) {
            return false;
        }
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Folder {
                original_name: name.to_owned(),
            },
            draft: name.to_owned(),
        });
        true
    }

    pub fn set_edit_draft(&mut self, draft: impl Into<String>) {
        if let Some(ref mut edit) = self.inline_edit {
            edit.draft = draft.into();
        }
    }

    pub fn append_edit_text(&mut self, text: &str) {
        if let Some(ref mut edit) = self.inline_edit {
            edit.draft.push_str(text);
        }
    }

    pub fn backspace_edit_text(&mut self) {
        if let Some(ref mut edit) = self.inline_edit {
            edit.draft.pop();
        }
    }

    /// Commits the active inline rename if non-empty and non-colliding; clears inline edit state.
    pub fn commit_inline_edit(&mut self) -> Option<RenameOutcome> {
        let edit = self.inline_edit.take()?;
        let next = edit.draft.trim().to_owned();
        if next.is_empty() {
            return None;
        }
        match edit.target {
            InlineEditTarget::Session { id } => {
                let sess = self.sessions.iter_mut().find(|s| s.id == id)?;
                if sess.name == next {
                    return None;
                }
                let from = std::mem::replace(&mut sess.name, next.clone());
                Some(RenameOutcome::Session { id, from, to: next })
            }
            InlineEditTarget::Folder { original_name } => {
                if original_name == next {
                    return None;
                }
                let collides = self
                    .folders
                    .iter()
                    .any(|f| f.name != original_name && f.name.eq_ignore_ascii_case(&next));
                if collides {
                    return None;
                }
                let folder = self.folders.iter_mut().find(|f| f.name == original_name)?;
                folder.name = next.clone();
                for sess in &mut self.sessions {
                    if sess.folder == original_name {
                        sess.folder = next.clone();
                    }
                }
                Some(RenameOutcome::Folder {
                    from: original_name,
                    to: next,
                })
            }
        }
    }

    pub fn cancel_inline_edit(&mut self) -> bool {
        self.inline_edit.take().is_some()
    }

    fn ensure_folder_exists(&mut self, folder_name: &str) -> String {
        ensure_folder_in(&mut self.folders, folder_name)
    }

    /// Builds canonical Left Rail quads (`92px` status strip, folders, `62px` session tiles,
    /// and `4x2` keybar with twin `3x2` pixel pips on `Cmd+K`, `Cmd+N`, `Cmd+M`).
    #[must_use]
    pub fn build_quads(
        &self,
        left_w: f64,
        top_y: f64,
        content_h: f64,
        theme: &ResolvedTheme,
        auth_open: bool,
        settings_open: bool,
    ) -> Vec<SceneQuad> {
        if !left_w.is_finite()
            || !top_y.is_finite()
            || !content_h.is_finite()
            || left_w <= 0.0
            || content_h <= 0.0
        {
            return Vec::new();
        }
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;
        let frame_border = if is_fun { t.border_px.max(2.0) } else { 1.0 };
        let pad_x = 10.0;
        let inner_w = (left_w - pad_x * 2.0).max(16.0);
        let keybar_h = 7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 6.0;
        let keybar_y = (top_y + content_h - keybar_h - 8.0).max(top_y + STATUS_STRIP_HEIGHT + 8.0);

        let mut quads = vec![
            SceneQuad::new(
                "left_rail",
                "chrome",
                0.0,
                top_y,
                left_w,
                content_h,
                t.panel,
            )
            .with_border(t.border, frame_border)
            .with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha),
            SceneQuad::new(
                "left_rail_border",
                "decoration",
                left_w - 1.0,
                top_y,
                1.0,
                content_h,
                t.border,
            ),
            // Exact 92px Workspace Status Strip (Boring habitat replacement)
            SceneQuad::new(
                "status_strip",
                "status_strip",
                0.0,
                top_y,
                left_w,
                STATUS_STRIP_HEIGHT,
                t.panel_2,
            )
            .with_border(t.border, 2.0),
            SceneQuad::new(
                "status_strip_border",
                "decoration",
                0.0,
                top_y + STATUS_STRIP_HEIGHT - 2.0,
                left_w,
                2.0,
                t.border,
            ),
            // Crisp Boring status strip header & 2x2 telemetry cells
            SceneQuad::new(
                "status_strip_title",
                "decoration",
                12.0,
                top_y + 10.0,
                108.0,
                6.0,
                t.accent,
            ),
            SceneQuad::new(
                "status_strip_badge",
                "decoration",
                left_w - 84.0,
                top_y + 8.0,
                72.0,
                12.0,
                t.surface,
            ),
            SceneQuad::new(
                "status_strip_kv_0",
                "decoration",
                12.0,
                top_y + 30.0,
                (left_w - 32.0) * 0.5,
                16.0,
                t.surface,
            ),
            SceneQuad::new(
                "status_strip_kv_1",
                "decoration",
                20.0 + (left_w - 32.0) * 0.5,
                top_y + 30.0,
                (left_w - 32.0) * 0.5,
                16.0,
                t.surface,
            ),
            SceneQuad::new(
                "status_strip_kv_2",
                "decoration",
                12.0,
                top_y + 52.0,
                (left_w - 32.0) * 0.5,
                16.0,
                t.surface,
            ),
            SceneQuad::new(
                "status_strip_kv_3",
                "decoration",
                20.0 + (left_w - 32.0) * 0.5,
                top_y + 52.0,
                (left_w - 32.0) * 0.5,
                16.0,
                t.surface,
            ),
            SceneQuad::new(
                "status_strip_ok_pip",
                "decoration",
                18.0,
                top_y + 57.0,
                6.0,
                6.0,
                t.ok,
            ),
            SceneQuad::new(
                "status_strip_foot",
                "decoration",
                12.0,
                top_y + 76.0,
                left_w - 24.0,
                6.0,
                t.muted,
            ),
        ];

        // Folders + 62px `<host> · <workspace>` session tiles
        let list_top = top_y + STATUS_STRIP_HEIGHT + 8.0;
        let list_bottom = keybar_y - 6.0;
        let mut cursor_y = list_top;
        let folder_hdr_h = 22.0;

        for folder in &self.folders {
            if cursor_y + folder_hdr_h > list_bottom {
                break;
            }
            let editing_folder = matches!(
                self.inline_edit,
                Some(InlineEditState {
                    target: InlineEditTarget::Folder { ref original_name },
                    ..
                }) if original_name == &folder.name
            );
            quads.push(
                SceneQuad::new(
                    format!("folder_hdr_{}", folder.name),
                    "folder_header",
                    pad_x,
                    cursor_y,
                    inner_w,
                    folder_hdr_h,
                    if editing_folder { t.panel_2 } else { t.surface },
                )
                .with_border(if editing_folder { t.accent } else { t.border }, 1.0),
            );
            quads.push(SceneQuad::new(
                format!("folder_del_{}", folder.name),
                "folder_delete",
                pad_x + inner_w - 18.0,
                cursor_y + 3.0,
                16.0,
                16.0,
                t.border,
            ));
            cursor_y += folder_hdr_h + 6.0;

            if folder.collapsed {
                continue;
            }

            for sess in self.sessions.iter().filter(|s| s.folder == folder.name) {
                if cursor_y + SESSION_TILE_HEIGHT > list_bottom {
                    break;
                }
                let is_active = sess.id == self.active_session_id;
                let tile_bg = if is_active { t.panel } else { t.panel_2 };
                quads.push(
                    SceneQuad::new(
                        format!("session_tile_{}", sess.id),
                        "session_tile",
                        pad_x,
                        cursor_y,
                        inner_w,
                        SESSION_TILE_HEIGHT,
                        tile_bg,
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0),
                );
                if is_active {
                    quads.push(SceneQuad::new(
                        format!("session_active_bar_{}", sess.id),
                        "decoration",
                        pad_x,
                        cursor_y,
                        3.0,
                        SESSION_TILE_HEIGHT,
                        t.accent,
                    ));
                }
                // 38x38 Boring monogram avatar frame (zero Fun sprite)
                quads.push(
                    SceneQuad::new(
                        format!("session_mono_{}", sess.id),
                        "decoration",
                        pad_x + 8.0,
                        cursor_y + 12.0,
                        38.0,
                        38.0,
                        t.surface,
                    )
                    .with_border(t.border, 1.0),
                );
                // Status pip
                quads.push(SceneQuad::new(
                    format!("session_pip_{}", sess.id),
                    "decoration",
                    pad_x + 54.0,
                    cursor_y + 16.0,
                    7.0,
                    7.0,
                    sess.status.pip_color(theme),
                ));
                // Session name bar (or inline rename highlight)
                let editing_sess = matches!(
                    self.inline_edit,
                    Some(InlineEditState {
                        target: InlineEditTarget::Session { ref id },
                        ..
                    }) if id == &sess.id
                );
                quads.push(SceneQuad::new(
                    format!("session_name_{}", sess.id),
                    "decoration",
                    pad_x + 66.0,
                    cursor_y + 16.0,
                    (inner_w - 94.0).max(24.0),
                    7.0,
                    if editing_sess { t.accent } else { t.text },
                ));
                // `<host> · <workspace>` subtitle bar
                quads.push(SceneQuad::new(
                    format!("session_addr_{}", sess.id),
                    "decoration",
                    pad_x + 54.0,
                    cursor_y + 34.0,
                    (inner_w - 82.0).max(24.0),
                    6.0,
                    t.muted,
                ));
                // Close / hold-to-delete button
                quads.push(SceneQuad::new(
                    format!("session_close_{}", sess.id),
                    "session_close",
                    pad_x + inner_w - 22.0,
                    cursor_y + 22.0,
                    16.0,
                    16.0,
                    t.border,
                ));
                cursor_y += SESSION_TILE_HEIGHT + 7.0;
            }
        }

        // Consolidated 4x2 Keybar
        quads.push(
            SceneQuad::new(
                "keybar", "keybar", pad_x, keybar_y, inner_w, keybar_h, t.chrome,
            )
            .with_border(t.border, 1.0),
        );
        quads.push(SceneQuad::new(
            "keybar_top_border",
            "decoration",
            pad_x,
            keybar_y,
            inner_w,
            1.0,
            t.border,
        ));

        let cell_w = ((inner_w - 12.0 - KEYCAP_GAP * (KEYBAR_COLS as f64 - 1.0))
            / (KEYBAR_COLS as f64))
            .max(12.0);
        for spec in KEYBAR_SPECS {
            let kx = pad_x + 6.0 + (spec.col as f64) * (cell_w + KEYCAP_GAP);
            let ky = keybar_y + 7.0 + (spec.row as f64) * (KEYCAP_HEIGHT + KEYCAP_GAP);
            let is_pressed = self.pressed_key == Some(spec.id)
                || (spec.id == KeybarKeyId::CmdU && auth_open)
                || (spec.id == KeybarKeyId::CmdSlash && settings_open);
            let bg = if is_pressed { t.accent } else { t.panel_2 };
            let fg = if is_pressed { t.bg } else { t.text };
            let cap_border = if is_pressed || self.cmd_held {
                t.accent
            } else {
                t.border
            };
            quads.push(
                SceneQuad::new(spec.rect_id, "keycap", kx, ky, cell_w, KEYCAP_HEIGHT, bg)
                    .with_border(cap_border, 1.5),
            );
            quads.push(SceneQuad::new(
                format!("{}_glyph", spec.rect_id),
                "decoration",
                kx + (cell_w * 0.25),
                ky + 9.0,
                (cell_w * 0.5).max(8.0),
                6.0,
                fg,
            ));
            // Twin 3x2 pixel pips top-right on double-tap keys (Cmd+K, Cmd+N, Cmd+M)
            if spec.has_double_tap {
                let pip_color = if is_pressed { t.bg } else { t.accent };
                let pip0_x = kx + cell_w - 3.0 - TWIN_PIP_WIDTH;
                let pip1_x = pip0_x - TWIN_PIP_STEP_X;
                let pip_y = ky + 3.0;
                quads.push(SceneQuad::new(
                    format!("{}_pip_0", spec.rect_id),
                    "double_tap_pip",
                    pip0_x,
                    pip_y,
                    TWIN_PIP_WIDTH,
                    TWIN_PIP_HEIGHT,
                    pip_color,
                ));
                quads.push(SceneQuad::new(
                    format!("{}_pip_1", spec.rect_id),
                    "double_tap_pip",
                    pip1_x,
                    pip_y,
                    TWIN_PIP_WIDTH,
                    TWIN_PIP_HEIGHT,
                    pip_color,
                ));
            }
        }

        quads
    }

    /// Appends Variant `#16` `288px` Left Rail quads, sprites, `0xProto` texts, and hit rects.
    #[expect(
        clippy::too_many_arguments,
        reason = "Public Variant #16 left rail scene-builder signature fixed by ticket #62"
    )]
    pub fn append_left_rail_scene(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        theme: &ResolvedTheme,
        display_mode: DisplayMode,
        buddy_installed: bool,
        pack_rev: u64,
        buddy_sprite: Option<&SceneSprite>,
        cmd_held: bool,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return;
        }
        let effective_mode = resolve_display_mode(display_mode, buddy_installed);
        let is_fun = effective_mode == DisplayMode::Fun;
        let t = &theme.tokens;
        let frame_border = if is_fun { 2.0 } else { 1.0 };
        let (sdx, sdy, sa) = if is_fun {
            (4.0, 4.0, t.shadow_alpha.max(140))
        } else {
            (0.0, 2.0, t.shadow_alpha)
        };

        scene.push_quad(
            SceneQuad::new("left_rail", "chrome", x, y, width, height, t.panel)
                .with_border(if is_fun { t.border_hi } else { t.border }, frame_border)
                .with_shadow(sdx, sdy, sa),
        );

        let pad = 10.0;
        let gap = 8.0;
        let inner_w = (width - pad * 2.0).max(32.0);
        let stage_x = x + pad;
        let stage_y = y + pad;

        if is_fun {
            self.append_habitat_diorama(
                stage_x,
                stage_y,
                inner_w,
                STATUS_STRIP_HEIGHT,
                theme,
                buddy_sprite,
                scene,
                hit_rects,
            );
        } else {
            append_workspace_status_strip(
                stage_x,
                stage_y,
                inner_w,
                STATUS_STRIP_HEIGHT,
                theme,
                buddy_installed,
                pack_rev,
                scene,
                hit_rects,
            );
        }

        let keybar_h = (7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 5.0)
            .min((height - pad * 2.0).max(24.0));
        let keybar_y = (y + height - pad - keybar_h).max(y + pad);
        let list_top = stage_y + STATUS_STRIP_HEIGHT + gap;
        let list_bottom = keybar_y - gap;

        self.append_folders_and_sessions(
            stage_x,
            list_top,
            inner_w,
            list_bottom,
            theme,
            effective_mode,
            buddy_sprite,
            scene,
            hit_rects,
        );

        self.append_keybar(
            stage_x, keybar_y, inner_w, keybar_h, theme, cmd_held, scene, hit_rects,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Habitat diorama helper requires stage bounds, theme, sprite, and output buffers"
    )]
    fn append_habitat_diorama(
        &self,
        sx: f64,
        sy: f64,
        sw: f64,
        sh: f64,
        theme: &ResolvedTheme,
        buddy_sprite: Option<&SceneSprite>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        scene.push_quad(
            SceneQuad::new("habitat_stage", "habitat", sx, sy, sw, sh, t.bg)
                .with_border(t.border_hi, 2.0),
        );

        let ground_h = 20.0;
        let sky_h = (sh - ground_h - 4.0).max(12.0);
        let band_h = (sky_h / 3.0).ceil();
        let band_colors = [
            blend_rgb(t.bg, t.surface, 0.35),
            blend_rgb(t.surface, t.panel, 0.65),
            blend_rgb(t.panel, t.accent, 0.16),
        ];
        for (idx, color) in band_colors.iter().enumerate() {
            let by = sy + 2.0 + (idx as f64) * band_h;
            let remaining = (sy + 2.0 + sky_h - by).max(0.0);
            let h = band_h.min(remaining);
            if h > 0.0 {
                scene.push_quad(SceneQuad::new(
                    format!("habitat_sky_{idx}"),
                    "decoration",
                    sx + 2.0,
                    by,
                    (sw - 4.0).max(1.0),
                    h,
                    *color,
                ));
            }
        }

        // 20px ground strip with crisp biome border line
        let ground_y = sy + sh - 2.0 - ground_h;
        scene.push_quad(SceneQuad::new(
            "habitat_ground",
            "decoration",
            sx + 2.0,
            ground_y,
            (sw - 4.0).max(1.0),
            ground_h,
            t.panel_2,
        ));
        scene.push_quad(SceneQuad::new(
            "habitat_ground_line",
            "decoration",
            sx + 2.0,
            ground_y,
            (sw - 4.0).max(1.0),
            2.0,
            t.border,
        ));

        // Left & right 32x40 prop accent markers
        let prop_y = sy + sh - 16.0 - 40.0;
        scene.push_quad(
            SceneQuad::new(
                "habitat_prop_left",
                "decoration",
                sx + 8.0,
                prop_y,
                32.0,
                40.0,
                t.panel,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_quad(SceneQuad::new(
            "habitat_prop_left_accent",
            "decoration",
            sx + 16.0,
            prop_y + 8.0,
            16.0,
            12.0,
            t.accent_2,
        ));
        let right_prop_x = sx + sw - 40.0;
        scene.push_quad(
            SceneQuad::new(
                "habitat_prop_right",
                "decoration",
                right_prop_x,
                prop_y,
                32.0,
                40.0,
                t.panel,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_quad(SceneQuad::new(
            "habitat_prop_right_accent",
            "decoration",
            right_prop_x + 8.0,
            prop_y + 8.0,
            16.0,
            12.0,
            t.accent,
        ));

        // Centered 40x40 real buddy sprite + crisp 22x4 ground shadow underneath
        let buddy_x = sx + ((sw - 40.0) * 0.5).floor();
        let buddy_y = sy + sh - 14.0 - 40.0;
        scene.push_quad(SceneQuad::new(
            "habitat_buddy_shadow",
            "decoration",
            buddy_x + 9.0,
            sy + sh - 15.0,
            22.0,
            4.0,
            ColorRgba::rgba(0, 0, 0, 140),
        ));
        if let Some(sprite) = buddy_sprite {
            scene.push_sprite(SceneSprite {
                id: "habitat_buddy_sprite".into(),
                x: buddy_x,
                y: buddy_y,
                width: 40.0,
                height: 40.0,
                tex_w: sprite.tex_w,
                tex_h: sprite.tex_h,
                flip_x: sprite.flip_x,
                rgba_pixels: sprite.rgba_pixels.clone(),
                z_layer: crate::render_target::Z_PANEL,
            });
        } else {
            scene.push_quad(
                SceneQuad::new(
                    "habitat_buddy_fallback",
                    "decoration",
                    buddy_x,
                    buddy_y,
                    40.0,
                    40.0,
                    t.panel_2,
                )
                .with_border(t.accent, 1.0),
            );
        }

        // Top thought-bubble button (`habitat_bubble`)
        let alert_sess = self
            .sessions
            .iter()
            .find(|s| s.status == SessionStatus::NeedsAttention);
        let bubble_text = match alert_sess {
            Some(sess) => format!("{} needs you!", sess.name),
            None => "Ready to ship!".to_owned(),
        };
        let bubble_w = 152.0_f64.min((sw - 16.0).max(48.0));
        let bubble_h = 18.0;
        let bubble_x = sx + ((sw - bubble_w) * 0.5).floor();
        let bubble_y = sy + 6.0;
        scene.push_quad(
            SceneQuad::new(
                "habitat_bubble",
                "button",
                bubble_x,
                bubble_y,
                bubble_w,
                bubble_h,
                t.chrome,
            )
            .with_border(
                if alert_sess.is_some() {
                    t.warn
                } else {
                    t.border_hi
                },
                1.0,
            )
            .with_shadow(2.0, 2.0, 140),
        );
        push_text(
            scene,
            "habitat_bubble_text",
            bubble_x + 4.0,
            bubble_y + 2.0,
            bubble_w - 8.0,
            14.0,
            bubble_text,
            9.0,
            true,
            if alert_sess.is_some() { t.warn } else { t.text },
            TextAlign::Center,
        );
        push_hit(
            hit_rects,
            "habitat_bubble",
            "button",
            bubble_x,
            bubble_y,
            bubble_w,
            bubble_h,
        );
        push_hit(hit_rects, "habitat_stage", "habitat", sx, sy, sw, sh);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Folder and session card renderer takes bounds, mode, sprite, and output buffers"
    )]
    fn append_folders_and_sessions(
        &self,
        lx: f64,
        list_top: f64,
        inner_w: f64,
        list_bottom: f64,
        theme: &ResolvedTheme,
        effective_mode: DisplayMode,
        buddy_sprite: Option<&SceneSprite>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_fun = effective_mode == DisplayMode::Fun;
        let mut cursor_y = list_top;
        let folder_hdr_h = 24.0;

        for folder in &self.folders {
            if cursor_y + folder_hdr_h > list_bottom {
                break;
            }
            let editing_folder = matches!(
                self.inline_edit,
                Some(InlineEditState {
                    target: InlineEditTarget::Folder { ref original_name },
                    ..
                }) if original_name == &folder.name
            );
            let folder_sessions: Vec<&SessionItem> = self
                .sessions
                .iter()
                .filter(|s| s.folder == folder.name)
                .collect();
            let hdr_id = format!("folder_hdr_{}", folder.name);
            scene.push_quad(
                SceneQuad::new(
                    &hdr_id,
                    "folder_header",
                    lx,
                    cursor_y,
                    inner_w,
                    folder_hdr_h,
                    if editing_folder { t.panel_2 } else { t.surface },
                )
                .with_border(if editing_folder { t.accent } else { t.border }, 1.0),
            );
            push_text(
                scene,
                format!("{hdr_id}_chev"),
                lx + 6.0,
                cursor_y + 4.0,
                12.0,
                16.0,
                if folder.collapsed { "▸" } else { "▾" },
                10.0,
                true,
                t.muted,
                TextAlign::Left,
            );
            let title_text = match self.inline_edit {
                Some(InlineEditState {
                    target: InlineEditTarget::Folder { ref original_name },
                    ref draft,
                }) if original_name == &folder.name => draft.to_uppercase(),
                _ => folder.name.to_uppercase(),
            };
            push_text(
                scene,
                format!("{hdr_id}_title"),
                lx + 20.0,
                cursor_y + 4.0,
                (inner_w - 72.0).max(24.0),
                16.0,
                title_text,
                10.0,
                true,
                if editing_folder { t.text } else { t.muted },
                TextAlign::Left,
            );

            let badge_x = lx + inner_w - 46.0;
            scene.push_quad(
                SceneQuad::new(
                    format!("{hdr_id}_cnt_box"),
                    "decoration",
                    badge_x,
                    cursor_y + 4.0,
                    20.0,
                    16.0,
                    t.bg,
                )
                .with_border(t.border, 1.0),
            );
            push_text(
                scene,
                format!("{hdr_id}_cnt"),
                badge_x,
                cursor_y + 5.0,
                20.0,
                14.0,
                format!("{}", folder_sessions.len()),
                9.0,
                true,
                t.muted,
                TextAlign::Center,
            );

            let can_delete_folder = self.folders.len() > 1 || !folder_sessions.is_empty();
            let hdr_hit_w = if can_delete_folder {
                (inner_w - 24.0).max(16.0)
            } else {
                inner_w
            };
            push_hit(
                hit_rects,
                hdr_id,
                "folder_header",
                lx,
                cursor_y,
                hdr_hit_w,
                folder_hdr_h,
            );
            if can_delete_folder {
                let del_id = format!("folder_delete_{}", folder.name);
                let del_x = lx + inner_w - 20.0;
                scene.push_quad(
                    SceneQuad::new(
                        &del_id,
                        "folder_delete",
                        del_x,
                        cursor_y + 4.0,
                        16.0,
                        16.0,
                        t.panel_2,
                    )
                    .with_border(t.border, 1.0),
                );
                push_text(
                    scene,
                    format!("{del_id}_x"),
                    del_x,
                    cursor_y + 4.0,
                    16.0,
                    15.0,
                    "×",
                    10.0,
                    true,
                    t.muted,
                    TextAlign::Center,
                );
                push_hit(
                    hit_rects,
                    del_id,
                    "folder_delete",
                    del_x,
                    cursor_y + 4.0,
                    16.0,
                    16.0,
                );
            }

            cursor_y += folder_hdr_h + 6.0;
            if folder.collapsed {
                continue;
            }

            for sess in folder_sessions {
                if cursor_y + SESSION_TILE_HEIGHT > list_bottom {
                    break;
                }
                let is_active = sess.id == self.active_session_id;
                let tile_id = format!("session_tile_{}", sess.id);
                scene.push_quad(
                    SceneQuad::new(
                        &tile_id,
                        "session_tile",
                        lx,
                        cursor_y,
                        inner_w,
                        SESSION_TILE_HEIGHT,
                        if is_active { t.panel_2 } else { t.surface },
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0),
                );
                if is_active {
                    scene.push_quad(SceneQuad::new(
                        format!("session_active_bar_{}", sess.id),
                        "decoration",
                        lx,
                        cursor_y,
                        3.0,
                        SESSION_TILE_HEIGHT,
                        t.accent,
                    ));
                }

                // 38x38 avatar box (32x32 real buddy sprite in Fun; 3-char uppercase monogram in Boring)
                let av_x = lx + 8.0;
                let av_y = cursor_y + 12.0;
                scene.push_quad(
                    SceneQuad::new(
                        format!("session_avatar_{}", sess.id),
                        "decoration",
                        av_x,
                        av_y,
                        38.0,
                        38.0,
                        t.panel,
                    )
                    .with_border(t.border, 1.0),
                );
                match (is_fun, buddy_sprite) {
                    (true, Some(sprite)) => {
                        scene.push_sprite(SceneSprite {
                            id: format!("session_sprite_{}", sess.id),
                            x: av_x + 3.0,
                            y: av_y + 3.0,
                            width: 32.0,
                            height: 32.0,
                            tex_w: sprite.tex_w,
                            tex_h: sprite.tex_h,
                            flip_x: sprite.flip_x,
                            rgba_pixels: sprite.rgba_pixels.clone(),
                            z_layer: crate::render_target::Z_PANEL,
                        });
                    }
                    _ => {
                        push_text(
                            scene,
                            format!("session_mono_{}", sess.id),
                            av_x,
                            av_y + 11.0,
                            38.0,
                            16.0,
                            sess.monogram(),
                            10.0,
                            true,
                            t.accent,
                            TextAlign::Center,
                        );
                    }
                }

                // 9x9 status LED pip
                scene.push_quad(SceneQuad::new(
                    format!("session_pip_{}", sess.id),
                    "decoration",
                    lx + 54.0,
                    cursor_y + 15.0,
                    9.0,
                    9.0,
                    sess.status.pip_color(theme),
                ));

                // Bold 11px session title
                let editing_sess = matches!(
                    self.inline_edit,
                    Some(InlineEditState {
                        target: InlineEditTarget::Session { ref id },
                        ..
                    }) if id == &sess.id
                );
                let sess_title = match self.inline_edit {
                    Some(InlineEditState {
                        target: InlineEditTarget::Session { ref id },
                        ref draft,
                    }) if id == &sess.id => draft.as_str(),
                    _ => sess.name.as_str(),
                };
                let link_badge_w = if sess.link_state == SessionLinkState::Connected {
                    0.0
                } else {
                    46.0
                };
                push_text(
                    scene,
                    format!("session_title_{}", sess.id),
                    lx + 68.0,
                    cursor_y + 11.0,
                    (inner_w - 102.0 - link_badge_w).max(24.0),
                    16.0,
                    sess_title,
                    11.0,
                    true,
                    if editing_sess { t.accent } else { t.text },
                    TextAlign::Left,
                );

                // Optional link-state badge
                if sess.link_state != SessionLinkState::Connected {
                    let badge_lbl = match sess.link_state {
                        SessionLinkState::Reconnecting => "RECONN",
                        SessionLinkState::Disconnected => "OFFLINE",
                        SessionLinkState::Connected => "",
                    };
                    let lbx = lx + inner_w - 32.0 - link_badge_w;
                    scene.push_quad(
                        SceneQuad::new(
                            format!("session_link_{}", sess.id),
                            "decoration",
                            lbx,
                            cursor_y + 12.0,
                            42.0,
                            14.0,
                            t.bg,
                        )
                        .with_border(t.warn, 1.0),
                    );
                    push_text(
                        scene,
                        format!("session_link_text_{}", sess.id),
                        lbx,
                        cursor_y + 12.0,
                        42.0,
                        13.0,
                        badge_lbl,
                        8.0,
                        true,
                        t.warn,
                        TextAlign::Center,
                    );
                }

                // 10px muted `<host> · <workspace>` subtitle
                push_text(
                    scene,
                    format!("session_addr_{}", sess.id),
                    lx + 54.0,
                    cursor_y + 34.0,
                    (inner_w - 86.0).max(24.0),
                    15.0,
                    sess.address_label(),
                    10.0,
                    false,
                    t.muted,
                    TextAlign::Left,
                );

                // 22x22 `×` close button (`session_close_<id>`)
                let close_id = format!("session_close_{}", sess.id);
                let close_x = lx + inner_w - 28.0;
                let close_y = cursor_y + 20.0;
                scene.push_quad(
                    SceneQuad::new(
                        &close_id,
                        "session_close",
                        close_x,
                        close_y,
                        22.0,
                        22.0,
                        t.panel,
                    )
                    .with_border(t.border, 1.0),
                );
                push_text(
                    scene,
                    format!("{close_id}_x"),
                    close_x,
                    close_y + 3.0,
                    22.0,
                    16.0,
                    "×",
                    10.0,
                    true,
                    t.muted,
                    TextAlign::Center,
                );
                push_hit(
                    hit_rects,
                    tile_id,
                    "session_tile",
                    lx,
                    cursor_y,
                    inner_w - 30.0,
                    SESSION_TILE_HEIGHT,
                );
                push_hit(
                    hit_rects,
                    close_id,
                    "session_close",
                    close_x,
                    close_y,
                    22.0,
                    22.0,
                );

                cursor_y += SESSION_TILE_HEIGHT + 7.0;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "4x2 keybar renderer requires container bounds, theme, cmd_held state, and outputs"
    )]
    fn append_keybar(
        &self,
        kx_base: f64,
        ky_base: f64,
        inner_w: f64,
        keybar_h: f64,
        theme: &ResolvedTheme,
        cmd_held: bool,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        scene.push_quad(
            SceneQuad::new(
                "keybar", "keybar", kx_base, ky_base, inner_w, keybar_h, t.chrome,
            )
            .with_border(t.border, 1.0),
        );

        let cell_w = ((inner_w - 12.0 - KEYCAP_GAP * (KEYBAR_COLS as f64 - 1.0))
            / (KEYBAR_COLS as f64))
            .max(8.0);
        let cmd_active = cmd_held || self.cmd_held;

        for spec in KEYBAR_SPECS {
            let kx = kx_base + 6.0 + (spec.col as f64) * (cell_w + KEYCAP_GAP);
            let ky = ky_base + 7.0 + (spec.row as f64) * (KEYCAP_HEIGHT + KEYCAP_GAP);
            let is_pressed = self.pressed_key == Some(spec.id);
            let bg = if is_pressed { t.accent } else { t.panel_2 };
            let fg = if is_pressed {
                t.bg
            } else if cmd_active {
                t.text
            } else {
                t.muted
            };
            let border = if is_pressed || cmd_active {
                t.accent
            } else {
                t.border
            };

            let mut cap = SceneQuad::new(spec.rect_id, "keycap", kx, ky, cell_w, KEYCAP_HEIGHT, bg)
                .with_border(border, 1.5);
            if !is_pressed {
                cap = cap.with_shadow(0.0, 2.0, 90);
            }
            scene.push_quad(cap);
            push_text(
                scene,
                format!("{}_label", spec.rect_id),
                kx,
                ky + 4.0,
                cell_w,
                16.0,
                spec.label,
                10.0,
                true,
                fg,
                TextAlign::Center,
            );

            if spec.has_double_tap {
                let pip_color = if is_pressed { t.bg } else { t.accent };
                let pip0_x = kx + cell_w - 3.0 - TWIN_PIP_WIDTH;
                let pip1_x = pip0_x - TWIN_PIP_STEP_X;
                let pip_y = ky + 3.0;
                scene.push_quad(SceneQuad::new(
                    format!("{}_pip_0", spec.rect_id),
                    "double_tap_pip",
                    pip0_x,
                    pip_y,
                    TWIN_PIP_WIDTH,
                    TWIN_PIP_HEIGHT,
                    pip_color,
                ));
                scene.push_quad(SceneQuad::new(
                    format!("{}_pip_1", spec.rect_id),
                    "double_tap_pip",
                    pip1_x,
                    pip_y,
                    TWIN_PIP_WIDTH,
                    TWIN_PIP_HEIGHT,
                    pip_color,
                ));
            }
            push_hit(
                hit_rects,
                spec.rect_id,
                "keycap",
                kx,
                ky,
                cell_w,
                KEYCAP_HEIGHT,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Boring status strip helper takes bounds, theme, gate flags, and output buffers"
)]
fn append_workspace_status_strip(
    sx: f64,
    sy: f64,
    sw: f64,
    sh: f64,
    theme: &ResolvedTheme,
    buddy_installed: bool,
    pack_rev: u64,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let t = &theme.tokens;
    scene.push_quad(
        SceneQuad::new("habitat_stage", "status_strip", sx, sy, sw, sh, t.panel_2)
            .with_border(t.border, 2.0),
    );
    let lx = sx + 10.0;
    let iw = (sw - 20.0).max(32.0);
    let pill_w = 80.0_f64.min((iw * 0.45).max(20.0));
    push_text(
        scene,
        "status_strip_title",
        lx,
        sy + 7.0,
        (iw - pill_w - 4.0).max(12.0),
        14.0,
        "WORKSPACE STATUS",
        10.0,
        true,
        t.accent,
        TextAlign::Left,
    );
    scene.push_quad(
        SceneQuad::new(
            "status_strip_palette_pill",
            "decoration",
            lx + iw - pill_w,
            sy + 6.0,
            pill_w,
            15.0,
            t.surface,
        )
        .with_border(t.border, 1.0),
    );
    push_text(
        scene,
        "status_strip_palette_label",
        lx + iw - pill_w + 2.0,
        sy + 7.0,
        pill_w - 4.0,
        13.0,
        &theme.label,
        8.5,
        true,
        t.text,
        TextAlign::Center,
    );

    // 2x2 KV grid
    let col_w = ((iw - 8.0) * 0.5).max(32.0);
    let kv = [
        ("Host: local".to_owned(), t.text, 0usize, 0usize),
        (format!("Mode: {}", theme.palette_id), t.text, 1, 0),
        ("owod: 0.0% idle".to_owned(), t.ok, 0, 1),
        ("buddyd: 0 MB".to_owned(), t.text, 1, 1),
    ];
    for (idx, (label, color, col, row)) in kv.into_iter().enumerate() {
        let kx = lx + (col as f64) * (col_w + 8.0);
        let ky = sy + 26.0 + (row as f64) * 19.0;
        scene.push_quad(
            SceneQuad::new(
                format!("status_strip_kv_{idx}"),
                "decoration",
                kx,
                ky,
                col_w,
                16.0,
                t.surface,
            )
            .with_border(t.border, 1.0),
        );
        push_text(
            scene,
            format!("status_strip_kv_text_{idx}"),
            kx + 4.0,
            ky + 2.0,
            col_w - 8.0,
            12.0,
            label,
            8.5,
            false,
            color,
            TextAlign::Left,
        );
    }

    // Footer: "owo-buddy: parked|uninstalled" + "rev #N"
    let foot_y = sy + sh - 21.0;
    scene.push_quad(SceneQuad::new(
        "status_strip_foot_div",
        "decoration",
        lx,
        foot_y,
        iw,
        1.0,
        t.border,
    ));
    let buddy_text = if buddy_installed {
        "owo-buddy: parked"
    } else {
        "owo-buddy: uninstalled"
    };
    push_text(
        scene,
        "status_strip_foot_left",
        lx,
        foot_y + 4.0,
        iw * 0.65,
        13.0,
        buddy_text,
        8.5,
        false,
        t.muted,
        TextAlign::Left,
    );
    push_text(
        scene,
        "status_strip_foot_right",
        lx + iw * 0.5,
        foot_y + 4.0,
        iw * 0.5,
        13.0,
        format!("rev #{pack_rev}"),
        8.5,
        false,
        t.muted,
        TextAlign::Right,
    );
    push_hit(hit_rects, "habitat_stage", "status_strip", sx, sy, sw, sh);
}

fn blend_rgb(a: ColorRgba, b: ColorRgba, t: f64) -> ColorRgba {
    let clamped = t.clamp(0.0, 1.0);
    let inv = 1.0 - clamped;
    ColorRgba::rgb(
        (f64::from(a.r) * inv + f64::from(b.r) * clamped).round() as u8,
        (f64::from(a.g) * inv + f64::from(b.g) * clamped).round() as u8,
        (f64::from(a.b) * inv + f64::from(b.b) * clamped).round() as u8,
    )
}

fn push_hit(
    hit_rects: &mut Vec<LayoutRect>,
    id: impl Into<String>,
    kind: &str,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) {
    hit_rects.push(LayoutRect {
        id: id.into(),
        x,
        y,
        width,
        height,
        kind: Some(kind.to_owned()),
        extra: serde_json::Map::new(),
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "Text primitive helper packs explicit SceneText geometry and style fields"
)]
fn push_text(
    scene: &mut RenderScene,
    id: impl Into<String>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    text: impl Into<String>,
    font_size: f64,
    bold: bool,
    color: ColorRgba,
    align: TextAlign,
) {
    scene.push_text(SceneText {
        id: id.into(),
        x,
        y,
        width,
        height,
        text: text.into(),
        font_size,
        bold,
        color,
        align,
        z_layer: crate::render_target::Z_PANEL,
    });
}

fn ensure_folder_in(folders: &mut Vec<FolderGroup>, folder_name: &str) -> String {
    let trimmed = folder_name.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_FOLDER_NAME
    } else {
        trimmed
    };
    if let Some(existing) = folders.iter().find(|f| f.name.eq_ignore_ascii_case(target)) {
        return existing.name.clone();
    }
    let owned = target.to_owned();
    folders.push(FolderGroup {
        name: owned.clone(),
        collapsed: false,
    });
    owned
}
