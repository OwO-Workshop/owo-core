//! `Cmd+/` Unified Searchable Settings auto-rendered from protocol/service JSON schemas
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §10.1, `spec/schemas/v2/owo-component.schema.json`).
//!
//! Supports both `owod` `config.schema` (`{ "fields": [...] }`) and zero-core-edit component
//! manifest `settings_meta` (`x-owo-scope`, `x-owo-widget`, `x-owo-secret-ref`, `readOnly`),
//! enforcing read-only guards and fail-closed Keychain secret redaction.

use std::error::Error;
use std::fmt;

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::palette::ResolvedTheme;
use crate::render_target::{ColorRgba, RenderScene, SceneQuad, SceneText, TextAlign};

/// Scope hint from `x-owo-scope` (`owo-component.schema.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingScope {
    Global,
    Product,
    Workspace,
    Session,
}

impl SettingScope {
    fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("global") {
            "product" => Self::Product,
            "workspace" => Self::Workspace,
            "session" => Self::Session,
            _ => Self::Global,
        }
    }
}

/// Control widget hint from `x-owo-widget` (`owo-component.schema.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingWidget {
    Toggle,
    Slider,
    Select,
    Text,
    Number,
    Secret,
    Path,
    ReadOnly,
}

impl SettingWidget {
    fn parse(
        raw: Option<&str>,
        value_type: &str,
        has_enum: bool,
        read_only: bool,
        secret: bool,
    ) -> Self {
        if read_only {
            return Self::ReadOnly;
        }
        if secret {
            return Self::Secret;
        }
        match raw {
            Some("toggle") => Self::Toggle,
            Some("slider") => Self::Slider,
            Some("select") => Self::Select,
            Some("text") => Self::Text,
            Some("number") => Self::Number,
            Some("secret") => Self::Secret,
            Some("path") => Self::Path,
            _ => {
                if has_enum {
                    Self::Select
                } else {
                    match value_type {
                        "boolean" | "bool" => Self::Toggle,
                        "integer" | "number" => Self::Number,
                        "secret" => Self::Secret,
                        _ => Self::Text,
                    }
                }
            }
        }
    }
}

/// Auto-generated left category rail entry inside the `Cmd+/` Unified Settings modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingCategory {
    pub id: String,
    pub label: String,
    pub order: u32,
}

/// Single schema-rendered setting row.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingEntry {
    pub key: String,
    pub category: String,
    pub label: String,
    pub description: String,
    pub scope: SettingScope,
    pub widget: SettingWidget,
    pub value_type: String,
    pub options: Vec<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub read_only: bool,
    pub secret: bool,
    pub default_value: Option<Value>,
    pub current_value: Value,
}

impl SettingEntry {
    /// Returns a UI-safe display string that NEVER exposes raw secret values.
    #[must_use]
    pub fn display_value(&self) -> String {
        if self.secret || self.widget == SettingWidget::Secret {
            return "[REDACTED]".to_owned();
        }
        match &self.current_value {
            Value::Null => "unset".to_owned(),
            Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            Value::Array(items) => format!("[{} items]", items.len()),
            Value::Object(map) => format!("{{{} keys}}", map.len()),
        }
    }
}

/// Versioned config change entry powering Settings Undo (`config_rev`).
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigHistoryEntry {
    pub rev: u64,
    pub key: String,
    pub old_value: Value,
    pub new_value: Value,
    pub ts_ms: u64,
}

/// Errors produced during schema ingestion or setting mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    InvalidSchema(String),
    NotFound(String),
    ReadOnly(String),
    InvalidValue(String),
    RawSecretRejected(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema(msg) => write!(f, "invalid settings schema: {msg}"),
            Self::NotFound(key) => write!(f, "unknown setting key '{key}'"),
            Self::ReadOnly(key) => write!(f, "setting '{key}' is read-only"),
            Self::InvalidValue(msg) => write!(f, "invalid setting value: {msg}"),
            Self::RawSecretRejected(key) => write!(
                f,
                "setting '{key}' requires a keychain:// or x-owo-secret-ref:// reference (raw secret rejected)"
            ),
        }
    }
}

impl Error for SettingsError {}

/// Unified VS Code-style Searchable Settings view (`Cmd+/` / `Cmd+1..9`).
#[derive(Debug, Clone)]
pub struct SettingsViewState {
    pub is_open: bool,
    buddy_installed: bool,
    search_query: String,
    active_category: String,
    config_rev: u64,
    categories: Vec<SettingCategory>,
    entries: Vec<SettingEntry>,
    history: Vec<ConfigHistoryEntry>,
}

impl Default for SettingsViewState {
    fn default() -> Self {
        Self::with_core_defaults()
    }
}

