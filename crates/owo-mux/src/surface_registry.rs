//! Deep polymorphic session-surface registry for OwO Mux.
//!
//! Owns `Terminal`, `ShmCamera`, and `DockedStage` lifecycles so a new surface
//! registers here instead of branching across shell, rail, ledger, and runtime.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use owo_ctl::{LayoutRect, MAX_STATE_PAYLOAD_BYTES};
use serde_json::{Map, Value};

use crate::external_view::{
    append_external_center_scene, ExternalAppViewState, MAX_EXTERNAL_VIEWS, OSRS_SESSION_STATE_KEY,
};
use crate::left_rail::{external_app_monogram, SessionKind, SessionLinkState, SessionStatus};
use crate::palette::ResolvedTheme;
use crate::print_view::{
    append_print_center_scene, extract_print_device_id, PrintAmsSlot, PrintViewState,
    MAX_PRINT_VIEWS, PRINT_SESSION_ID_PREFIX, PRINT_STATE_MAX_BYTES,
};
use crate::render_target::{Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL};
use crate::terminal_surface::main_frame_rect;

/// Maximum simultaneous views tracked for one registered surface adapter.
pub const MAX_SURFACE_VIEWS: usize = 32;

/// Kind of a live session surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceKind {
    Terminal,
    ShmCamera,
    DockedStage,
    Registered(String),
}

/// Capabilities a surface advertises to shell, rail, and contextual agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceCapabilities {
    pub accepts_pty_input: bool,
    pub docks_stage: bool,
    pub provides_context: bool,
}

impl SurfaceCapabilities {
    #[must_use]
    pub const fn terminal() -> Self {
        Self {
            accepts_pty_input: true,
            docks_stage: false,
            provides_context: false,
        }
    }

    #[must_use]
    pub const fn read_only_context() -> Self {
        Self {
            accepts_pty_input: false,
            docks_stage: false,
            provides_context: true,
        }
    }

    #[must_use]
    pub const fn docked_stage() -> Self {
        Self {
            accepts_pty_input: false,
            docks_stage: true,
            provides_context: false,
        }
    }
}

/// Generic left-rail tile projection produced by a registered surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceTileProjection {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub host: String,
    pub agent_type: String,
    pub kind: SessionKind,
    pub status: SessionStatus,
    pub link_state: SessionLinkState,
    pub disconnected: bool,
    pub monogram: String,
}

/// Surface-agnostic contextual right-panel descriptor.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceContextDescriptor {
    pub key: String,
    pub title: String,
    pub badge: String,
    pub status_summary: String,
    pub temps_line: Option<String>,
    pub tool_hints: Vec<String>,
    pub device_id: String,
    pub ams_slots: Vec<PrintAmsSlot>,
}

/// Dock target for a focused `DockedStage` surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockedStageTarget {
    pub session_id: String,
    pub service_id: String,
    pub pid: Option<u32>,
}

/// Center-pane dispatch chosen by the registry for the active session.
#[derive(Debug, Clone, PartialEq)]
pub enum CenterSurface<'a> {
    Terminal,
    ShmCamera(Option<&'a PrintViewState>),
    DockedStage(Option<&'a ExternalAppViewState>),
    Registered { adapter_id: String, title: String },
}

/// Effects produced by applying one `StateTable` delta through the registry.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SurfaceDeltaEffect {
    pub handled: bool,
    pub upsert_tiles: Vec<SurfaceTileProjection>,
    pub remove_print_devices: Vec<String>,
    pub remove_external_sessions: Vec<String>,
    pub remove_registered_sessions: Vec<String>,
}

/// Test-only or product adapter registered without editing shell/rail/ledger/runtime.
#[derive(Debug, Clone)]
pub struct MockSurfaceAdapter {
    pub adapter_id: String,
    pub key_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegisteredInstance {
    session_id: String,
    title: String,
    state: String,
}

#[derive(Debug, Clone)]
struct RegisteredAdapterState {
    adapter: MockSurfaceAdapter,
    instances: BTreeMap<String, RegisteredInstance>,
    key_sessions: BTreeMap<String, String>,
}

/// Owns every non-PTY session surface plus polymorphic dispatch for the active tile.
#[derive(Debug, Clone, Default)]
pub struct SurfaceRegistry {
    print_views: BTreeMap<String, PrintViewState>,
    external_views: BTreeMap<String, ExternalAppViewState>,
    print_state_key_devices: BTreeMap<String, String>,
    external_state_key_sessions: BTreeMap<String, String>,
    dismissed_print_devices: BTreeSet<String>,
    registered: Vec<RegisteredAdapterState>,
}

impl SurfaceRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a test-only or product adapter. Duplicate adapter IDs are ignored.
    pub fn register_adapter(&mut self, adapter: MockSurfaceAdapter) {
        if self
            .registered
            .iter()
            .any(|slot| slot.adapter.adapter_id == adapter.adapter_id)
        {
            return;
        }
        self.registered.push(RegisteredAdapterState {
            adapter,
            instances: BTreeMap::new(),
            key_sessions: BTreeMap::new(),
        });
    }

    #[must_use]
    pub(crate) fn print_views(&self) -> &BTreeMap<String, PrintViewState> {
        &self.print_views
    }

    pub(crate) fn print_views_mut(&mut self) -> &mut BTreeMap<String, PrintViewState> {
        &mut self.print_views
    }

    /// Inserts or replaces one print view without exposing the backing map.
    pub fn insert_print_view(&mut self, view: PrintViewState) {
        self.print_views.insert(view.device_id.clone(), view);
    }

    #[must_use]
    pub fn print_view(&self, device_id: &str) -> Option<&PrintViewState> {
        self.print_views.get(device_id)
    }

    pub(crate) fn print_view_mut(&mut self, device_id: &str) -> Option<&mut PrintViewState> {
        self.print_views.get_mut(device_id)
    }

    #[must_use]
    pub(crate) fn external_views(&self) -> &BTreeMap<String, ExternalAppViewState> {
        &self.external_views
    }

    pub(crate) fn external_views_mut(&mut self) -> &mut BTreeMap<String, ExternalAppViewState> {
        &mut self.external_views
    }

    /// Inserts or replaces one docked-stage view without exposing the backing map.
    pub fn insert_external_view(&mut self, view: ExternalAppViewState) {
        self.external_views.insert(view.session_id.clone(), view);
    }

    #[must_use]
    pub fn external_view(&self, session_id: &str) -> Option<&ExternalAppViewState> {
        self.external_views.get(session_id)
    }

    #[must_use]
    pub fn has_docked_surfaces(&self) -> bool {
        !self.external_views.is_empty()
    }

    #[must_use]
    pub fn print_view_count(&self) -> usize {
        self.print_views.len()
    }

