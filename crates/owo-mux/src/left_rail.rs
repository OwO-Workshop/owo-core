//! Variant `#16` Left Rail: `92px` status strip, `62px` `<host> · <workspace>` tiles,
//! inline session/folder rename, `Cmd+Shift+N` new folder, safe-ungroup folder delete,
//! and consolidated `4x2` keybar with twin `3x2` pixel pips (`OwO-Workshop/owo-core-v2#10`).

use serde::{Deserialize, Serialize};

use crate::headless::{SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT};
use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, SceneQuad};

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
        let t = &theme.tokens;
        let pad_x = 10.0;
        let inner_w = (left_w - pad_x * 2.0).max(16.0);
        let keybar_h = 7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 6.0;
        let keybar_y = (top_y + content_h - keybar_h - 8.0).max(top_y + STATUS_STRIP_HEIGHT + 8.0);

        let mut quads = vec![
            SceneQuad::new("left_rail", "chrome", 0.0, top_y, left_w, content_h, t.panel),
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
            ),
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
            quads.push(SceneQuad::new(
                format!("folder_hdr_{}", folder.name),
                "folder_header",
                pad_x,
                cursor_y,
                inner_w,
                folder_hdr_h,
                if editing_folder { t.panel_2 } else { t.surface },
            ));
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
                quads.push(SceneQuad::new(
                    format!("session_tile_{}", sess.id),
                    "session_tile",
                    pad_x,
                    cursor_y,
                    inner_w,
                    SESSION_TILE_HEIGHT,
                    tile_bg,
                ));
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
                quads.push(SceneQuad::new(
                    format!("session_mono_{}", sess.id),
                    "decoration",
                    pad_x + 8.0,
                    cursor_y + 12.0,
                    38.0,
                    38.0,
                    t.surface,
                ));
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
        quads.push(SceneQuad::new(
            "keybar",
            "keybar",
            pad_x,
            keybar_y,
            inner_w,
            keybar_h,
            t.chrome,
        ));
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
            quads.push(SceneQuad::new(
                spec.rect_id,
                "keycap",
                kx,
                ky,
                cell_w,
                KEYCAP_HEIGHT,
                bg,
            ));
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