impl SettingsViewState {
    /// Seeds Unified Settings with OwO v2 core schema keys (`owod` `config_store` + `mux` + `auth`).
    #[must_use]
    pub fn with_core_defaults() -> Self {
        let mut view = Self {
            is_open: false,
            buddy_installed: false,
            search_query: String::new(),
            active_category: "all".into(),
            config_rev: 0,
            categories: Vec::new(),
            entries: Vec::new(),
            history: Vec::new(),
        };

        let core_schema = json!({
            "fields": [
                {
                    "key": "display.mode",
                    "value_type": { "enum": ["boring", "fun"] },
                    "default_value": "boring",
                    "description": "Global display skin mode (boring | fun)"
                },
                {
                    "key": "display.palette",
                    "value_type": { "enum": ["slate-dark", "graphite", "paper-light", "nord-clean"] },
                    "default_value": "slate-dark",
                    "description": "Active Boring color palette slug"
                },
                {
                    "key": "display.biome",
                    "value_type": "string",
                    "default_value": "ancient-temple",
                    "description": "Active Fun biome slug"
                },
                {
                    "key": "display.audio",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Opt-in cross-surface audio cues"
                },
                {
                    "key": "auth.enabled_providers",
                    "value_type": "string_array",
                    "default_value": ["gh", "aws", "claude", "codex", "agy"],
                    "description": "Active fleet auth providers shown in Top-Bar Auth tile"
                },
                {
                    "key": "auth.switch_confirm",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Require confirmation before Tier 2/3 fleet auth switches"
                },
                {
                    "key": "buddy.enabled",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Enable optional owo-buddy actor independently of biome"
                },
                {
                    "key": "buddy.brain",
                    "value_type": { "enum": ["code", "local_llm", "off"] },
                    "default_value": "code",
                    "description": "BuddyBrain implementation selector"
                },
                {
                    "key": "mux.font_family",
                    "value_type": "string",
                    "default_value": "0xProto",
                    "description": "Bundled OFL-1.1 0xProto across all OwO surfaces",
                    "readOnly": true
                },
                {
                    "key": "owod.protocol",
                    "value_type": "string",
                    "default_value": "owo-ctl 2.0.0",
                    "description": "Control plane wire protocol version",
                    "readOnly": true
                }
            ]
        });
        let _ = view.ingest_config_schema(&core_schema);
        view
    }