    /// Marks `device_id` dismissed so periodic `print.*` deltas keep `print_views` live
    /// without re-upserting a closed left-rail tile. Returns `true` when newly recorded;
    /// rejects empty, control-char, or oversized IDs and enforces the `MAX_PRINT_VIEWS` cap.
    pub fn dismiss_print_device(&mut self, device_id: &str) -> bool {
        let Some(trimmed) = normalize_print_device_id(device_id) else {
            return false;
        };
        if self.dismissed_print_devices.contains(trimmed) {
            return false;
        }
        if self.dismissed_print_devices.len() >= MAX_PRINT_VIEWS {
            let Some(evict) = self
                .dismissed_print_devices
                .iter()
                .find(|id| !self.print_views.contains_key(id.as_str()))
                .cloned()
            else {
                return false;
            };
            self.dismissed_print_devices.remove(&evict);
        }
        self.dismissed_print_devices.insert(trimmed.to_owned())
    }

    /// Clears dismissal for `device_id` (e.g. on explicit picker or Control reopen).
    /// Returns `true` when `device_id` was previously dismissed.
    pub fn undismiss_print_device(&mut self, device_id: &str) -> bool {
        normalize_print_device_id(device_id)
            .is_some_and(|id| self.dismissed_print_devices.remove(id))
    }

    /// Returns `true` when `device_id` is suppressed from automatic left-rail upserts.
    #[must_use]
    pub fn is_print_device_dismissed(&self, device_id: &str) -> bool {
        normalize_print_device_id(device_id)
            .is_some_and(|id| self.dismissed_print_devices.contains(id))
    }

    /// Returns all currently dismissed printer device IDs in deterministic sorted order.
    #[must_use]
    pub fn dismissed_print_devices(&self) -> &BTreeSet<String> {
        &self.dismissed_print_devices
    }

    /// Replaces the dismissed printer set from persisted workspace state, ignoring invalid
    /// entries and capping cardinality at `MAX_PRINT_VIEWS`.
    pub fn set_dismissed_print_devices<I, S>(&mut self, devices: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.dismissed_print_devices.clear();
        for raw in devices {
            if self.dismissed_print_devices.len() >= MAX_PRINT_VIEWS {
                break;
            }
            let Some(id) = normalize_print_device_id(raw.as_ref()) else {
                continue;
            };
            self.dismissed_print_devices.insert(id.to_owned());
        }
    }

    #[must_use]
    pub fn matches_state_key(&self, service_id: Option<&str>, key: &str) -> bool {
        is_print_state_key(service_id, key)
            || is_external_session_state_key(service_id, key)
            || self.registered_adapter_for_key(service_id, key).is_some()
    }

    /// Live non-PTY session IDs owned by this registry.
    #[must_use]
    pub fn all_live_session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .print_views
            .values()
            .map(PrintViewState::session_id)
            .collect();
        ids.extend(self.external_views.keys().cloned());
        for slot in &self.registered {
            ids.extend(slot.instances.keys().cloned());
        }
        ids
    }

    pub fn remove_print_device(&mut self, device_id: &str) -> bool {
        self.print_state_key_devices
            .retain(|_, mapped| mapped != device_id);
        self.print_views.remove(device_id).is_some()
    }

    pub fn clear_print_devices(&mut self) {
        self.print_views.clear();
        self.print_state_key_devices.clear();
    }

    pub fn remove_external_session(&mut self, session_id: &str) -> bool {
        self.external_state_key_sessions
            .retain(|_, mapped| mapped != session_id);
        self.external_views.remove(session_id).is_some()
    }

    pub fn clear_external_sessions_for_service(&mut self, service_id: &str) {
        let target = service_id.trim();
        self.external_views
            .retain(|_, view| !target.is_empty() && !view.service_id.eq_ignore_ascii_case(target));
        self.external_state_key_sessions.retain(|key, sid| {
            self.external_views.contains_key(sid)
                && (target.is_empty()
                    || !key
                        .split_once(':')
                        .is_some_and(|(svc, _)| svc.eq_ignore_ascii_case(target)))
        });
    }

    /// Applies one `StateTable` delta. Unknown keys are ignored (`handled = false`).
    pub fn apply_state_delta(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) -> SurfaceDeltaEffect {
        if is_print_state_key(service_id, key) {
            return self.apply_print_delta(key, removed, payload);
        }
        if is_external_session_state_key(service_id, key) {
            return self.apply_external_delta(service_id, key, removed, payload);
        }
        if self.registered_adapter_for_key(service_id, key).is_some() {
            return self.apply_registered_delta(service_id, key, removed, payload);
        }
        SurfaceDeltaEffect::default()
    }

    /// Tracking key used by snapshot reconcile for a surface-owned `StateTable` entry.
    #[must_use]
    pub fn snapshot_tracking_key(&self, service_id: Option<&str>, key: &str) -> Option<String> {
        if is_print_state_key(service_id, key) {
            return Some(format!("print:{}", key.trim()));
        }
        if is_external_session_state_key(service_id, key) {
            return Some(format!(
                "external:{}",
                external_state_tracking_key(service_id, key)
            ));
        }
        if self.registered_adapter_for_key(service_id, key).is_some() {
            return Some(format!("registered:{}", key.trim()));
        }
        None
    }

    /// Drops print/external/registered keys missing from a snapshot.
    pub fn reconcile_snapshot_keys(&mut self, seen_keys: &HashSet<String>) -> SurfaceDeltaEffect {
        let seen_print: HashSet<String> = seen_keys
            .iter()
            .filter_map(|key| key.strip_prefix("print:").map(str::to_owned))
            .collect();
        let seen_external: HashSet<String> = seen_keys
            .iter()
            .filter_map(|key| key.strip_prefix("external:").map(str::to_owned))
            .collect();
        let seen_registered: HashSet<String> = seen_keys
            .iter()
            .filter_map(|key| key.strip_prefix("registered:").map(str::to_owned))
            .collect();
        let mut effect = self.reconcile_print_snapshot_keys(&seen_print);
        let external = self.reconcile_external_snapshot_keys(&seen_external);
        effect
            .remove_external_sessions
            .extend(external.remove_external_sessions);
        let registered = self.reconcile_registered_snapshot_keys(&seen_registered);
        effect
            .remove_registered_sessions
            .extend(registered.remove_registered_sessions);
        effect.handled = true;
        effect
    }

    /// Drops print keys missing from a snapshot.
    fn reconcile_print_snapshot_keys(
        &mut self,
        seen_print_keys: &HashSet<String>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        let stale_print: Vec<String> = self
            .print_state_key_devices
            .keys()
            .filter(|k| !seen_print_keys.contains(k.as_str()))
            .cloned()
            .collect();
        for key in stale_print {
            let delta = self.apply_print_delta(&key, true, None);
            effect
                .remove_print_devices
                .extend(delta.remove_print_devices);
        }
        effect
    }

    /// Drops external-session keys missing from a snapshot.
    fn reconcile_external_snapshot_keys(
        &mut self,
        seen_external_keys: &HashSet<String>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        let stale_external: Vec<(String, String)> = self
            .external_state_key_sessions
            .keys()
            .filter(|k| !seen_external_keys.contains(k.as_str()))
            .filter_map(|k| {
                k.split_once(':')
                    .map(|(svc, key)| (svc.to_owned(), key.to_owned()))
            })
            .collect();
        for (svc, key) in stale_external {
            let delta = self.apply_external_delta(Some(svc.as_str()), &key, true, None);
            effect
                .remove_external_sessions
                .extend(delta.remove_external_sessions);
        }
        effect
    }

    /// Drops registered-adapter keys missing from a snapshot.
    fn reconcile_registered_snapshot_keys(
        &mut self,
        seen_registered_keys: &HashSet<String>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        let stale: Vec<(usize, String)> = self
            .registered
            .iter()
            .enumerate()
            .flat_map(|(index, slot)| {
                slot.key_sessions
                    .keys()
                    .filter(|key| !seen_registered_keys.contains(key.as_str()))
                    .cloned()
                    .map(move |key| (index, key))
            })
            .collect();
        for (index, key) in stale {
            let adapter_id = self.registered[index].adapter.adapter_id.clone();
            let delta = self.apply_registered_delta(Some(adapter_id.as_str()), &key, true, None);
            effect
                .remove_registered_sessions
                .extend(delta.remove_registered_sessions);
        }
        effect
    }

    #[must_use]
    pub fn tile_projection_for_print(&self, device_id: &str) -> Option<SurfaceTileProjection> {
        self.print_views.get(device_id).map(print_tile_projection)
    }

    #[must_use]
    pub fn tile_projection_for_external(&self, session_id: &str) -> Option<SurfaceTileProjection> {
        self.external_views
            .get(session_id)
            .map(external_tile_projection)
    }

    #[must_use]
    pub fn center_surface_for_session(
        &self,
        session_id: &str,
        kind: &SessionKind,
    ) -> CenterSurface<'_> {
        match kind {
            SessionKind::Print => {
                let device_id = session_id
                    .strip_prefix(PRINT_SESSION_ID_PREFIX)
                    .unwrap_or(session_id);
                CenterSurface::ShmCamera(self.print_views.get(device_id))
            }
            SessionKind::ExternalApp(_) => {
                CenterSurface::DockedStage(self.external_views.get(session_id))
            }
            SessionKind::RegisteredSurface(adapter_id) => {
                let title = self
                    .registered
                    .iter()
                    .find(|slot| slot.adapter.adapter_id == *adapter_id)
                    .and_then(|slot| slot.instances.get(session_id))
                    .map(|inst| inst.title.clone())
                    .unwrap_or_else(|| adapter_id.clone());
                CenterSurface::Registered {
                    adapter_id: adapter_id.clone(),
                    title,
                }
            }
            SessionKind::Shell | SessionKind::Agent(_) => CenterSurface::Terminal,
        }
    }

    pub fn render_center(
        &self,
        center: &CenterSurface<'_>,
        pane: Rect,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        match center {
            CenterSurface::Terminal => {}
            CenterSurface::ShmCamera(view) => {
                append_print_center_scene(pane, *view, theme, scene, hit_rects);
            }
            CenterSurface::DockedStage(view) => {
                append_external_center_scene(pane, *view, theme, scene, hit_rects);
            }
            CenterSurface::Registered { title, .. } => {
                append_registered_center_scene(pane, title, theme, scene, hit_rects);
            }
        }
    }

    #[must_use]
    pub fn capabilities_for_kind(kind: &SessionKind) -> SurfaceCapabilities {
        match kind {
            SessionKind::Print | SessionKind::RegisteredSurface(_) => {
                SurfaceCapabilities::read_only_context()
            }
            SessionKind::ExternalApp(_) => SurfaceCapabilities::docked_stage(),
            SessionKind::Shell | SessionKind::Agent(_) => SurfaceCapabilities::terminal(),
        }
    }

    #[must_use]
    pub fn context_descriptor_for_session(
        &self,
        session_id: &str,
        kind: &SessionKind,
    ) -> Option<SurfaceContextDescriptor> {
        match kind {
            SessionKind::Print => {
                let device_id = session_id
                    .strip_prefix(PRINT_SESSION_ID_PREFIX)
                    .unwrap_or("default");
                Some(print_context_descriptor(
                    device_id,
                    self.print_views.get(device_id),
                ))
            }
            SessionKind::RegisteredSurface(adapter_id) => self
                .registered
                .iter()
                .find(|slot| slot.adapter.adapter_id == *adapter_id)
                .and_then(|slot| slot.instances.get(session_id))
                .map(|inst| SurfaceContextDescriptor {
                    key: format!("surface:{}:{}", adapter_id, inst.session_id),
                    title: inst.title.clone(),
                    badge: inst.state.to_ascii_uppercase(),
                    status_summary: inst.state.clone(),
                    temps_line: None,
                    tool_hints: vec!["readonly".to_owned()],
                    device_id: inst.session_id.clone(),
                    ams_slots: Vec::new(),
                }),
            SessionKind::ExternalApp(_) | SessionKind::Shell | SessionKind::Agent(_) => None,
        }
    }

    #[must_use]
    pub fn stage_dock_target_for_session(
        &self,
        session_id: &str,
        kind: &SessionKind,
    ) -> Option<DockedStageTarget> {
        let SessionKind::ExternalApp(service_id) = kind else {
            return None;
        };
        let view = self.external_views.get(session_id)?;
        Some(DockedStageTarget {
            session_id: session_id.to_owned(),
            service_id: service_id.clone(),
            pid: (view.pid > 0).then_some(view.pid),
        })
    }

    #[must_use]
    pub fn fingerprint_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.print_views.len() as u64).to_le_bytes());
        for dev_id in self.print_views.keys() {
            out.extend_from_slice(dev_id.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&(self.external_views.len() as u64).to_le_bytes());
        for (sid, ext) in &self.external_views {
            out.extend_from_slice(sid.as_bytes());
            out.push(0);
            out.extend_from_slice(ext.state.as_bytes());
            out.push(0);
            out.extend_from_slice(ext.subtitle.as_bytes());
            out.push(0);
            out.extend_from_slice(&ext.pid.to_le_bytes());
            out.push(u8::from(ext.docked));
            out.push(u8::from(ext.needs_attention));
            out.extend_from_slice(&ext.world.unwrap_or(0).to_le_bytes());
        }
        for slot in &self.registered {
            out.extend_from_slice(slot.adapter.adapter_id.as_bytes());
            out.push(0);
            for (sid, inst) in &slot.instances {
                out.extend_from_slice(sid.as_bytes());
                out.push(0);
                out.extend_from_slice(inst.state.as_bytes());
                out.push(0);
            }
        }
        out
    }

    fn registered_adapter_for_key(&self, service_id: Option<&str>, key: &str) -> Option<usize> {
        let trimmed = key.trim();
        if trimmed == "applied_config" || trimmed.ends_with(".applied_config") {
            return None;
        }
        self.registered.iter().position(|slot| {
            trimmed.starts_with(&slot.adapter.key_prefix)
                || service_id.is_some_and(|svc| svc == slot.adapter.adapter_id)
        })
    }

    fn apply_print_delta(
        &mut self,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        if removed {
            // Keep dismissed_print_devices across owo-printd restarts and hub disconnects
            // (owod emits removed=true on service exit/TTL sweep).
            let mapped = self.print_state_key_devices.remove(key);
            let payload_dev = payload.and_then(|p| extract_print_device_id("", Some(p)));
            if let Some(ref mapped_id) = mapped {
                if !self
                    .print_state_key_devices
                    .values()
                    .any(|v| v == mapped_id)
                {
                    self.print_views.remove(mapped_id);
                    effect.remove_print_devices.push(mapped_id.clone());
                }
            }
            if let Some(ref payload_id) = payload_dev {
                if mapped.as_deref() != Some(payload_id.as_str()) {
                    self.print_state_key_devices.retain(|_, v| v != payload_id);
                    self.print_views.remove(payload_id);
                    if !effect
                        .remove_print_devices
                        .iter()
                        .any(|id| id == payload_id)
                    {
                        effect.remove_print_devices.push(payload_id.clone());
                    }
                }
            } else if mapped.is_none() {
                if let Some(key_dev) = extract_print_device_id(key, None) {
                    if !self.print_state_key_devices.values().any(|v| v == &key_dev) {
                        self.print_views.remove(&key_dev);
                        effect.remove_print_devices.push(key_dev);
                    }
                } else if key.trim() == "print" {
                    let ids: Vec<String> = self.print_views.keys().cloned().collect();
                    self.clear_print_devices();
                    effect.remove_print_devices.extend(ids);
                }
            }
            return effect;
        }
        let Some(obj) = payload else {
            return effect;
        };
        let within_budget = serde_json::to_vec(obj)
            .map(|b| b.len() <= PRINT_STATE_MAX_BYTES)
            .unwrap_or(false);
        if !within_budget {
            return effect;
        }
        let raw_device_id =
            extract_print_device_id(key, Some(obj)).unwrap_or_else(|| "default".to_owned());
        let Some(device_id) = normalize_print_device_id(&raw_device_id).map(str::to_owned) else {
            return effect;
        };
        let can_insert =
            self.print_views.contains_key(&device_id) || self.print_views.len() < MAX_PRINT_VIEWS;
        if !can_insert {
            return effect;
        }
        let view = self
            .print_views
            .entry(device_id.clone())
            .or_insert_with(|| PrintViewState {
                device_id: device_id.clone(),
                ..PrintViewState::default()
            });
        view.apply_payload(obj);
        view.device_id = device_id.clone();
        let projection = print_tile_projection(view);
        let dismissed = self.is_print_device_dismissed(&device_id);
        if let Some(prev_id) = self
            .print_state_key_devices
            .insert(key.to_owned(), device_id)
        {
            if !self.print_state_key_devices.values().any(|v| v == &prev_id) {
                self.print_views.remove(&prev_id);
                effect.remove_print_devices.push(prev_id);
            }
        }
        if !dismissed {
            effect.upsert_tiles.push(projection);
        }
        effect
    }

    fn apply_external_delta(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        let state_key = external_state_tracking_key(service_id, key);
        if removed {
            if let Some(prev_sid) = self.external_state_key_sessions.remove(&state_key) {
                if !self
                    .external_state_key_sessions
                    .values()
                    .any(|v| v == &prev_sid)
                {
                    self.external_views.remove(&prev_sid);
                    effect.remove_external_sessions.push(prev_sid);
                }
            } else if let Some(svc) = service_id.filter(|s| !s.is_empty()) {
                let ids: Vec<String> = self
                    .external_views
                    .iter()
                    .filter(|(_, view)| view.service_id.eq_ignore_ascii_case(svc))
                    .map(|(sid, _)| sid.clone())
                    .collect();
                self.clear_external_sessions_for_service(svc);
                effect.remove_external_sessions.extend(ids);
            }
            return effect;
        }
        let Some(obj) = payload else {
            return effect;
        };
        let default_svc = service_id.unwrap_or("osrs");
        let Some(view) = ExternalAppViewState::from_state_payload(default_svc, obj) else {
            return effect;
        };
        let sid = view.session_id.clone();
        if view.is_live_tile() {
            let can_insert = self.external_views.contains_key(&sid)
                || self.external_views.len() < MAX_EXTERNAL_VIEWS;
            if can_insert {
                let projection = external_tile_projection(&view);
                self.external_views.insert(sid.clone(), view);
                if let Some(prev_sid) = self
                    .external_state_key_sessions
                    .insert(state_key, sid.clone())
                {
                    if prev_sid != sid
                        && !self
                            .external_state_key_sessions
                            .values()
                            .any(|v| v == &prev_sid)
                    {
                        self.external_views.remove(&prev_sid);
                        effect.remove_external_sessions.push(prev_sid);
                    }
                }
                effect.upsert_tiles.push(projection);
            }
        } else {
            if let Some(prev_sid) = self.external_state_key_sessions.remove(&state_key) {
                if prev_sid != sid
                    && !self
                        .external_state_key_sessions
                        .values()
                        .any(|v| v == &prev_sid)
                {
                    self.external_views.remove(&prev_sid);
                    effect.remove_external_sessions.push(prev_sid);
                }
            }
            self.external_views.remove(&sid);
            effect.remove_external_sessions.push(sid);
        }
        effect
    }

    fn apply_registered_delta(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) -> SurfaceDeltaEffect {
        let mut effect = SurfaceDeltaEffect {
            handled: true,
            ..SurfaceDeltaEffect::default()
        };
        let Some(index) = self.registered_adapter_for_key(service_id, key) else {
            effect.handled = false;
            return effect;
        };
        let adapter_id = self.registered[index].adapter.adapter_id.clone();
        if removed {
            if let Some(prev_sid) = self.registered[index].key_sessions.remove(key) {
                if !self.registered[index]
                    .key_sessions
                    .values()
                    .any(|v| v == &prev_sid)
                {
                    self.registered[index].instances.remove(&prev_sid);
                    effect.remove_registered_sessions.push(prev_sid);
                }
            }
            return effect;
        }
        let Some(obj) = payload else {
            return effect;
        };
        let within_budget = serde_json::to_vec(obj)
            .map(|b| b.len() <= MAX_STATE_PAYLOAD_BYTES)
            .unwrap_or(false);
        if !within_budget {
            return effect;
        }
        let raw_id = obj
            .get("id")
            .or_else(|| obj.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main");
        let session_id = if raw_id.starts_with(&format!("{adapter_id}:")) {
            raw_id.to_owned()
        } else {
            format!("{adapter_id}:{raw_id}")
        };
        let can_insert = self.registered[index].instances.contains_key(&session_id)
            || self.registered[index].instances.len() < MAX_SURFACE_VIEWS;
        if !can_insert {
            return effect;
        }
        let title = obj
            .get("title")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_id)
            .to_owned();
        let state = obj
            .get("state")
            .or_else(|| obj.get("status"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("running")
            .to_owned();
        self.registered[index].instances.insert(
            session_id.clone(),
            RegisteredInstance {
                session_id: session_id.clone(),
                title: title.clone(),
                state: state.clone(),
            },
        );
        if let Some(prev_sid) = self.registered[index]
            .key_sessions
            .insert(key.to_owned(), session_id.clone())
        {
            if prev_sid != session_id
                && !self.registered[index]
                    .key_sessions
                    .values()
                    .any(|v| v == &prev_sid)
            {
                self.registered[index].instances.remove(&prev_sid);
                effect.remove_registered_sessions.push(prev_sid);
            }
        }
        effect.upsert_tiles.push(registered_tile_projection(
            &adapter_id,
            &session_id,
            &title,
            &state,
        ));
        effect
    }
}

/// Projects a print view onto a generic left-rail tile.
#[must_use]
pub fn print_tile_projection(view: &PrintViewState) -> SurfaceTileProjection {
    let status = match view.state.trim().to_ascii_lowercase().as_str() {
        "printing" | "running" | "heating" | "preparing" => SessionStatus::Running,
        "paused" => SessionStatus::NeedsAttention,
        "error" | "failed" => SessionStatus::Error,
        _ => SessionStatus::Idle,
    };
    let disconnected = view.state.eq_ignore_ascii_case("offline");
    SurfaceTileProjection {
        id: view.session_id(),
        title: view.device_name.clone(),
        subtitle: view.state.clone(),
        host: "print".to_owned(),
        agent_type: "print".to_owned(),
        kind: SessionKind::Print,
        status,
        link_state: if disconnected {
            SessionLinkState::Disconnected
        } else {
            SessionLinkState::Connected
        },
        disconnected,
        monogram: "PRT".to_owned(),
    }
}

/// Projects an external-app view onto a generic left-rail tile.
#[must_use]
pub fn external_tile_projection(view: &ExternalAppViewState) -> SurfaceTileProjection {
    let svc = view.service_id.trim().to_ascii_lowercase();
    let norm_state = view.rail_state_tag().trim().to_ascii_lowercase();
    let status = match norm_state.as_str() {
        "attn" | "needs_attention" | "paused" => SessionStatus::NeedsAttention,
        "running" | "launching" | "stopping" | "active" => SessionStatus::Running,
        "error" | "failed" => SessionStatus::Error,
        _ => SessionStatus::Idle,
    };
    let disconnected = matches!(norm_state.as_str(), "offline" | "stopped");
    SurfaceTileProjection {
        id: view.session_id.clone(),
        title: view.title.clone(),
        subtitle: view.rail_subtitle(),
        host: svc.clone(),
        agent_type: svc.clone(),
        kind: SessionKind::ExternalApp(svc.clone()),
        status,
        link_state: if disconnected {
            SessionLinkState::Disconnected
        } else {
            SessionLinkState::Connected
        },
        disconnected,
        monogram: external_app_monogram(&svc),
    }
}

/// Builds a print tile projection from rail upsert arguments (tests and recovery).
#[must_use]
pub fn print_tile_from_rail_args(id: &str, name: &str, state: &str) -> SurfaceTileProjection {
    let mut view = PrintViewState {
        device_id: id
            .strip_prefix(PRINT_SESSION_ID_PREFIX)
            .unwrap_or(id)
            .to_owned(),
        device_name: name.to_owned(),
        state: state.to_owned(),
        ..PrintViewState::default()
    };
    if view.device_name.trim().is_empty() {
        view.device_name = view.device_id.clone();
    }
    let mut tile = print_tile_projection(&view);
    tile.id = id.to_owned();
    tile
}

/// Builds an external tile projection from rail upsert arguments (tests and recovery).
#[must_use]
pub fn external_tile_from_rail_args(
    id: &str,
    service_id: &str,
    name: &str,
    subtitle: &str,
    state: &str,
) -> SurfaceTileProjection {
    let view = ExternalAppViewState {
        session_id: id.to_owned(),
        service_id: service_id.to_owned(),
        title: name.to_owned(),
        subtitle: subtitle.to_owned(),
        state: state.to_owned(),
        running: matches!(
            state.trim().to_ascii_lowercase().as_str(),
            "running" | "launching" | "stopping" | "active"
        ),
        needs_attention: matches!(
            state.trim().to_ascii_lowercase().as_str(),
            "attn" | "needs_attention" | "paused"
        ),
        ..ExternalAppViewState::default()
    };
    external_tile_projection(&view)
}

fn registered_tile_projection(
    adapter_id: &str,
    session_id: &str,
    title: &str,
    state: &str,
) -> SurfaceTileProjection {
    let status = match state.trim().to_ascii_lowercase().as_str() {
        "running" | "active" => SessionStatus::Running,
        "attn" | "needs_attention" | "paused" => SessionStatus::NeedsAttention,
        "error" | "failed" => SessionStatus::Error,
        _ => SessionStatus::Idle,
    };
    SurfaceTileProjection {
        id: session_id.to_owned(),
        title: title.to_owned(),
        subtitle: state.to_owned(),
        host: adapter_id.to_owned(),
        agent_type: adapter_id.to_owned(),
        kind: SessionKind::RegisteredSurface(adapter_id.to_owned()),
        status,
        link_state: SessionLinkState::Connected,
        disconnected: false,
        monogram: external_app_monogram(adapter_id),
    }
}

fn print_context_descriptor(
    device_id: &str,
    view: Option<&PrintViewState>,
) -> SurfaceContextDescriptor {
    if let Some(pv) = view {
        let badge = pv
            .stage
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(pv.state.trim())
            .to_ascii_uppercase();
        SurfaceContextDescriptor {
            key: format!("print:{device_id}"),
            title: if pv.device_name.trim().is_empty() {
                device_id.to_owned()
            } else {
                pv.device_name.clone()
            },
            badge: if badge.is_empty() {
                "CONTEXT".to_owned()
            } else {
                badge
            },
            status_summary: pv.state.clone(),
            temps_line: None,
            tool_hints: vec!["print.status".to_owned()],
            device_id: device_id.to_owned(),
            ams_slots: pv.ams.iter().take(8).cloned().collect(),
        }
    } else {
        SurfaceContextDescriptor {
            key: format!("print:{device_id}"),
            title: device_id.to_owned(),
            badge: "OFFLINE".to_owned(),
            status_summary: "offline · waiting for owo-printd".to_owned(),
            temps_line: None,
            tool_hints: vec!["print.status".to_owned()],
            device_id: device_id.to_owned(),
            ams_slots: Vec::new(),
        }
    }
}

fn append_registered_center_scene(
    pane: Rect,
    title: &str,
    theme: &ResolvedTheme,
    scene: &mut RenderScene,
    hit_rects: &mut Vec<LayoutRect>,
) {
    let main_rect = main_frame_rect(pane);
    if main_rect.width <= 0.0 || main_rect.height <= 0.0 {
        return;
    }
    hit_rects.push(LayoutRect {
        id: "registered_viewport".to_owned(),
        kind: Some("viewport".to_owned()),
        x: main_rect.x,
        y: main_rect.y,
        width: main_rect.width,
        height: main_rect.height,
        extra: Default::default(),
    });
    scene.push_quad(
        SceneQuad::new(
            "registered_viewport_bg",
            "panel",
            main_rect.x,
            main_rect.y,
            main_rect.width,
            main_rect.height,
            theme.tokens.panel,
        )
        .with_border(theme.tokens.border, 1.0)
        .with_z_layer(Z_PANEL),
    );
    scene.push_text(SceneText::new(
        "registered_viewport_title",
        Rect::new(
            main_rect.x,
            main_rect.y + (main_rect.height * 0.5) - 8.0,
            main_rect.width,
            16.0,
        ),
        title,
        13.0,
        false,
        theme.tokens.text,
        TextAlign::Center,
    ));
}

pub(crate) fn normalize_print_device_id(device_id: &str) -> Option<&str> {
    let trimmed = device_id.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        }))
    .then_some(trimmed)
}