    pub fn set_buddy_installed(&mut self, installed: bool) {
        self.buddy_installed = installed;
    }

    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.search_query = query.into();
    }

    pub fn append_search_text(&mut self, text: &str) {
        self.search_query.push_str(text);
    }

    pub fn backspace_search(&mut self) {
        self.search_query.pop();
    }

    #[must_use]
    pub fn active_category(&self) -> &str {
        &self.active_category
    }

    pub fn select_category(&mut self, category: impl Into<String>) {
        self.active_category = category.into().to_ascii_lowercase();
    }

    /// Selects a category by `1..=9` shortcut (`Cmd+1`..`Cmd+9`).
    pub fn select_category_shortcut(&mut self, index_1_based: usize) {
        if index_1_based == 0 {
            return;
        }
        if let Some(cat) = self.categories.get(index_1_based - 1) {
            self.active_category = cat.id.clone();
        }
    }

    #[must_use]
    pub const fn config_rev(&self) -> u64 {
        self.config_rev
    }

    #[must_use]
    pub fn categories(&self) -> &[SettingCategory] {
        &self.categories
    }

    #[must_use]
    pub fn entries(&self) -> &[SettingEntry] {
        &self.entries
    }

    #[must_use]
    pub fn history(&self) -> &[ConfigHistoryEntry] {
        &self.history
    }

    pub fn toggle_open(&mut self) {
        self.is_open = !self.is_open;
    }

    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Ingests an `owod` `config.schema` response (`{ "fields": [ ... ] }`).
    pub fn ingest_config_schema(&mut self, schema: &Value) -> Result<usize, SettingsError> {
        let fields = schema
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| SettingsError::InvalidSchema("missing 'fields' array".into()))?;
        let mut count = 0usize;
        for field in fields {
            let obj = field.as_object().ok_or_else(|| {
                SettingsError::InvalidSchema("each config.schema field must be an object".into())
            })?;
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SettingsError::InvalidSchema("schema field missing 'key'".into()))?
                .to_owned();
            let category = category_from_key(&key);
            self.ensure_category(
                &category,
                &title_case(&category),
                default_category_order(&category),
            );

            let (value_type, options, type_min, type_max) =
                parse_config_value_type(obj.get("value_type"));
            let read_only = obj
                .get("readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let widget_raw = obj.get("x-owo-widget").and_then(Value::as_str);
            let is_secret = value_type == "secret"
                || widget_raw == Some("secret")
                || obj
                    .get("x-owo-secret-ref")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || key_looks_secret(&key, &value_type);
            let scope = SettingScope::parse(obj.get("x-owo-scope").and_then(Value::as_str));
            let widget = SettingWidget::parse(
                widget_raw,
                &value_type,
                !options.is_empty(),
                read_only,
                is_secret,
            );
            let default_value =
                sanitize_default_value(obj.get("default_value").cloned(), is_secret);
            let current_value = default_value.clone().unwrap_or(Value::Null);
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let label = label_from_key(&key);

            self.upsert_entry(SettingEntry {
                key,
                category,
                label,
                description,
                scope,
                widget,
                value_type,
                options,
                min: obj.get("minimum").and_then(Value::as_f64).or(type_min),
                max: obj.get("maximum").and_then(Value::as_f64).or(type_max),
                read_only,
                secret: is_secret,
                default_value,
                current_value,
            });
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// Ingests an `owo-component.json` manifest's `settings_meta` (`x-owo-scope`, `x-owo-widget`,
    /// `x-owo-secret-ref`, `readOnly`, `enum`, `minimum`, `maximum`).
    pub fn ingest_component_manifest(&mut self, manifest: &Value) -> Result<usize, SettingsError> {
        let meta = manifest
            .get("settings_meta")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                SettingsError::InvalidSchema(
                    "component manifest missing 'settings_meta' object".into(),
                )
            })?;
        let service_id = manifest
            .get("service_id")
            .and_then(Value::as_str)
            .unwrap_or("plugin");
        let cat_label = meta
            .get("category")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| title_case(service_id));
        let cat_id = cat_label.to_ascii_lowercase();
        let order = meta
            .get("order")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(100);
        let default_scope = meta.get("x-owo-scope").and_then(Value::as_str);
        let default_widget = meta.get("x-owo-widget").and_then(Value::as_str);
        self.ensure_category(&cat_id, &cat_label, order);

        // `settings_meta.properties` is optional in `owo-component.schema.json`.
        let Some(props) = meta.get("properties").and_then(Value::as_object) else {
            if meta.get("properties").is_some() {
                return Err(SettingsError::InvalidSchema(
                    "settings_meta 'properties' must be an object".into(),
                ));
            }
            return Ok(0);
        };
        let mut count = 0usize;
        for (key, prop_val) in props {
            let prop = prop_val.as_object().ok_or_else(|| {
                SettingsError::InvalidSchema(format!(
                    "settings_meta property '{key}' must be an object"
                ))
            })?;
            let value_type = prop
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("string")
                .to_owned();
            let options: Vec<String> = prop
                .get("enum")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let read_only = prop
                .get("readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let widget_raw = prop
                .get("x-owo-widget")
                .and_then(Value::as_str)
                .or(default_widget);
            let is_secret = widget_raw == Some("secret")
                || prop
                    .get("x-owo-secret-ref")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || key_looks_secret(key, &value_type);
            let scope = SettingScope::parse(
                prop.get("x-owo-scope")
                    .and_then(Value::as_str)
                    .or(default_scope),
            );
            let widget = SettingWidget::parse(
                widget_raw,
                &value_type,
                !options.is_empty(),
                read_only,
                is_secret,
            );
            let default_value = sanitize_default_value(prop.get("default").cloned(), is_secret);
            let current_value = default_value.clone().unwrap_or(Value::Null);
            let description = prop
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let label = prop
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| label_from_key(key));

            self.upsert_entry(SettingEntry {
                key: key.clone(),
                category: cat_id.clone(),
                label,
                description,
                scope,
                widget,
                value_type,
                options,
                min: prop.get("minimum").and_then(Value::as_f64),
                max: prop.get("maximum").and_then(Value::as_f64),
                read_only,
                secret: is_secret,
                default_value,
                current_value,
            });
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// Returns filtered settings matching search/category while hiding Fun `buddy.*` entries
    /// whenever `owo-buddy` is absent (`CHARTER.md` §5).
    #[must_use]
    pub fn visible_entries(&self) -> Vec<&SettingEntry> {
        let q = self.search_query.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| {
                if !self.buddy_installed && (e.category == "buddy" || e.key == "display.biome") {
                    return false;
                }
                if !q.is_empty() {
                    e.key.to_ascii_lowercase().contains(&q)
                        || e.label.to_ascii_lowercase().contains(&q)
                        || e.description.to_ascii_lowercase().contains(&q)
                        || e.category.to_ascii_lowercase().contains(&q)
                } else {
                    self.active_category == "all" || e.category == self.active_category
                }
            })
            .collect()
    }

    /// Validates and updates a setting value, bumping `config_rev` and appending an undo entry.
    pub fn set_value(&mut self, key: &str, value: Value, ts_ms: u64) -> Result<u64, SettingsError> {
        let Some(entry) = self.entries.iter_mut().find(|e| e.key == key) else {
            return Err(SettingsError::NotFound(key.to_owned()));
        };
        if entry.read_only || entry.widget == SettingWidget::ReadOnly {
            return Err(SettingsError::ReadOnly(key.to_owned()));
        }
        if entry.secret || entry.widget == SettingWidget::Secret {
            match &value {
                Value::Null => {}
                Value::String(s) if is_valid_secret_ref(s) => {}
                _ => return Err(SettingsError::RawSecretRejected(key.to_owned())),
            }
        }
        validate_entry_value(entry, &value)?;

        let old_value = std::mem::replace(&mut entry.current_value, value.clone());
        self.config_rev = self.config_rev.saturating_add(1);
        self.history.push(ConfigHistoryEntry {
            rev: self.config_rev,
            key: key.to_owned(),
            old_value,
            new_value: value,
            ts_ms,
        });
        Ok(self.config_rev)
    }

    /// Undoes the most recent config write and restores the previous value, advancing
    /// `config_rev` monotonically per `CHARTER.md` §7.
    pub fn undo_last(&mut self) -> Option<ConfigHistoryEntry> {
        let last = self.history.pop()?;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == last.key) {
            entry.current_value = last.old_value.clone();
        }
        self.config_rev = self.config_rev.saturating_add(1);
        Some(last)
    }

    fn ensure_category(&mut self, id: &str, label: &str, order: u32) {
        if !self.categories.iter().any(|c| c.id == id) {
            self.categories.push(SettingCategory {
                id: id.to_owned(),
                label: label.to_owned(),
                order,
            });
            self.categories
                .sort_by(|a, b| a.order.cmp(&b.order).then(a.id.cmp(&b.id)));
        }
    }

    fn upsert_entry(&mut self, mut entry: SettingEntry) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.key == entry.key) {
            // Preserve valid user value across schema reloads without dropping overrides.
            let prev_valid = (!entry.secret
                || matches!(&existing.current_value, Value::Null)
                || existing
                    .current_value
                    .as_str()
                    .is_some_and(is_valid_secret_ref))
                && validate_entry_value(&entry, &existing.current_value).is_ok();
            if prev_valid && !existing.current_value.is_null() {
                entry.current_value = existing.current_value.clone();
            }
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Builds canonical quads for the centered `Cmd+/` Unified Searchable Settings modal.
    #[must_use]
    pub fn build_quads(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
    ) -> Vec<SceneQuad> {
        if !self.is_open {
            return Vec::new();
        }
        let t = &theme.tokens;
        let modal_w = 780.0_f64.min((viewport_w - 64.0).max(240.0));
        let modal_h = 560.0_f64.min((viewport_h - 96.0).max(200.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let my = ((viewport_h - modal_h) * 0.5).floor();
        let rail_w = 196.0_f64.min(modal_w * 0.32);

        let mut quads = vec![
            SceneQuad::new(
                "settings_view",
                "overlay",
                mx,
                my,
                modal_w,
                modal_h,
                t.panel,
            ),
            SceneQuad::new(
                "settings_header",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                32.0,
                t.panel_2,
            ),
            SceneQuad::new(
                "settings_search_bar",
                "settings_search",
                mx + 12.0,
                my + 42.0,
                modal_w - 24.0,
                28.0,
                t.term_bg,
            ),
            SceneQuad::new(
                "settings_category_rail",
                "decoration",
                mx + 2.0,
                my + 78.0,
                rail_w,
                (modal_h - 82.0).max(32.0),
                t.surface,
            ),
        ];

        for (idx, cat) in self.categories.iter().take(9).enumerate() {
            let cy = my + 86.0 + (idx as f64) * 28.0;
            if cy + 24.0 > my + modal_h - 8.0 {
                break;
            }
            let active = self.search_query.is_empty() && self.active_category == cat.id;
            quads.push(SceneQuad::new(
                format!("settings_cat_{}", cat.id),
                "settings_category",
                mx + 10.0,
                cy,
                rail_w - 16.0,
                24.0,
                if active { t.panel_2 } else { t.surface },
            ));
        }

        let main_x = mx + rail_w + 14.0;
        let main_w = (modal_w - rail_w - 26.0).max(40.0);
        for (idx, entry) in self.visible_entries().iter().take(10).enumerate() {
            let ry = my + 86.0 + (idx as f64) * 44.0;
            if ry + 38.0 > my + modal_h - 8.0 {
                break;
            }
            quads.push(SceneQuad::new(
                format!("settings_row_{}", entry.key),
                "settings_row",
                main_x,
                ry,
                main_w,
                38.0,
                t.panel_2,
            ));
            quads.push(SceneQuad::new(
                format!("settings_ctrl_{}", entry.key),
                "decoration",
                main_x + main_w - 84.0,
                ry + 9.0,
                74.0,
                20.0,
                if entry.read_only {
                    t.surface
                } else if entry.secret {
                    t.warn
                } else {
                    t.accent
                },
            ));
        }

        quads
    }

    /// Appends the centered `780px` Unified OwO Settings modal (`Cmd+/`) with `0xProto` text,
    /// versioned `config_rev` bar (`Undo`/`Rollback`), search box, `170px` category rail,
    /// and interactive setting rows to `scene` and `hit_rects`.
    pub fn append_settings_modal_scene(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !self.is_open
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w < 120.0
            || viewport_h < 120.0
        {
            return;
        }
        let t = &theme.tokens;

        let modal_w = (viewport_w - 48.0).clamp(0.0, 780.0).min(viewport_w);
        let modal_h = (viewport_h - 64.0).clamp(0.0, 580.0).min(viewport_h);
        if modal_w < 120.0 || modal_h < 120.0 {
            return;
        }

        scene.push_quad(SceneQuad::new(
            "settings_scrim",
            "scrim",
            0.0,
            0.0,
            viewport_w,
            viewport_h,
            ColorRgba::rgba(0, 0, 0, 150),
        ));

        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let my = ((viewport_h - modal_h) * 0.5).floor();

        let modal_quad = SceneQuad::new(
            "settings_view",
            "overlay",
            mx,
            my,
            modal_w,
            modal_h,
            t.panel,
        )
        .with_border(t.border_hi, 2.0)
        .with_shadow(8.0, 8.0, 190);
        hit_rects.push(modal_quad.to_layout_rect());
        scene.push_quad(modal_quad);

        // Header bar
        let hdr_h = 36.0;
        scene.push_quad(
            SceneQuad::new(
                "settings_header",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                hdr_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_text(SceneText {
            id: "settings_title".into(),
            x: mx + 14.0,
            y: my + 8.0,
            width: (modal_w - 56.0).clamp(40.0, 240.0),
            height: 22.0,
            text: "UNIFIED OWO SETTINGS".into(),
            font_size: 11.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });
        if modal_w >= 400.0 {
            scene.push_quad(
                SceneQuad::new(
                    "settings_shortcut_pill",
                    "decoration",
                    mx + 258.0,
                    my + 10.0,
                    94.0,
                    18.0,
                    t.surface,
                )
                .with_border(t.border, 1.0),
            );
            scene.push_text(SceneText {
                id: "settings_shortcut_txt".into(),
                x: mx + 260.0,
                y: my + 10.0,
                width: 90.0,
                height: 18.0,
                text: "⌘/ · ⌘1-9".into(),
                font_size: 9.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });
        }

        let close_quad = SceneQuad::new(
            "settings_close",
            "modal_close",
            mx + modal_w - 34.0,
            my + 8.0,
            24.0,
            24.0,
            t.surface,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(close_quad.to_layout_rect());
        scene.push_quad(close_quad);
        scene.push_text(SceneText {
            id: "settings_close_glyph".into(),
            x: mx + modal_w - 34.0,
            y: my + 8.0,
            width: 24.0,
            height: 24.0,
            text: "×".into(),
            font_size: 12.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        // Versioned config bar: SQLite WAL · config_rev #N + Undo + Rollback
        let db_y = my + hdr_h + 2.0;
        let db_h = 30.0;
        scene.push_quad(
            SceneQuad::new(
                "settings_dbbar",
                "decoration",
                mx + 2.0,
                db_y,
                modal_w - 4.0,
                db_h,
                t.surface,
            )
            .with_border(t.border, 1.0),
        );
        scene.push_text(SceneText {
            id: "settings_dbbar_txt".into(),
            x: mx + 14.0,
            y: db_y + 6.0,
            width: (modal_w - 190.0).max(20.0),
            height: 18.0,
            text: format!(
                "SQLite WAL · config_rev #{} · {} snapshots",
                self.config_rev,
                self.history.len()
            ),
            font_size: 9.5,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        let has_hist = !self.history.is_empty();
        let rb_w = 78.0;
        let undo_w = 60.0;
        let rb_x = mx + modal_w - 14.0 - rb_w;
        let undo_x = rb_x - 8.0 - undo_w;

        let undo_quad = SceneQuad::new(
            "settings_undo",
            "settings_action",
            undo_x,
            db_y + 4.0,
            undo_w,
            22.0,
            if has_hist { t.accent } else { t.panel_2 },
        )
        .with_border(if has_hist { t.accent } else { t.border }, 1.0);
        hit_rects.push(undo_quad.to_layout_rect());
        scene.push_quad(undo_quad);
        scene.push_text(SceneText {
            id: "settings_undo_txt".into(),
            x: undo_x + 2.0,
            y: db_y + 5.0,
            width: undo_w - 4.0,
            height: 20.0,
            text: "Undo".into(),
            font_size: 9.5,
            bold: true,
            color: if has_hist { t.bg } else { t.muted },
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        let rb_quad = SceneQuad::new(
            "settings_rollback",
            "settings_action",
            rb_x,
            db_y + 4.0,
            rb_w,
            22.0,
            t.panel_2,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(rb_quad.to_layout_rect());
        scene.push_quad(rb_quad);
        scene.push_text(SceneText {
            id: "settings_rollback_txt".into(),
            x: rb_x + 2.0,
            y: db_y + 5.0,
            width: rb_w - 4.0,
            height: 20.0,
            text: "Rollback".into(),
            font_size: 9.5,
            bold: true,
            color: if has_hist { t.text } else { t.muted },
            align: TextAlign::Center,
            z_layer: crate::render_target::Z_PANEL,
        });

        // Search input box
        let search_y = db_y + db_h + 8.0;
        let search_h = 30.0;
        let search_quad = SceneQuad::new(
            "settings_search",
            "settings_search",
            mx + 12.0,
            search_y,
            modal_w - 24.0,
            search_h,
            t.term_bg,
        )
        .with_border(t.border, 1.0);
        hit_rects.push(search_quad.to_layout_rect());
        scene.push_quad(search_quad);
        let search_text = if self.search_query.is_empty() {
            "Search settings...".to_owned()
        } else {
            self.search_query.clone()
        };
        scene.push_text(SceneText {
            id: "settings_search_txt".into(),
            x: mx + 22.0,
            y: search_y + 5.0,
            width: (modal_w - 44.0).max(20.0),
            height: 20.0,
            text: search_text,
            font_size: 10.0,
            bold: false,
            color: if self.search_query.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        // Left 170px category rail + Right settings rows
        let body_y = search_y + search_h + 10.0;
        let body_h = (my + modal_h - 10.0 - body_y).max(60.0);
        let rail_w = 170.0_f64.min(modal_w * 0.30);
        let rail_x = mx + 12.0;

        scene.push_quad(
            SceneQuad::new(
                "settings_category_rail",
                "decoration",
                rail_x,
                body_y,
                rail_w,
                body_h,
                t.surface,
            )
            .with_border(t.border, 1.0),
        );

        let all_active = self.search_query.is_empty() && self.active_category == "all";
        let cat_h = 26.0;
        let all_quad = SceneQuad::new(
            "settings_cat_all",
            "settings_category",
            rail_x + 6.0,
            body_y + 6.0,
            rail_w - 12.0,
            cat_h,
            if all_active { t.panel_2 } else { t.surface },
        )
        .with_border(if all_active { t.accent } else { t.border }, 1.0);
        hit_rects.push(all_quad.to_layout_rect());
        scene.push_quad(all_quad);
        scene.push_text(SceneText {
            id: "settings_cat_all_lbl".into(),
            x: rail_x + 12.0,
            y: body_y + 8.0,
            width: rail_w - 24.0,
            height: 20.0,
            text: "All Settings".into(),
            font_size: 10.0,
            bold: true,
            color: if all_active { t.text } else { t.muted },
            align: TextAlign::Left,
            z_layer: crate::render_target::Z_PANEL,
        });

        for (idx, cat) in self.categories.iter().take(9).enumerate() {
            let cy = body_y + 6.0 + ((idx + 1) as f64) * (cat_h + 4.0);
            if cy + cat_h > body_y + body_h - 4.0 {
                break;
            }
            let is_active = self.search_query.is_empty() && self.active_category == cat.id;
            let cat_quad = SceneQuad::new(
                format!("settings_cat_{}", cat.id),
                "settings_category",
                rail_x + 6.0,
                cy,
                rail_w - 12.0,
                cat_h,
                if is_active { t.panel_2 } else { t.surface },
            )
            .with_border(if is_active { t.accent } else { t.border }, 1.0);
            hit_rects.push(cat_quad.to_layout_rect());
            scene.push_quad(cat_quad);
            scene.push_text(SceneText {
                id: format!("settings_cat_{}_lbl", cat.id),
                x: rail_x + 12.0,
                y: cy + 3.0,
                width: (rail_w - 52.0).max(16.0),
                height: 20.0,
                text: cat.label.clone(),
                font_size: 10.0,
                bold: true,
                color: if is_active { t.text } else { t.muted },
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            scene.push_text(SceneText {
                id: format!("settings_cat_{}_kb", cat.id),
                x: rail_x + rail_w - 42.0,
                y: cy + 3.0,
                width: 30.0,
                height: 20.0,
                text: format!("⌘{}", idx + 1),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: crate::render_target::Z_PANEL,
            });
        }

        // Right settings rows
        let main_x = rail_x + rail_w + 12.0;
        let main_w = (mx + modal_w - 12.0 - main_x).max(60.0);
        let row_h = 56.0;
        let mut ry = body_y;
        let max_desc_chars = ((main_w - 188.0) / 6.2).floor().max(16.0) as usize;

        for entry in self.visible_entries() {
            if ry + row_h > body_y + body_h {
                break;
            }
            let row_id = format!("settings_row_{}", entry.key);
            let row_quad = SceneQuad::new(
                &row_id,
                "settings_row",
                main_x,
                ry,
                main_w,
                row_h,
                t.surface,
            )
            .with_border(t.border, 1.0);
            hit_rects.push(row_quad.to_layout_rect());
            scene.push_quad(row_quad);

            // Key + bold 11px label
            scene.push_text(SceneText {
                id: format!("{row_id}_lbl"),
                x: main_x + 10.0,
                y: ry + 6.0,
                width: (main_w - 196.0).max(80.0),
                height: 16.0,
                text: format!("{} ({})", entry.label, entry.key),
                font_size: 11.0,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });
            // Muted 10px description
            scene.push_text(SceneText {
                id: format!("{row_id}_desc"),
                x: main_x + 10.0,
                y: ry + 26.0,
                width: (main_w - 196.0).max(80.0),
                height: 18.0,
                text: truncate_setting_text(&entry.description, max_desc_chars),
                font_size: 10.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: crate::render_target::Z_PANEL,
            });

            // Scope / reversibility badge
            let badge_txt = format_scope_badge(entry);
            let ctrl_w = 92.0_f64.min((main_w - 20.0).max(28.0));
            let ctrl_x = (main_x + main_w - 10.0 - ctrl_w).max(main_x + 8.0);
            let badge_w = (badge_txt.len() as f64 * 5.6 + 12.0)
                .clamp(32.0, 96.0)
                .min((ctrl_x - main_x - 16.0).max(24.0));
            let badge_x = (ctrl_x - 8.0 - badge_w).max(main_x + 8.0);
            scene.push_quad(
                SceneQuad::new(
                    format!("{row_id}_badge"),
                    "decoration",
                    badge_x,
                    ry + 17.0,
                    badge_w,
                    20.0,
                    t.panel_2,
                )
                .with_border(t.border, 1.0),
            );
            scene.push_text(SceneText {
                id: format!("{row_id}_badge_txt"),
                x: badge_x + 2.0,
                y: ry + 18.0,
                width: badge_w - 4.0,
                height: 18.0,
                text: badge_txt,
                font_size: 8.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });

            // Interactive widget pill (ON/OFF toggle, enum cycle chip, or redacted/RO pill)
            let (ctrl_label, ctrl_bg, ctrl_border, ctrl_fg) = setting_widget_style(entry, theme);
            scene.push_quad(
                SceneQuad::new(
                    format!("settings_ctrl_{}", entry.key),
                    "decoration",
                    ctrl_x,
                    ry + 15.0,
                    ctrl_w,
                    24.0,
                    ctrl_bg,
                )
                .with_border(ctrl_border, 1.0),
            );
            scene.push_text(SceneText {
                id: format!("settings_ctrl_txt_{}", entry.key),
                x: ctrl_x + 4.0,
                y: ry + 16.0,
                width: ctrl_w - 8.0,
                height: 22.0,
                text: truncate_setting_text(&ctrl_label, 12),
                font_size: 9.5,
                bold: true,
                color: ctrl_fg,
                align: TextAlign::Center,
                z_layer: crate::render_target::Z_PANEL,
            });

            ry += row_h + 6.0;
        }
    }
}

fn format_scope_badge(entry: &SettingEntry) -> String {
    let scope = match entry.scope {
        SettingScope::Global => "GLOBAL",
        SettingScope::Product => "PRODUCT",
        SettingScope::Workspace => "WORKSPACE",
        SettingScope::Session => "SESSION",
    };
    if entry.secret || entry.widget == SettingWidget::Secret {
        format!("{scope} · SEC")
    } else if entry.read_only || entry.widget == SettingWidget::ReadOnly {
        format!("{scope} · RO")
    } else {
        scope.to_owned()
    }
}

fn setting_widget_style(
    entry: &SettingEntry,
    theme: &ResolvedTheme,
) -> (String, ColorRgba, ColorRgba, ColorRgba) {
    let t = &theme.tokens;
    if entry.secret || entry.widget == SettingWidget::Secret {
        return (entry.display_value(), t.panel_2, t.warn, t.warn);
    }
    if entry.read_only || entry.widget == SettingWidget::ReadOnly {
        return (entry.display_value(), t.panel_2, t.border, t.muted);
    }
    match entry.widget {
        SettingWidget::Toggle => {
            let on = entry.current_value.as_bool().unwrap_or(false);
            if on {
                ("ON".to_owned(), t.ok, t.ok, t.bg)
            } else {
                ("OFF".to_owned(), t.panel_2, t.border, t.text)
            }
        }
        SettingWidget::Select => (
            format!("{} ▾", entry.display_value()),
            t.panel_2,
            t.accent,
            t.accent,
        ),
        _ => (entry.display_value(), t.panel_2, t.border_hi, t.text),
    }
}

fn truncate_setting_text(text: &str, max_chars: usize) -> String {
    let max_c = max_chars.max(4);
    if text.chars().count() <= max_c {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_c.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn validate_entry_value(entry: &SettingEntry, value: &Value) -> Result<(), SettingsError> {
    if !entry.options.is_empty() {
        let Some(s) = value.as_str() else {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' must be one of {:?}",
                entry.key, entry.options
            )));
        };
        if !entry.options.iter().any(|opt| opt == s) {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' value '{s}' is not in {:?}",
                entry.key, entry.options
            )));
        }
        return Ok(());
    }
    match entry.value_type.as_str() {
        "boolean" | "bool" if !value.is_boolean() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a boolean",
                entry.key
            )));
        }
        "integer" => {
            let Some(num) = value.as_i64() else {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects an integer",
                    entry.key
                )));
            };
            check_bounds(&entry.key, num as f64, entry.min, entry.max)?;
        }
        "number" => {
            let Some(num) = value.as_f64() else {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects a number",
                    entry.key
                )));
            };
            check_bounds(&entry.key, num, entry.min, entry.max)?;
        }
        "string_array" => match value.as_array() {
            Some(items) if items.iter().all(Value::is_string) => {}
            _ => {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects a JSON array of strings",
                    entry.key
                )));
            }
        },
        "array" if !value.is_array() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a JSON array",
                entry.key
            )));
        }
        "string" if !value.is_string() && !value.is_null() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a string",
                entry.key
            )));
        }
        "object" if !value.is_object() && !value.is_null() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a JSON object",
                entry.key
            )));
        }
        _ => {}
    }
    Ok(())
}

fn check_bounds(
    key: &str,
    v: f64,
    min: Option<f64>,
    max: Option<f64>,
) -> Result<(), SettingsError> {
    if !v.is_finite() {
        return Err(SettingsError::InvalidValue(format!(
            "'{key}' must be finite"
        )));
    }
    if let Some(lo) = min {
        if v < lo {
            return Err(SettingsError::InvalidValue(format!(
                "'{key}' value {v} is below minimum {lo}"
            )));
        }
    }
    if let Some(hi) = max {
        if v > hi {
            return Err(SettingsError::InvalidValue(format!(
                "'{key}' value {v} exceeds maximum {hi}"
            )));
        }
    }
    Ok(())
}

fn parse_config_value_type(raw: Option<&Value>) -> (String, Vec<String>, Option<f64>, Option<f64>) {
    match raw {
        Some(Value::String(s)) => (s.to_ascii_lowercase(), Vec::new(), None, None),
        Some(Value::Object(map)) => {
            if let Some(arr) = map.get("enum").and_then(Value::as_array) {
                let opts = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                return ("enum".to_owned(), opts, None, None);
            }
            if let Some(int_obj) = map.get("integer").and_then(Value::as_object) {
                let min = int_obj.get("min").and_then(Value::as_f64);
                let max = int_obj.get("max").and_then(Value::as_f64);
                return ("integer".to_owned(), Vec::new(), min, max);
            }
            if let Some(flt_obj) = map.get("float").and_then(Value::as_object) {
                let min = flt_obj.get("min").and_then(Value::as_f64);
                let max = flt_obj.get("max").and_then(Value::as_f64);
                return ("number".to_owned(), Vec::new(), min, max);
            }
            ("string".to_owned(), Vec::new(), None, None)
        }
        _ => ("string".to_owned(), Vec::new(), None, None),
    }
}