fn is_print_state_key(service_id: Option<&str>, key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed == "applied_config" || trimmed.ends_with(".applied_config") {
        return false;
    }
    matches!(service_id, None | Some("print"))
        && (trimmed == "print" || trimmed.starts_with("print."))
}

fn is_external_session_state_key(service_id: Option<&str>, key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed == OSRS_SESSION_STATE_KEY {
        return matches!(service_id, None | Some("osrs"));
    }
    if let Some(svc) =
        service_id.filter(|s| !s.is_empty() && !is_core_infra_service(s) && *s != "print")
    {
        return trimmed == format!("{svc}.session");
    }
    false
}

fn external_state_tracking_key(service_id: Option<&str>, key: &str) -> String {
    format!("{}:{}", service_id.unwrap_or("osrs"), key.trim())
}

fn is_core_infra_service(service_id: &str) -> bool {
    matches!(
        service_id,
        "owod" | "mux" | "ptyd" | "auth" | "buddy" | "stats"
    )
}

/// Returns `true` when `kind` is a registered non-PTY surface.
#[must_use]
pub const fn kind_is_registered_surface(kind: &SessionKind) -> bool {
    matches!(
        kind,
        SessionKind::Print | SessionKind::ExternalApp(_) | SessionKind::RegisteredSurface(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::left_rail::LeftRailState;
    use crate::live_data::LivePtySessionMeta;
    use crate::palette::PaletteRegistry;
    use crate::session_ledger::SessionLedger;
    use crate::shell::BoringShell;
    use crate::text_editor::DroppedPayload;
    use serde_json::json;

    fn print_payload(
        device_id: &str,
        name: &str,
        state: &str,
    ) -> Result<Map<String, Value>, &'static str> {
        json!({
            "device_id": device_id,
            "device_name": name,
            "state": state
        })
        .as_object()
        .cloned()
        .ok_or("print payload")
    }

    fn osrs_payload(session_id: &str, running: bool) -> Result<Map<String, Value>, &'static str> {
        json!({
            "session_id": session_id,
            "service_id": "osrs",
            "title": "Old School RuneScape",
            "running": running,
            "state": if running { "running" } else { "stopped" },
            "world": 330,
            "pid": 4242
        })
        .as_object()
        .cloned()
        .ok_or("osrs payload")
    }

    #[test]
    fn print_and_osrs_deltas_project_tiles_and_respect_view_caps(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut registry = SurfaceRegistry::new();
        let payload = print_payload("x1c-lab", "X1C Lab", "printing")?;
        let effect = registry.apply_state_delta(
            Some("print"),
            "print.status.x1c-lab",
            false,
            Some(&payload),
        );
        assert!(effect.handled);
        assert_eq!(effect.upsert_tiles.len(), 1);
        assert_eq!(effect.upsert_tiles[0].id, "print:x1c-lab");
        assert_eq!(registry.print_view_count(), 1);

        let osrs = osrs_payload("osrs:main", true)?;
        let effect = registry.apply_state_delta(Some("osrs"), "osrs.session", false, Some(&osrs));
        assert!(effect.handled);
        assert_eq!(effect.upsert_tiles[0].id, "osrs:main");
        assert!(registry.has_docked_surfaces());

        for i in 0..MAX_PRINT_VIEWS {
            let payload = print_payload(&format!("dev-{i}"), "Printer", "idle")?;
            let _ = registry.apply_state_delta(
                Some("print"),
                &format!("print.status.dev-{i}"),
                false,
                Some(&payload),
            );
        }
        assert!(registry.print_view_count() <= MAX_PRINT_VIEWS);
        let overflow = print_payload("overflow", "Overflow", "idle")?;
        let effect = registry.apply_state_delta(
            Some("print"),
            "print.status.overflow",
            false,
            Some(&overflow),
        );
        assert!(effect.upsert_tiles.is_empty());
        assert!(registry.print_view("overflow").is_none());
        Ok(())
    }

    #[test]
    fn oversized_print_payload_is_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
        let mut registry = SurfaceRegistry::new();
        let huge = "x".repeat(PRINT_STATE_MAX_BYTES + 8);
        let payload = json!({
            "device_id": "huge-printer",
            "device_name": huge,
            "state": "printing"
        })
        .as_object()
        .cloned()
        .ok_or("huge payload")?;
        let effect = registry.apply_state_delta(
            Some("print"),
            "print.status.huge-printer",
            false,
            Some(&payload),
        );
        assert!(effect.upsert_tiles.is_empty());
        assert!(registry.print_view("huge-printer").is_none());
        Ok(())
    }

    #[test]
    fn mock_adapter_locality_survives_ledger_refresh_and_cleans_up(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut registry = SurfaceRegistry::new();
        registry.register_adapter(MockSurfaceAdapter {
            adapter_id: "mock".to_owned(),
            key_prefix: "mock.".to_owned(),
        });
        let payload = json!({
            "id": "demo",
            "title": "Mock Surface",
            "state": "running"
        })
        .as_object()
        .cloned()
        .ok_or("mock payload")?;
        let effect = registry.apply_state_delta(Some("mock"), "mock.demo", false, Some(&payload));
        assert!(effect.handled);
        assert_eq!(effect.upsert_tiles[0].id, "mock:demo");
        assert_eq!(
            effect.upsert_tiles[0].kind,
            SessionKind::RegisteredSurface("mock".to_owned())
        );

        let mut rail = LeftRailState::live_local("work", "mbp", "work");
        assert!(rail.upsert_surface_tile(effect.upsert_tiles[0].clone()));
        assert!(rail.select_session("mock:demo"));

        let active = rail.active_session().ok_or("active")?;
        let caps = SurfaceRegistry::capabilities_for_kind(&active.kind);
        assert!(!caps.accepts_pty_input);

        let descriptor = registry.context_descriptor_for_session(
            "mock:demo",
            &SessionKind::RegisteredSurface("mock".to_owned()),
        );
        assert_eq!(
            descriptor.as_ref().map(|d| d.title.as_str()),
            Some("Mock Surface")
        );

        let mut ledger = SessionLedger::new();
        let _ = ledger.mark_tracked("mock:demo");
        let _ = ledger.mark_tracked("stale-pty");
        let live: Vec<String> = registry.all_live_session_ids();
        let pruned = ledger.retain_live(live.iter().map(String::as_str));
        assert_eq!(pruned, 1);
        assert!(ledger.is_tracked("mock:demo"));

        let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
        shell.surfaces_mut().register_adapter(MockSurfaceAdapter {
            adapter_id: "mock".to_owned(),
            key_prefix: "mock.".to_owned(),
        });
        let shell_effect = shell.surfaces_mut().apply_state_delta(
            Some("mock"),
            "mock.demo",
            false,
            Some(&payload),
        );
        for tile in &shell_effect.upsert_tiles {
            assert!(shell.left_rail_mut().upsert_surface_tile(tile.clone()));
        }
        assert!(shell.select_session("mock:demo"));
        assert_eq!(shell.send_terminal_input(b"ls\n")?, 0);
        let _ = shell.handle_dropped_payload(
            &DroppedPayload::PlainText(String::new()),
            (20.0, 20.0),
            1440,
            900,
        );
        let (_scene, hits) = shell.build_scene(1440, 900, 1.0, 1_000)?;
        assert!(hits.iter().any(|hit| hit.id == "registered_viewport"));
        assert_eq!(
            shell
                .active_context_descriptor()
                .as_ref()
                .map(|d| d.title.as_str()),
            Some("Mock Surface")
        );
        shell.hydrate_live_pty_sessions(&[LivePtySessionMeta {
            session_id: "local-1".to_owned(),
            title: "local-1".to_owned(),
            folder_id: None,
            host: "mbp".to_owned(),
            workspace: "work".to_owned(),
            cwd: None,
            command: Some("/bin/zsh".to_owned()),
            agent_profile: None,
            child_pid: None,
            live: true,
            disconnected: false,
            link_state: crate::left_rail::SessionLinkState::Connected,
            title_pinned: false,
        }]);
        assert!(shell
            .left_rail()
            .sessions()
            .iter()
            .any(|session| session.id == "mock:demo"));
        assert_eq!(shell.left_rail().active_session_id(), "mock:demo");
        assert_eq!(
            shell
                .surfaces()
                .snapshot_tracking_key(Some("mock"), "mock.demo")
                .as_deref(),
            Some("registered:mock.demo")
        );
        let stale = shell
            .surfaces_mut()
            .reconcile_snapshot_keys(&HashSet::new());
        assert_eq!(
            stale.remove_registered_sessions,
            vec!["mock:demo".to_owned()]
        );
        for session_id in &stale.remove_registered_sessions {
            let _ = shell.remove_registered_session(session_id);
        }
        assert!(!shell
            .left_rail()
            .sessions()
            .iter()
            .any(|session| session.id == "mock:demo"));

        let removal = registry.apply_state_delta(Some("mock"), "mock.demo", true, None);
        assert_eq!(
            removal.remove_registered_sessions,
            vec!["mock:demo".to_owned()]
        );
        assert!(registry.all_live_session_ids().is_empty());
        let shell_removal =
            shell
                .surfaces_mut()
                .apply_state_delta(Some("mock"), "mock.demo", true, None);
        for session_id in &shell_removal.remove_registered_sessions {
            let _ = shell.remove_registered_session(session_id);
        }
        assert!(!shell
            .left_rail()
            .sessions()
            .iter()
            .any(|session| session.id == "mock:demo"));
        Ok(())
    }

    #[test]
    fn surface_tile_upsert_rejects_pty_hijack() {
        let mut rail = LeftRailState::live_local("work", "mbp", "work");
        let pty_id = rail.active_session_id().to_owned();
        let hijack = external_tile_from_rail_args(&pty_id, "osrs", "Hijack", "bad", "running");
        assert!(!rail.upsert_surface_tile(hijack));
        assert_eq!(
            rail.sessions()
                .iter()
                .find(|s| s.id == pty_id)
                .map(|s| s.kind.clone()),
            Some(SessionKind::Shell)
        );
    }

    #[test]
    fn persisted_session_kind_slugs_stay_compatible() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(SessionKind::from_wire_slug("shell"), SessionKind::Shell);
        assert_eq!(SessionKind::from_wire_slug("print"), SessionKind::Print);
        assert_eq!(
            SessionKind::from_wire_slug("external:osrs"),
            SessionKind::ExternalApp("osrs".to_owned())
        );
        assert_eq!(
            SessionKind::from_wire_slug("surface:mock"),
            SessionKind::RegisteredSurface("mock".to_owned())
        );
        let encoded = serde_json::to_string(&SessionKind::Print)?;
        assert_eq!(encoded, "\"print\"");
        let encoded = serde_json::to_string(&SessionKind::ExternalApp("osrs".to_owned()))?;
        assert_eq!(encoded, "\"external:osrs\"");
        let encoded = serde_json::to_string(&SessionKind::RegisteredSurface("mock".to_owned()))?;
        assert_eq!(encoded, "\"surface:mock\"");
        Ok(())
    }

    #[test]
    fn registered_center_render_emits_viewport_hit_rect() {
        let registry = SurfaceRegistry::new();
        let theme = PaletteRegistry::new().resolve("slate-dark");
        let mut scene = RenderScene::new(
            800,
            600,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        registry.render_center(
            &CenterSurface::Registered {
                adapter_id: "mock".to_owned(),
                title: "Mock Surface".to_owned(),
            },
            Rect::new(0.0, 0.0, 800.0, 600.0),
            &theme,
            &mut scene,
            &mut hits,
        );
        assert!(hits.iter().any(|hit| hit.id == "registered_viewport"));
    }

    #[test]
    fn applied_config_state_keys_never_spawn_print_or_registered_surface_tiles() {
        let mut registry = SurfaceRegistry::new();
        let mut payload = Map::new();
        payload.insert("applied_config_rev".into(), Value::from(7u64));
        let effect = registry.apply_state_delta(
            Some("print"),
            "print.applied_config",
            false,
            Some(&payload),
        );
        assert!(!effect.handled);
        assert!(effect.upsert_tiles.is_empty());
        assert!(registry.print_views().is_empty());
    }

    #[test]
    fn dismiss_print_device_suppresses_upsert_keeps_view_live_and_survives_removals(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut registry = SurfaceRegistry::new();
        let x1c = print_payload("x1c-lab", "X1C Lab", "printing")?;
        let a1 = print_payload("a1-mini", "A1 Mini", "idle")?;
        let eff_x1c =
            registry.apply_state_delta(Some("print"), "print.status.x1c-lab", false, Some(&x1c));
        let eff_a1 =
            registry.apply_state_delta(Some("print"), "print.status.a1-mini", false, Some(&a1));
        assert_eq!(eff_x1c.upsert_tiles.len(), 1);
        assert_eq!(eff_a1.upsert_tiles.len(), 1);

        // Validation: reject empty, control/ANSI, BiDi, and oversized IDs on BOTH ingest and dismiss.
        assert!(!registry.dismiss_print_device(""));
        assert!(!registry.dismiss_print_device("   "));
        assert!(!registry.dismiss_print_device("bad\nid"));
        assert!(!registry.dismiss_print_device("bad\u{202E}id"));
        assert!(!registry.dismiss_print_device(&"a".repeat(129)));
        assert!(registry.dismissed_print_devices().is_empty());
        for bad_id in ["bad\x1b[31m", "bad\u{202E}bidi", &"z".repeat(129)] {
            let bad_payload = print_payload(bad_id, "Bad Printer", "printing")?;
            let bad_eff = registry.apply_state_delta(
                Some("print"),
                "print.status",
                false,
                Some(&bad_payload),
            );
            assert!(bad_eff.upsert_tiles.is_empty());
            assert!(registry.print_view(bad_id).is_none());
        }

        // Dismiss x1c-lab: idempotent insert; periodic delta updates print_views without upserting tile.
        assert!(registry.dismiss_print_device(" x1c-lab "));
        assert!(!registry.dismiss_print_device("x1c-lab"));
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        assert!(!registry.is_print_device_dismissed("a1-mini"));

        let x1c_v2 = print_payload("x1c-lab", "X1C Lab", "paused")?;
        let eff_suppressed = registry.apply_state_delta(
            Some("print"),
            "print.status.x1c-lab",
            false,
            Some(&x1c_v2),
        );
        assert!(eff_suppressed.handled);
        assert!(eff_suppressed.upsert_tiles.is_empty());
        assert_eq!(
            registry.print_view("x1c-lab").map(|v| v.state.as_str()),
            Some("paused"),
            "dismissed printer must keep updating print_views in background"
        );

        // Non-dismissed neighbor printer still upserts normally.
        let a1_v2 = print_payload("a1-mini", "A1 Mini", "heating")?;
        let eff_neighbor =
            registry.apply_state_delta(Some("print"), "print.status.a1-mini", false, Some(&a1_v2));
        assert_eq!(eff_neighbor.upsert_tiles.len(), 1);
        assert_eq!(eff_neighbor.upsert_tiles[0].id, "print:a1-mini");

        // Removal deltas, bare "print" removal, clear_print_devices, and snapshot reconcile
        // must all preserve dismissed_print_devices so printd restarts never resurrect closed tiles.
        let _ = registry.apply_state_delta(Some("print"), "print.status.x1c-lab", true, None);
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        let _ = registry.apply_state_delta(Some("print"), "print", true, None);
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        registry.clear_print_devices();
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        let _ = registry.reconcile_snapshot_keys(&HashSet::new());
        assert!(registry.is_print_device_dismissed("x1c-lab"));

        // Reconnect delta after printd restart still suppresses tile while repopulating
        // print_views AND print_state_key_devices (verified via snapshot reconciliation).
        let eff_reconnect =
            registry.apply_state_delta(Some("print"), "print.status.x1c-lab", false, Some(&x1c));
        assert!(eff_reconnect.upsert_tiles.is_empty());
        assert!(registry.print_view("x1c-lab").is_some());
        let reconciled = registry.reconcile_snapshot_keys(&HashSet::new());
        assert_eq!(reconciled.remove_print_devices, vec!["x1c-lab".to_owned()]);
        assert!(registry.print_view("x1c-lab").is_none());
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        let _ =
            registry.apply_state_delta(Some("print"), "print.status.x1c-lab", false, Some(&x1c));

        // Explicit undismiss restores automatic tile upsert.
        assert!(registry.undismiss_print_device("x1c-lab"));
        assert!(!registry.undismiss_print_device("x1c-lab"));
        let eff_reopened =
            registry.apply_state_delta(Some("print"), "print.status.x1c-lab", false, Some(&x1c_v2));
        assert_eq!(eff_reopened.upsert_tiles.len(), 1);
        assert_eq!(eff_reopened.upsert_tiles[0].id, "print:x1c-lab");

        // set_dismissed_print_devices filters invalid IDs and enforces MAX_PRINT_VIEWS cap.
        let mut many: Vec<String> = vec!["".into(), "bad\x07id".into(), "x".repeat(129)];
        for i in 0..(MAX_PRINT_VIEWS + 6) {
            many.push(format!("stale-{i:02}"));
        }
        registry.set_dismissed_print_devices(&many);
        assert_eq!(registry.dismissed_print_devices().len(), MAX_PRINT_VIEWS);
        // Dismissing a live printer while full evicts one stale offline dismissed ID.
        assert!(registry.dismiss_print_device("x1c-lab"));
        assert_eq!(registry.dismissed_print_devices().len(), MAX_PRINT_VIEWS);
        assert!(registry.is_print_device_dismissed("x1c-lab"));
        Ok(())
    }
}