fn is_valid_secret_ref(raw: &str) -> bool {
    let Some(rest) = raw
        .strip_prefix("keychain://")
        .or_else(|| raw.strip_prefix("x-owo-secret-ref://"))
    else {
        return false;
    };
    let mut parts = rest.split('/');
    let Some(service) = parts.next() else {
        return false;
    };
    let Some(account) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && !service.is_empty()
        && !account.is_empty()
        && !service.chars().any(char::is_whitespace)
        && !account.chars().any(char::is_whitespace)
}

fn sanitize_default_value(val: Option<Value>, is_secret: bool) -> Option<Value> {
    if !is_secret {
        return val;
    }
    match val {
        Some(Value::String(s)) if is_valid_secret_ref(&s) => Some(Value::String(s)),
        _ => None,
    }
}

fn category_from_key(key: &str) -> String {
    key.split('.')
        .next()
        .unwrap_or("general")
        .to_ascii_lowercase()
}

fn default_category_order(cat: &str) -> u32 {
    match cat {
        "display" => 10,
        "auth" => 20,
        "mux" => 30,
        "hardware" | "hw" => 40,
        "speak" => 50,
        "macros" => 60,
        "buddy" => 70,
        "owod" => 80,
        _ => 90,
    }
}

fn title_case(raw: &str) -> String {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn label_from_key(key: &str) -> String {
    key.split('.')
        .next_back()
        .unwrap_or(key)
        .split('_')
        .map(title_case)
        .collect::<Vec<_>>()
        .join(" ")
}

fn key_looks_secret(key: &str, value_type: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace('-', "_");
    let always_secret = lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("passphrase")
        || lower.contains("credential")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("private_key")
        || lower.contains("access_key")
        || lower.contains("signing_key")
        || lower.contains("authorization")
        || lower.contains("cookie")
        || lower.contains("bearer");
    if always_secret {
        return true;
    }
    matches!(value_type, "string" | "secret")
        && (lower.ends_with("token") || lower.contains("_token"))
}
