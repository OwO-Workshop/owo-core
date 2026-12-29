// SPDX-License-Identifier: Apache-2.0

//! Lean 13-tool `AbilityManifest`, compact `PrintViewState` (`<= 4_096` B JSON) builder,
//! and `PrintService` action dispatcher for `owo-printd`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};
use thiserror::Error;

pub use owo_ctl::model::{
    AbilityManifest, CommandSpec, EventSpec, Reversibility, RiskTier, SurfaceSpec,
};

use crate::core::backend::{CameraShmSession, PrinterBackend};
use crate::core::domain::{
    AmsMapping, AmsSlotRef, LightMode, MAX_TELEMETRY_AGE, PrinterCommand, PrinterModel,
    PrinterTelemetry, ProjectFileRequest, SpeedProfile, UploadTarget,
};
use crate::core::error::PrintError;
use crate::core::safety::TempCaps;
use crate::job_prep::{
    JobPrepError, StartJobReservations, filter_trays_for_use_ams, plan_slice_matched_tray,
    plan_start_job_ams, plan_vortek_slots_for_plate, tray_source_ids, validate_commit_state,
    validate_use_ams_against_mapping,
};
use crate::models::ModelLibrary;
use crate::shm_camera::ShmCameraWriter;
use crate::slicer::backend::StagingDir;
use crate::slicer::{
    PartFilament, PlateError, SliceRequest, SlicerBackend, VerifiedJobArchive, VerifyJobOptions,
    build_objects, canonicalize_output_path, loaded_trays, match_tray_by_color,
    model_settings_config, scan_preset_json_files, seed_default_h2c_presets, seed_h2c_presets,
    stage_with_model_settings, unique_slice_output_path, verify_job_archive,
};

/// Canonical `owod` service identifier.
pub const PRINT_SERVICE_ID: &str = "print";

/// Maximum concurrent `stream.open` SHM camera feeds owned by one `PrintService`.
pub const MAX_CAMERA_SHM_STREAMS: usize = 16;

/// Canonical `owod` `StateTable` key for the default printer status alias.
pub const PRINT_STATUS_STATE_KEY: &str = "print.status";

/// Builds the canonical per-printer `StateTable` key (`print.status.<device_id>`).
#[must_use]
pub fn print_status_state_key(device_id: &str) -> String {
    format!("{PRINT_STATUS_STATE_KEY}.{device_id}")
}

/// Maximum serialized JSON byte size for `print.status` (`4 KiB`, matching `owo-ctl` / `owo-mux`).
pub const PRINT_STATE_MAX_BYTES: usize = owo_ctl::MAX_STATE_PAYLOAD_BYTES;

const MAX_STATUS_HMS_ALERTS: usize = 8;
const MAX_STATUS_HMS_MESSAGE_BYTES: usize = 128;
const MAX_STATUS_ID_BYTES: usize = 64;
const MAX_STATUS_TEXT_BYTES: usize = 128;
const MAX_STATUS_STATE_BYTES: usize = 64;

/// Canonical list of all 13 lean OwO Print v2 ability command names.
pub const PRINT_TOOL_NAMES: [&str; 13] = [
    "print.list_printers",
    "print.get_status",
    "print.get_camera_frame",
    "print.list_models",
    "print.list_profiles",
    "print.slice",
    "print.start_job",
    "print.pause_job",
    "print.resume_job",
    "print.cancel_job",
    "print.set_temperatures",
    "print.set_speed",
    "print.control_aux",
];

fn empty_object_schema() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), Value::Object(Map::new()));
    map
}

fn object_schema(properties: Value, required: &[&str]) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), properties);
    if !required.is_empty() {
        map.insert(
            "required".to_owned(),
            Value::Array(
                required
                    .iter()
                    .map(|s| Value::String((*s).to_owned()))
                    .collect(),
            ),
        );
    }
    map
}

fn cmd(
    name: &str,
    description: &str,
    input_schema: Map<String, Value>,
    risk_tier: RiskTier,
    requires_approval: bool,
    idempotent: bool,
    reversibility: Option<Reversibility>,
) -> CommandSpec {
    CommandSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema: empty_object_schema(),
        risk_tier,
        requires_approval,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: None,
        reversibility,
        extra: Map::new(),
    }
}

/// Builds the canonical lean 13-tool `owo_ctl::model::AbilityManifest` for `owo-printd`.
#[must_use]
pub fn print_ability_manifest() -> AbilityManifest {
    let commands = vec![
        cmd(
            "print.list_printers",
            "List configured LAN 3D printers and their connection status.",
            empty_object_schema(),
            RiskTier::ReadOnly,
            false,
            true,
            None,
        ),
        cmd(
            "print.get_status",
            "Get live printer telemetry, temperatures, active job, and loaded AMS trays.",
            object_schema(json!({ "printer_id": { "type": "string" } }), &[]),
            RiskTier::ReadOnly,
            false,
            true,
            None,
        ),
        cmd(
            "print.get_camera_frame",
            "Get metadata for the latest local printer bed camera frame.",
            object_schema(json!({ "printer_id": { "type": "string" } }), &[]),
            RiskTier::ReadOnly,
            false,
            true,
            None,
        ),
        cmd(
            "print.list_models",
            "List local 3D models (.stl, .3mf, .step) with optional case-insensitive token query.",
            object_schema(json!({ "query": { "type": "string" } }), &[]),
            RiskTier::ReadOnly,
            false,
            true,
            None,
        ),
        cmd(
            "print.list_profiles",
            "List available local slicer machine, process, and filament preset profiles.",
            empty_object_schema(),
            RiskTier::ReadOnly,
            false,
            true,
            None,
        ),
        cmd(
            "print.slice",
            "Slice a local 3D model into a .gcode.3mf archive, resolving optional color hints to a loaded AMS tray.",
            object_schema(
                json!({
                    "model": { "type": "string" },
                    "printer_id": { "type": "string" },
                    "color": { "type": "string" },
                    "material": { "type": "string" },
                    "output_path": { "type": "string" },
                    "use_ams": { "type": "boolean" },
                    "part_filaments": { "type": "array", "items": { "type": "string" } }
                }),
                &["model"],
            ),
            RiskTier::Write,
            false,
            false,
            Some(Reversibility::Reversible),
        ),
        cmd(
            "print.start_job",
            "Upload a sliced .gcode.3mf file to the printer and start printing.",
            object_schema(
                json!({
                    "printer_id": { "type": "string" },
                    "file": { "type": "string" },
                    "plate_index": { "type": "integer", "minimum": 1 },
                    "ams_id": { "type": "integer", "minimum": 0 },
                    "slot_id": { "type": "integer", "minimum": 0 },
                    "use_ams": { "type": "boolean" }
                }),
                &["file"],
            ),
            RiskTier::Physical,
            true,
            false,
            Some(Reversibility::Compensatable),
        ),
        cmd(
            "print.pause_job",
            "Pause the currently running print job.",
            object_schema(json!({ "printer_id": { "type": "string" } }), &[]),
            RiskTier::Write,
            false,
            true,
            Some(Reversibility::Reversible),
        ),
        cmd(
            "print.resume_job",
            "Resume a paused print job.",
            object_schema(json!({ "printer_id": { "type": "string" } }), &[]),
            RiskTier::Write,
            false,
            true,
            Some(Reversibility::Reversible),
        ),
        cmd(
            "print.cancel_job",
            "Cancel and stop the active print job.",
            object_schema(json!({ "printer_id": { "type": "string" } }), &[]),
            RiskTier::Physical,
            true,
            true,
            Some(Reversibility::Irreversible),
        ),
        cmd(
            "print.set_temperatures",
            "Set nozzle, bed, or chamber target temperatures within hardware safety caps.",
            object_schema(
                json!({
                    "printer_id": { "type": "string" },
                    "extruder_index": { "type": "integer", "minimum": 0 },
                    "nozzle_c": { "type": "integer", "minimum": 0 },
                    "bed_c": { "type": "integer", "minimum": 0 },
                    "chamber_c": { "type": "integer", "minimum": 0 }
                }),
                &[],
            ),
            RiskTier::Physical,
            false,
            true,
            Some(Reversibility::Reversible),
        ),
        cmd(
            "print.set_speed",
            "Set the printer speed profile (silent, standard, sport, ludicrous).",
            object_schema(
                json!({
                    "printer_id": { "type": "string" },
                    "speed": { "type": "string", "enum": ["silent", "standard", "sport", "ludicrous"] }
                }),
                &["speed"],
            ),
            RiskTier::Write,
            false,
            true,
            Some(Reversibility::Reversible),
        ),
        cmd(
            "print.control_aux",
            "Control printer auxiliary peripherals such as chamber lighting.",
            object_schema(
                json!({
                    "printer_id": { "type": "string" },
                    "chamber_light": { "type": "string", "enum": ["on", "off", "flashing"] }
                }),
                &[],
            ),
            RiskTier::Write,
            false,
            true,
            Some(Reversibility::Reversible),
        ),
    ];

    AbilityManifest {
        commands,
        events: vec![EventSpec {
            topic: PRINT_STATUS_STATE_KEY.to_owned(),
            description: "Printer coarse state and fault transition events.".to_owned(),
            payload_schema: None,
            extra: Map::new(),
        }],
        surfaces: vec![SurfaceSpec {
            surface: "print".to_owned(),
            path: Some("view".to_owned()),
            title: "Print".to_owned(),
            description: "Read-only printer camera viewport and telemetry strip.".to_owned(),
            route_params: vec!["device_id".to_owned()],
            supports_capture: false,
            supports_inject: false,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Builds a compact `print.status` JSON payload matching `owo-mux`'s `PrintViewState` schema
/// and guaranteed to serialize within `<= 4_096` bytes.
#[must_use]
pub fn build_print_view_state_payload(
    device_id: &str,
    device_name: &str,
    telemetry: Option<&PrinterTelemetry>,
) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "device_id".to_owned(),
        Value::String(truncate_utf8_bytes(device_id, MAX_STATUS_ID_BYTES).to_owned()),
    );
    map.insert(
        "device_name".to_owned(),
        Value::String(truncate_utf8_bytes(device_name, MAX_STATUS_TEXT_BYTES).to_owned()),
    );

    let Some(t) = telemetry else {
        map.insert("state".to_owned(), Value::String("offline".to_owned()));
        map.insert("ams".to_owned(), Value::Array(Vec::new()));
        return map;
    };

    let raw_state = match t.gcode_state.as_str() {
        "running" => "printing",
        "pause" => "paused",
        other => other,
    };
    map.insert(
        "state".to_owned(),
        Value::String(truncate_utf8_bytes(raw_state, MAX_STATUS_STATE_BYTES).to_owned()),
    );
    map.insert(
        "stage".to_owned(),
        Value::String(
            truncate_utf8_bytes(t.gcode_state.as_str(), MAX_STATUS_STATE_BYTES).to_owned(),
        ),
    );
    if let Some(pct) = t.print_percent {
        map.insert("progress_pct".to_owned(), json!(pct.min(100)));
    }
    if let Some(cur) = t.layer_num {
        map.insert("layer_current".to_owned(), json!(cur));
    }
    if let Some(tot) = t.total_layer_num {
        map.insert("layer_total".to_owned(), json!(tot));
    }
    if let Some(rem) = t.remaining_minutes {
        map.insert("remaining_mins".to_owned(), json!(rem));
    }
    if let Some(active_noz) = t
        .nozzles
        .iter()
        .find(|n| n.is_active)
        .or_else(|| t.nozzles.first())
    {
        map.insert("nozzle_c".to_owned(), json!(active_noz.temp_c));
        map.insert(
            "nozzle_target_c".to_owned(),
            json!(active_noz.target_temp_c),
        );
    }
    if let Some(bed) = t.bed_temp_c {
        map.insert("bed_c".to_owned(), json!(bed));
    }
    if let Some(bed_t) = t.bed_target_temp_c {
        map.insert("bed_target_c".to_owned(), json!(bed_t));
    }
    if let Some(job) = t.subtask_name.as_deref().or(t.gcode_file.as_deref()) {
        let trimmed = job.trim();
        if !trimmed.is_empty() {
            map.insert(
                "active_job".to_owned(),
                Value::String(truncate_utf8_bytes(trimmed, MAX_STATUS_TEXT_BYTES).to_owned()),
            );
        }
    }

    let mut ams_slots = Vec::new();
    for unit in &t.ams_units {
        for tray in &unit.trays {
            if ams_slots.len() >= 16 {
                break;
            }
            let slot_num = unit
                .id
                .saturating_mul(4)
                .saturating_add(tray.id)
                .saturating_add(1);
            let material = tray.material.as_deref().unwrap_or("PLA");
            let raw_color = tray.color_rgba.as_deref().unwrap_or("CCCCCCFF");
            let color_hex = normalize_hex_color(raw_color);
            let mut slot_obj = Map::new();
            slot_obj.insert("slot".to_owned(), json!(slot_num));
            slot_obj.insert("material".to_owned(), Value::String(material.to_owned()));
            slot_obj.insert("color".to_owned(), Value::String(color_hex));
            if let Some(rem) = tray.remain_percent {
                slot_obj.insert("remaining_pct".to_owned(), json!(rem.min(100)));
            }
            ams_slots.push(Value::Object(slot_obj));
        }
    }
    map.insert("ams".to_owned(), Value::Array(ams_slots));

    if let Some(code) = t.print_error.filter(|&c| c != 0) {
        map.insert(
            "print_error".to_owned(),
            Value::String(format!("{code:08X}")),
        );
    }
    if !t.hms_alerts.is_empty() {
        let alerts: Vec<Value> = t
            .hms_alerts
            .iter()
            .take(MAX_STATUS_HMS_ALERTS)
            .map(|alert| {
                let mut obj = Map::new();
                obj.insert("code".to_owned(), Value::String(alert.formatted_code()));
                obj.insert("severity".to_owned(), json!(alert.severity));
                if let Some(msg) = alert
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    obj.insert(
                        "message".to_owned(),
                        Value::String(
                            truncate_utf8_bytes(msg, MAX_STATUS_HMS_MESSAGE_BYTES).to_owned(),
                        ),
                    );
                }
                Value::Object(obj)
            })
            .collect();
        map.insert("hms_alerts".to_owned(), Value::Array(alerts));
    }

    let mut out = owo_ctl::PrintStatusProjection::from_map(&map).to_map();
    if let Some(age) = t.age() {
        // Keep `state.publish` payloads deterministic across idle MQTT heartbeats (`StateEntry.updated_at_unix_ms`
        // already timestamps each snapshot in `owod`).
        out.insert(
            "telemetry_stale".to_owned(),
            Value::Bool(age > MAX_TELEMETRY_AGE),
        );
        owo_ctl::shed_print_status_budget(&mut out);
    }
    out
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    &raw[..raw.floor_char_boundary(max_bytes)]
}

fn normalize_hex_color(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() >= 6 && trimmed[0..6].bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("#{}", trimmed[0..6].to_ascii_uppercase())
    } else {
        "#CCCCCC".to_owned()
    }
}

/// Error returned by `PrintService::handle_call`.
#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("invalid_params: {0}")]
    InvalidParams(String),
    #[error("method_not_found: {0}")]
    MethodNotFound(String),
    #[error("unavailable: {0}")]
    NotFound(String),
    #[error("policy_denied: {0}")]
    PolicyDenied(String),
    #[error("failed: {0}")]
    Failed(String),
}

impl ServiceError {
    /// Returns the canonical `owo-ctl` [`owo_ctl::error::ErrorCode`] for this error.
    #[must_use]
    pub const fn error_code(&self) -> owo_ctl::error::ErrorCode {
        match self {
            Self::InvalidParams(_) => owo_ctl::error::ErrorCode::InvalidParams,
            Self::MethodNotFound(_) => owo_ctl::error::ErrorCode::MethodNotFound,
            Self::NotFound(_) => owo_ctl::error::ErrorCode::Unavailable,
            Self::PolicyDenied(_) => owo_ctl::error::ErrorCode::PolicyDenied,
            Self::Failed(_) => owo_ctl::error::ErrorCode::InternalError,
        }
    }

    /// Returns the canonical `owo-ctl` `SCREAMING_SNAKE_CASE` `ErrorCode` wire string.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.error_code().as_str()
    }

    /// Maps a backend [`crate::core::error::PrintError`] into a wire [`ServiceError`], preserving
    /// `POLICY_DENIED` for macOS Local Network privacy blocks.
    #[must_use]
    pub fn from_print_error(err: crate::core::error::PrintError) -> Self {
        match err {
            crate::core::error::PrintError::LocalNetworkDenied(msg) => Self::PolicyDenied(msg),
            other => Self::Failed(other.to_string()),
        }
    }
}

fn map_job_prep_error(err: JobPrepError) -> ServiceError {
    match err {
        JobPrepError::InvalidParams(msg) => ServiceError::InvalidParams(msg),
        JobPrepError::InFlight(msg) => ServiceError::Failed(msg),
    }
}

/// Registered printer entry inside `PrintService`.
pub struct PrinterEntry {
    pub id: String,
    pub name: String,
    pub model: String,
    pub backend: Arc<dyn PrinterBackend>,
}

impl PrinterEntry {
    /// Parses `self.model` into a typed [`PrinterModel`].
    #[must_use]
    pub fn parsed_model(&self) -> PrinterModel {
        PrinterModel::parse(&self.model)
    }

    /// Derives per-model hardware heater safety ceilings for this printer.
    #[must_use]
    pub fn temp_caps(&self) -> TempCaps {
        TempCaps::for_model(&self.parsed_model())
    }
}

/// One reserved or live SHM camera feed owned by [`PrintService`].
enum CameraShmSlot {
    /// Slot reserved for `stream_id` before the backend session starts.
    Starting {
        /// Printer that will own this feed.
        printer_id: String,
        /// Writer mapped from the inbound `SCM_RIGHTS` SHM fd.
        writer: Arc<ShmCameraWriter>,
    },
    /// Backend session is writing frames into `writer`.
    Active {
        /// Printer that owns this feed.
        printer_id: String,
        /// Writer mapped from the inbound `SCM_RIGHTS` SHM fd.
        writer: Arc<ShmCameraWriter>,
        /// Stoppable camera session for this slot.
        session: CameraShmSession,
    },
}

impl CameraShmSlot {
    fn printer_id(&self) -> &str {
        match self {
            Self::Starting { printer_id, .. } | Self::Active { printer_id, .. } => printer_id,
        }
    }

    fn writer(&self) -> &Arc<ShmCameraWriter> {
        match self {
            Self::Starting { writer, .. } | Self::Active { writer, .. } => writer,
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Starting { .. } => false,
            Self::Active { session, .. } => session.is_finished(),
        }
    }

    fn stop(self) {
        if let Self::Active { mut session, .. } = self {
            session.stop();
        }
    }
}

/// Core `owo-printd` service handling all 13 `AbilityManifest` actions.
pub struct PrintService {
    printers: BTreeMap<String, PrinterEntry>,
    default_printer_id: Option<String>,
    models: ModelLibrary,
    slicer: Option<Arc<dyn SlicerBackend>>,
    profiles_dir: Option<PathBuf>,
    /// Live `stream.open` SHM camera feeds keyed by `stream_id`.
    camera_streams: Mutex<HashMap<u32, CameraShmSlot>>,
    /// Per-printer in-flight `start_job` reservations.
    start_jobs: StartJobReservations,
}

impl PrintService {
    /// Creates a new `PrintService` backed by a `ModelLibrary`.
    #[must_use]
    pub fn new(models: ModelLibrary) -> Self {
        Self {
            printers: BTreeMap::new(),
            default_printer_id: None,
            models,
            slicer: None,
            profiles_dir: None,
            camera_streams: Mutex::new(HashMap::new()),
            start_jobs: StartJobReservations::new(),
        }
    }

    /// Registers a printer backend; the first registered printer becomes the default.
    pub fn register_printer(&mut self, entry: PrinterEntry) {
        if self.default_printer_id.is_none() {
            self.default_printer_id = Some(entry.id.clone());
        }
        self.printers.insert(entry.id.clone(), entry);
    }

    /// Sets the headless slicer backend.
    pub fn set_slicer(&mut self, slicer: Arc<dyn SlicerBackend>) {
        self.slicer = Some(slicer);
    }

    /// Sets the local slicer profiles directory.
    pub fn set_profiles_dir(&mut self, dir: PathBuf) {
        self.profiles_dir = Some(dir);
    }

    fn lock_camera_streams(&self) -> std::sync::MutexGuard<'_, HashMap<u32, CameraShmSlot>> {
        self.camera_streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn prune_finished_camera_streams_locked(slots: &mut HashMap<u32, CameraShmSlot>) {
        slots.retain(|_, slot| !slot.is_finished());
    }

    /// Returns `true` when `PrintService` has at least one registered printer.
    #[must_use]
    pub fn has_printers(&self) -> bool {
        !self.printers.is_empty()
    }

    /// Returns `true` when a new SHM camera stream can be accepted for `stream_id`.
    #[must_use]
    pub fn can_accept_camera_stream(&self, stream_id: u32) -> bool {
        let mut slots = self.lock_camera_streams();
        Self::prune_finished_camera_streams_locked(&mut slots);
        slots.contains_key(&stream_id) || slots.len() < MAX_CAMERA_SHM_STREAMS
    }

    /// Resolves the printer that should own an inbound camera SHM stream.
    pub fn resolve_camera_printer_id(
        &self,
        printer_id: Option<&str>,
    ) -> Result<String, PrintError> {
        if self.printers.is_empty() {
            return Err(PrintError::ConfigError(
                "no printers configured for camera streaming".to_owned(),
            ));
        }
        if let Some(id) = printer_id.map(str::trim).filter(|s| !s.is_empty()) {
            return self
                .printers
                .get(id)
                .map(|entry| entry.id.clone())
                .ok_or_else(|| PrintError::ConfigError(format!("unknown printer_id '{id}'")));
        }
        self.default_printer_id
            .clone()
            .or_else(|| self.printers.keys().next().cloned())
            .ok_or_else(|| {
                PrintError::ConfigError("no printers configured for camera streaming".to_owned())
            })
    }

    /// Occupies a SHM camera slot, replacing any previous session with the same `stream_id`.
    pub fn reserve_camera_shm_stream(
        &self,
        stream_id: u32,
        printer_id: String,
        writer: Arc<ShmCameraWriter>,
    ) -> Result<(), PrintError> {
        let mut slots = self.lock_camera_streams();
        Self::prune_finished_camera_streams_locked(&mut slots);
        if !slots.contains_key(&stream_id) && slots.len() >= MAX_CAMERA_SHM_STREAMS {
            return Err(PrintError::ProtocolError(format!(
                "max {MAX_CAMERA_SHM_STREAMS} concurrent SHM camera streams reached"
            )));
        }
        if let Some(prev) = slots.insert(stream_id, CameraShmSlot::Starting { printer_id, writer })
        {
            prev.stop();
        }
        Ok(())
    }

    /// Starts the reserved camera session for `stream_id`.
    pub async fn start_reserved_camera_shm_stream(&self, stream_id: u32) -> Result<(), PrintError> {
        let (printer_id, writer) = {
            let slots = self.lock_camera_streams();
            match slots.get(&stream_id) {
                Some(CameraShmSlot::Starting { printer_id, writer }) => {
                    (printer_id.clone(), Arc::clone(writer))
                }
                Some(CameraShmSlot::Active { .. }) => return Ok(()),
                None => {
                    return Err(PrintError::ProtocolError(format!(
                        "no reserved camera stream for stream_id={stream_id}"
                    )));
                }
            }
        };
        let backend = self
            .printers
            .get(&printer_id)
            .map(|entry| Arc::clone(&entry.backend))
            .ok_or_else(|| PrintError::ConfigError(format!("unknown printer_id '{printer_id}'")))?;
        match backend.start_camera_shm_stream(Arc::clone(&writer)).await {
            Ok(session) => {
                let mut slots = self.lock_camera_streams();
                match slots.get(&stream_id) {
                    Some(CameraShmSlot::Starting {
                        printer_id: reserved_printer,
                        writer: reserved_writer,
                    }) if reserved_printer == &printer_id
                        && Arc::ptr_eq(reserved_writer, &writer) =>
                    {
                        let writer = Arc::clone(reserved_writer);
                        let printer_id = reserved_printer.clone();
                        slots.insert(
                            stream_id,
                            CameraShmSlot::Active {
                                printer_id,
                                writer,
                                session,
                            },
                        );
                        Ok(())
                    }
                    _ => {
                        let mut session = session;
                        session.stop();
                        Ok(())
                    }
                }
            }
            Err(err) => {
                let mut slots = self.lock_camera_streams();
                let same_reservation = matches!(
                    slots.get(&stream_id),
                    Some(CameraShmSlot::Starting {
                        printer_id: reserved_printer,
                        writer: reserved_writer,
                    }) if reserved_printer == &printer_id
                        && Arc::ptr_eq(reserved_writer, &writer)
                );
                if same_reservation && let Some(slot) = slots.remove(&stream_id) {
                    slot.stop();
                }
                Err(err)
            }
        }
    }

    /// Reserves and starts a live SHM camera stream owned by this service.
    pub async fn open_camera_shm_stream(
        &self,
        stream_id: u32,
        printer_id: Option<&str>,
        writer: Arc<ShmCameraWriter>,
    ) -> Result<(), PrintError> {
        let resolved = self.resolve_camera_printer_id(printer_id)?;
        self.reserve_camera_shm_stream(stream_id, resolved, writer)?;
        self.start_reserved_camera_shm_stream(stream_id).await
    }

    /// Stops and removes the SHM camera stream identified by `stream_id`.
    pub fn close_camera_stream(&self, stream_id: u32) {
        let mut slots = self.lock_camera_streams();
        if let Some(slot) = slots.remove(&stream_id) {
            slot.stop();
        }
    }

    /// Stops every active SHM camera stream owned by this service.
    pub fn close_all_camera_streams(&self) {
        let mut slots = self.lock_camera_streams();
        for (_, slot) in slots.drain() {
            slot.stop();
        }
    }
}

impl Drop for PrintService {
    fn drop(&mut self) {
        self.close_all_camera_streams();
    }
}

impl PrintService {
    /// Returns the default (or first) registered printer ID.
    #[must_use]
    pub fn default_printer_id(&self) -> Option<&str> {
        self.default_printer_id
            .as_deref()
            .filter(|id| self.printers.contains_key(*id))
            .or_else(|| self.printers.keys().next().map(String::as_str))
    }

    /// Returns live `(printer_id, display_name, telemetry_rx)` entries for every registered
    /// printer in deterministic order (default printer first).
    #[must_use]
    pub fn telemetry_receivers(
        &self,
    ) -> Vec<(
        String,
        String,
        tokio::sync::watch::Receiver<Option<PrinterTelemetry>>,
    )> {
        let mut out = Vec::with_capacity(self.printers.len());
        let default_id = self.default_printer_id();
        if let Some(id) = default_id
            && let Some(entry) = self.printers.get(id)
        {
            out.push((
                entry.id.clone(),
                entry.name.clone(),
                entry.backend.telemetry_receiver(),
            ));
        }
        for (id, entry) in &self.printers {
            if default_id != Some(id.as_str()) {
                out.push((
                    entry.id.clone(),
                    entry.name.clone(),
                    entry.backend.telemetry_receiver(),
                ));
            }
        }
        out
    }

    /// Returns the compact `print.status` payload and current telemetry snapshot for a printer.
    #[must_use]
    pub fn status_snapshot_for_printer(
        &self,
        printer_id: &str,
    ) -> Option<(Map<String, Value>, Option<PrinterTelemetry>)> {
        let entry = self.printers.get(printer_id)?;
        let telemetry = entry.backend.telemetry_receiver().borrow().clone();
        let payload = build_print_view_state_payload(&entry.id, &entry.name, telemetry.as_ref());
        Some((payload, telemetry))
    }

    fn resolve_printer(&self, args: &Map<String, Value>) -> Result<&PrinterEntry, ServiceError> {
        self.resolve_optional_printer(args)?
            .ok_or_else(|| ServiceError::NotFound("no printers configured".to_owned()))
    }

    /// Dispatches a `service.call` action (accepting `"print.<action>"` or `"<action>"`).
    pub async fn handle_call(
        &self,
        action: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let canonical = action.strip_prefix("print.").unwrap_or(action);
        match canonical {
            "list_printers" => Ok(self.call_list_printers()),
            "get_status" => self.call_get_status(args),
            "get_camera_frame" => self.call_get_camera_frame(args),
            "list_models" => self.call_list_models(args),
            "list_profiles" => self.call_list_profiles(),
            "slice" => self.call_slice(args).await,
            "start_job" => self.call_start_job(args).await,
            "pause_job" => {
                self.call_simple_cmd(args, PrinterCommand::Pause, "paused")
                    .await
            }
            "resume_job" => {
                self.call_simple_cmd(args, PrinterCommand::Resume, "resumed")
                    .await
            }
            "cancel_job" => {
                self.call_simple_cmd(args, PrinterCommand::Stop, "cancelled")
                    .await
            }
            "set_temperatures" => self.call_set_temperatures(args).await,
            "set_speed" => self.call_set_speed(args).await,
            "control_aux" => self.call_control_aux(args).await,
            other => Err(ServiceError::MethodNotFound(format!(
                "unknown print action '{other}'"
            ))),
        }
    }

    fn call_list_printers(&self) -> Map<String, Value> {
        let list: Vec<Value> = self
            .printers
            .values()
            .map(|p| {
                let telem = p.backend.telemetry_receiver().borrow().clone();
                let state = telem.as_ref().map_or("offline", |t| t.gcode_state.as_str());
                json!({
                    "id": p.id,
                    "name": p.name,
                    "model": p.model,
                    "state": state,
                })
            })
            .collect();
        let mut out = Map::new();
        out.insert("printers".to_owned(), Value::Array(list));
        out
    }

    fn call_get_status(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let telemetry = entry.backend.telemetry_receiver().borrow().clone();
        Ok(build_print_view_state_payload(
            &entry.id,
            &entry.name,
            telemetry.as_ref(),
        ))
    }

    fn live_camera_writer_for_printer(&self, printer_id: &str) -> Option<Arc<ShmCameraWriter>> {
        let mut slots = self.lock_camera_streams();
        Self::prune_finished_camera_streams_locked(&mut slots);
        slots
            .values()
            .find(|slot| slot.printer_id() == printer_id)
            .map(|slot| Arc::clone(slot.writer()))
    }

    fn call_get_camera_frame(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let mut out = Map::new();
        out.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        // Seqlock readers can miss a committed frame while the producer is mid-write.
        // Retry immediately while a live slot exists; never sleep on the current-thread runtime.
        for _ in 0..32 {
            let Some(writer) = self.live_camera_writer_for_printer(&entry.id) else {
                break;
            };
            if let Some(frame) = writer.read_latest_frame() {
                out.insert("available".to_owned(), Value::Bool(true));
                out.insert("width".to_owned(), json!(frame.width));
                out.insert("height".to_owned(), json!(frame.height));
                out.insert("timestamp_ms".to_owned(), json!(frame.timestamp_ms));
                out.insert("format".to_owned(), Value::String("owor_rgba8".to_owned()));
                out.insert("seq".to_owned(), json!(writer.seq()));
                return Ok(out);
            }
            if writer.seq() == 0 {
                break;
            }
            std::hint::spin_loop();
        }
        out.insert("available".to_owned(), Value::Bool(false));
        Ok(out)
    }

    fn call_list_models(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let query = args.get("query").and_then(Value::as_str);
        let models = self
            .models
            .list_models(query)
            .map_err(|e| ServiceError::Failed(e.to_string()))?;
        let mut out = Map::new();
        out.insert(
            "models".to_owned(),
            serde_json::to_value(models).map_err(|e| ServiceError::Failed(e.to_string()))?,
        );
        Ok(out)
    }

    fn call_list_profiles(&self) -> Result<Map<String, Value>, ServiceError> {
        let profiles = match self.profiles_dir.as_deref() {
            None => Vec::new(),
            Some(dir) => match scan_preset_json_files(dir) {
                Ok(files) => files.into_iter().map(|f| f.rel_path).collect(),
                Err(PlateError::Io { path, source })
                    if path == dir && source.kind() == std::io::ErrorKind::NotFound =>
                {
                    Vec::new()
                }
                Err(err) => return Err(ServiceError::Failed(err.to_string())),
            },
        };
        let mut out = Map::new();
        out.insert(
            "profiles".to_owned(),
            Value::Array(profiles.into_iter().map(Value::String).collect()),
        );
        Ok(out)
    }

    fn resolve_optional_printer(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Option<&PrinterEntry>, ServiceError> {
        if let Some(id) = args.get("printer_id").and_then(Value::as_str) {
            return self
                .printers
                .get(id)
                .map(Some)
                .ok_or_else(|| ServiceError::NotFound(format!("unknown printer_id '{id}'")));
        }
        Ok(self
            .default_printer_id
            .as_deref()
            .and_then(|id| self.printers.get(id))
            .or_else(|| self.printers.values().next()))
    }

    fn resolve_slice_presets_for(
        profiles_dir: Option<&Path>,
        model: &PrinterModel,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ServiceError> {
        if !matches!(model, PrinterModel::H2C) {
            return Ok((Vec::new(), Vec::new()));
        }
        let seeded = if let Some(dir) = profiles_dir {
            let root = if dir.file_name() == Some(OsStr::new("h2c")) {
                dir.to_path_buf()
            } else {
                dir.join("h2c")
            };
            seed_h2c_presets(&root).map_err(|e| ServiceError::Failed(e.to_string()))?
        } else {
            seed_default_h2c_presets().map_err(|e| ServiceError::Failed(e.to_string()))?
        };
        Ok((vec![seeded.machine, seeded.process], vec![seeded.filament]))
    }

    async fn call_slice(&self, args: &Map<String, Value>) -> Result<Map<String, Value>, ServiceError> {
        let slicer = self
            .slicer
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| ServiceError::Failed("no slicer backend configured".to_owned()))?;
        let model_arg = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ServiceError::InvalidParams("missing required 'model' argument".to_owned())
            })?
            .to_owned();

        // Parse and validate pure arguments and telemetry before offloading blocking FS/ZIP/slicer work.
        let part_filaments = parse_part_filaments(args)?;
        let color_hint = args
            .get("color")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let material_hint = args
            .get("material")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let use_ams_hint = parse_optional_bool(args, "use_ams")?;

        let raw_output_path = match args.get("output_path") {
            None | Some(Value::Null) => None,
            Some(raw_out) => {
                let out_str = raw_out
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "'output_path' must be a non-empty string".to_owned(),
                        )
                    })?;
                Some(out_str.to_owned())
            }
        };

        let target_printer = if color_hint.is_some() {
            Some(self.resolve_printer(args)?)
        } else {
            self.resolve_optional_printer(args)?
        };
        let target_model = target_printer
            .map(PrinterEntry::parsed_model)
            .unwrap_or(PrinterModel::H2C);
        let live_telemetry =
            target_printer.and_then(|entry| entry.backend.telemetry_receiver().borrow().clone());

        let matched_tray_json = if let Some(color) = color_hint {
            let telemetry = live_telemetry.as_ref().ok_or_else(|| {
                ServiceError::Failed("printer telemetry unavailable for color matching".to_owned())
            })?;
            let trays = filter_trays_for_use_ams(
                loaded_trays(telemetry, None).map_err(|e| ServiceError::Failed(e.to_string()))?,
                use_ams_hint,
            );
            let m = match_tray_by_color(&trays, color, material_hint)
                .map_err(|e| ServiceError::InvalidParams(e.to_string()))?;
            let (ams_id, slot_id) = tray_source_ids(m.source);
            Some(json!({
                "ams_id": ams_id,
                "slot_id": slot_id,
                "material": m.material,
                "color": m.color,
                "delta_e": m.delta_e,
            }))
        } else {
            plan_slice_matched_tray(live_telemetry.as_ref(), None, material_hint, use_ams_hint)
                .map_err(map_job_prep_error)?
                .map(|(tray, _)| {
                    let (ams_id, slot_id) = tray_source_ids(tray.source);
                    json!({
                        "ams_id": ams_id,
                        "slot_id": slot_id,
                        "material": tray.material,
                        "color": tray.color,
                        "default_selected": true,
                    })
                })
        };

        // Offload all blocking FS, 3MF ZIP re-staging, preset seeding, and slicer subprocess work
        // to the blocking pool while keeping `StagingDir` alive until `slicer.slice` returns.
        let models = self.models.clone();
        let profiles_dir = self.profiles_dir.clone();
        let slice_model = target_model.clone();
        let mut slice_out = tokio::task::spawn_blocking(move || -> Result<_, ServiceError> {
            let model_path = {
                let candidate = PathBuf::from(&model_arg);
                if candidate.is_file() {
                    candidate
                } else {
                    let matches = models
                        .list_models(Some(&model_arg))
                        .map_err(|e| ServiceError::Failed(e.to_string()))?;
                    matches.into_iter().next().map(|m| m.path).ok_or_else(|| {
                        ServiceError::NotFound(format!("no local model matches '{model_arg}'"))
                    })?
                }
            };

            let staged_model = if part_filaments.is_empty() {
                None
            } else {
                Some(stage_part_filaments_3mf(&model_path, &part_filaments)?)
            };
            let effective_model_path = staged_model
                .as_ref()
                .map_or_else(|| model_path.clone(), |(_, path)| path.clone());

            let output_path = match raw_output_path {
                None => {
                    let stem = model_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("sliced");
                    let temp_dir = std::env::var_os("DARWIN_USER_TEMP_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(std::env::temp_dir);
                    unique_slice_output_path(&temp_dir, stem)
                        .map_err(|e| ServiceError::Failed(e.to_string()))?
                }
                Some(ref out_str) => canonicalize_output_path(Path::new(out_str))
                    .map_err(|e| ServiceError::InvalidParams(e.to_string()))?,
            };

            let (settings_files, filament_files) =
                Self::resolve_slice_presets_for(profiles_dir.as_deref(), &slice_model)?;
            let mut req = SliceRequest::new(vec![effective_model_path], output_path);
            req.settings_files = settings_files;
            req.filament_files = filament_files;
            req.arrange = Some(true);
            req.ensure_on_bed = true;

            let _staged_guard = staged_model;
            slicer
                .slice(&req)
                .map_err(|e| ServiceError::Failed(e.to_string()))
        })
        .await
        .map_err(|e| ServiceError::Failed(format!("slice task failed: {e}")))??;

        let slot_plan = match (live_telemetry.as_ref(), slice_out.manifest.plates.first()) {
            (Some(telem), Some(plate)) => plan_vortek_slots_for_plate(
                &target_model,
                telem,
                plate,
                slice_out.manifest.project_settings.as_ref(),
                use_ams_hint == Some(false),
            )
            .map_err(map_job_prep_error)?,
            _ => None,
        };

        // Strip raw thumbnail PNG bytes before serializing manifest into the JSON response.
        for plate in &mut slice_out.manifest.plates {
            plate.thumbnail = None;
        }
        let manifest_json = serde_json::to_value(&slice_out.manifest)
            .map_err(|e| ServiceError::Failed(e.to_string()))?;

        let mut out = Map::new();
        out.insert(
            "output_path".to_owned(),
            Value::String(slice_out.output_path.display().to_string()),
        );
        out.insert("duration_ms".to_owned(), json!(slice_out.duration_ms));
        out.insert("slicer_kind".to_owned(), json!(slice_out.slicer_kind));
        out.insert("manifest".to_owned(), manifest_json);
        if let Some(matched) = matched_tray_json {
            out.insert("matched_tray".to_owned(), matched);
        }
        if let Some(plan) = slot_plan {
            out.insert("slot_plan".to_owned(), json!(plan));
        }
        Ok(out)
    }

    async fn call_start_job(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let _reservation = self
            .start_jobs
            .try_reserve(&entry.id)
            .map_err(map_job_prep_error)?;
        let file_arg = args
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ServiceError::InvalidParams("missing required 'file' argument".to_owned())
            })?;
        let plate_index = parse_plate_index(args)?;
        let use_ams_arg = parse_optional_bool(args, "use_ams")?;
        let explicit_mapping = parse_explicit_ams_mapping(args)?;

        if let Some(ref mapping) = explicit_mapping {
            validate_use_ams_against_mapping(mapping, use_ams_arg).map_err(map_job_prep_error)?;
        }

        // Pre-upload local .gcode.3mf safety check offloaded to blocking pool (O_NOFOLLOW | O_NONBLOCK).
        let temp_caps = entry.temp_caps();
        let file_arg_owned = file_arg.to_owned();
        let read_manifest = explicit_mapping.is_none() && use_ams_arg != Some(false);
        let validated_local = tokio::task::spawn_blocking(move || {
            validate_local_job_archive(&file_arg_owned, plate_index, &temp_caps, read_manifest)
        })
        .await
        .map_err(|e| ServiceError::Failed(format!("pre-upload safety check task failed: {e}")))??;

        // Resolve and pre-validate final AMS mapping & use_ams BEFORE performing FTPS upload.
        let telemetry = entry.backend.telemetry_receiver().borrow().clone();
        let plate_for_plan = validated_local.as_ref().and_then(|verified| {
            verified.manifest.as_ref().and_then(|manifest| {
                manifest
                    .plates
                    .iter()
                    .find(|plate| plate.index == plate_index)
                    .map(|plate| (plate, manifest.project_settings.as_ref()))
            })
        });
        let planned = plan_start_job_ams(
            &entry.parsed_model(),
            telemetry.as_ref(),
            plate_for_plan.map(|(plate, _)| plate),
            plate_for_plan.and_then(|(_, settings)| settings),
            explicit_mapping,
            use_ams_arg,
        )
        .map_err(map_job_prep_error)?;
        let ams_mapping = planned.mapping;
        let use_ams = planned.use_ams;

        validate_commit_state(telemetry.as_ref(), ams_mapping.as_ref())
            .map_err(map_job_prep_error)?;

        let remote_file = if let Some(local) = validated_local {
            let uploaded = entry
                .backend
                .upload_3mf(
                    local.file,
                    UploadTarget {
                        remote_filename: local.filename,
                        remote_dir: None,
                    },
                    plate_index,
                    Box::new(|_, _| {}),
                )
                .await
                .map_err(ServiceError::from_print_error)?;
            uploaded.project_url
        } else {
            file_arg.to_owned()
        };

        let commit_telemetry = entry.backend.telemetry_receiver().borrow().clone();
        validate_commit_state(commit_telemetry.as_ref(), ams_mapping.as_ref())
            .map_err(map_job_prep_error)?;

        entry
            .backend
            .send_command(PrinterCommand::StartProjectFile(ProjectFileRequest {
                file: remote_file.clone(),
                plate_index,
                use_ams,
                ams_mapping: ams_mapping.clone(),
                bed_leveling: true,
                flow_calibration: false,
                vibration_calibration: false,
                layer_inspect: false,
                timelapse: false,
            }))
            .await
            .map_err(ServiceError::from_print_error)?;

        let mut out = Map::new();
        out.insert("status".to_owned(), Value::String("started".to_owned()));
        out.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        out.insert("file".to_owned(), Value::String(remote_file));
        out.insert("plate_index".to_owned(), json!(plate_index));
        out.insert("use_ams".to_owned(), Value::Bool(use_ams));
        if let Some(mapping) = ams_mapping {
            out.insert("ams_mapping".to_owned(), json!(mapping));
        }
        Ok(out)
    }

    async fn call_simple_cmd(
        &self,
        args: &Map<String, Value>,
        cmd: PrinterCommand,
        status_label: &str,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        entry
            .backend
            .send_command(cmd)
            .await
            .map_err(ServiceError::from_print_error)?;
        let mut out = Map::new();
        out.insert("status".to_owned(), Value::String(status_label.to_owned()));
        out.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        Ok(out)
    }

    async fn call_set_temperatures(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let temp_caps = entry.temp_caps();

        // Validate every requested heater cap upfront so a rejected target never partially heats.
        let parse_heater =
            |key: &str,
             validate: fn(&TempCaps, f64) -> Result<u16, crate::core::error::PrintError>|
             -> Result<Option<u16>, ServiceError> {
                match args.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(raw) => {
                        let val = raw.as_f64().ok_or_else(|| {
                            ServiceError::InvalidParams(format!("{key} must be a number"))
                        })?;
                        validate(&temp_caps, val)
                            .map(Some)
                            .map_err(|e| ServiceError::InvalidParams(e.to_string()))
                    }
                }
            };

        let nozzle_target =
            if let Some(target_c) = parse_heater("nozzle_c", TempCaps::validate_nozzle)? {
                let extruder_index = match args.get("extruder_index") {
                    None | Some(Value::Null) => 0,
                    Some(raw_ext) => raw_ext
                        .as_u64()
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(|| {
                            ServiceError::InvalidParams("extruder_index out of range".to_owned())
                        })?,
                };
                Some((extruder_index, target_c))
            } else {
                None
            };
        let bed_target = parse_heater("bed_c", TempCaps::validate_bed)?;
        let chamber_target = parse_heater("chamber_c", TempCaps::validate_chamber)?;

        if nozzle_target.is_none() && bed_target.is_none() && chamber_target.is_none() {
            return Err(ServiceError::InvalidParams(
                "specify at least one of nozzle_c, bed_c, or chamber_c".to_owned(),
            ));
        }

        let mut applied = Map::new();
        if let Some((extruder_index, target_c)) = nozzle_target {
            entry
                .backend
                .send_command(PrinterCommand::SetNozzleTemp {
                    extruder_index,
                    target_c,
                })
                .await
                .map_err(ServiceError::from_print_error)?;
            applied.insert("nozzle_c".to_owned(), json!(target_c));
        }
        if let Some(target_c) = bed_target {
            entry
                .backend
                .send_command(PrinterCommand::SetBedTemp { target_c })
                .await
                .map_err(ServiceError::from_print_error)?;
            applied.insert("bed_c".to_owned(), json!(target_c));
        }
        if let Some(target_c) = chamber_target {
            entry
                .backend
                .send_command(PrinterCommand::SetChamberTemp { target_c })
                .await
                .map_err(ServiceError::from_print_error)?;
            applied.insert("chamber_c".to_owned(), json!(target_c));
        }
        applied.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        Ok(applied)
    }

    async fn call_set_speed(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let speed_str = args.get("speed").and_then(Value::as_str).ok_or_else(|| {
            ServiceError::InvalidParams("missing required 'speed' argument".to_owned())
        })?;
        let profile = match speed_str.trim().to_ascii_lowercase().as_str() {
            "silent" => SpeedProfile::Silent,
            "standard" => SpeedProfile::Standard,
            "sport" => SpeedProfile::Sport,
            "ludicrous" => SpeedProfile::Ludicrous,
            other => {
                return Err(ServiceError::InvalidParams(format!(
                    "invalid speed profile '{other}'"
                )));
            }
        };
        entry
            .backend
            .send_command(PrinterCommand::SetSpeedProfile(profile))
            .await
            .map_err(ServiceError::from_print_error)?;
        let mut out = Map::new();
        out.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        out.insert("speed".to_owned(), json!(profile));
        Ok(out)
    }

    async fn call_control_aux(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ServiceError> {
        let entry = self.resolve_printer(args)?;
        let light_str = args
            .get("chamber_light")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ServiceError::InvalidParams("missing 'chamber_light' argument".to_owned())
            })?;
        let mode = LightMode::parse(light_str);
        entry
            .backend
            .send_command(PrinterCommand::SetLight {
                node: "chamber_light".to_owned(),
                mode: mode.clone(),
            })
            .await
            .map_err(ServiceError::from_print_error)?;
        let mut out = Map::new();
        out.insert("printer_id".to_owned(), Value::String(entry.id.clone()));
        out.insert("chamber_light".to_owned(), json!(mode));
        Ok(out)
    }
}

fn parse_optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ServiceError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ServiceError::InvalidParams(format!(
            "'{key}' must be a boolean"
        ))),
    }
}

fn parse_plate_index(args: &Map<String, Value>) -> Result<u32, ServiceError> {
    let raw = match args.get("plate_index") {
        None | Some(Value::Null) => return Ok(1),
        Some(v) => v,
    };
    let value = raw
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .ok_or_else(|| {
            ServiceError::InvalidParams("plate_index must be an integer >= 1".to_owned())
        })?;
    Ok(value)
}

fn parse_explicit_ams_mapping(
    args: &Map<String, Value>,
) -> Result<Option<AmsMapping>, ServiceError> {
    let a = args.get("ams_id").filter(|v| !v.is_null());
    let s = args.get("slot_id").filter(|v| !v.is_null());
    match (a, s) {
        (None, None) => Ok(None),
        (Some(a_val), Some(s_val)) => {
            let ams_id = a_val
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| ServiceError::InvalidParams("ams_id out of range".to_owned()))?;
            let slot_id = s_val
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| ServiceError::InvalidParams("slot_id out of range".to_owned()))?;
            let slot_ref = AmsSlotRef { ams_id, slot_id };
            if slot_ref.is_unused() {
                return Err(ServiceError::InvalidParams(
                    "unused sentinel (255, 255) cannot be used as a job's sole target".to_owned(),
                ));
            }
            let mapping = AmsMapping::from_slot_refs_auto(vec![slot_ref])
                .map_err(|e| ServiceError::InvalidParams(e.to_string()))?;
            Ok(Some(mapping))
        }
        _ => Err(ServiceError::InvalidParams(
            "ams_id and slot_id must be specified together".to_owned(),
        )),
    }
}

fn parse_part_filaments(args: &Map<String, Value>) -> Result<Vec<PartFilament>, ServiceError> {
    let raw = match args.get("part_filaments") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(v) => v,
    };
    let items = raw.as_array().ok_or_else(|| {
        ServiceError::InvalidParams(
            "'part_filaments' must be an array of '<object>=<filament>' strings".to_owned(),
        )
    })?;
    items
        .iter()
        .map(|item| {
            let s = item.as_str().ok_or_else(|| {
                ServiceError::InvalidParams("each part_filaments entry must be a string".to_owned())
            })?;
            PartFilament::from_str(s).map_err(|e| ServiceError::InvalidParams(e.to_string()))
        })
        .collect()
}

fn stage_part_filaments_3mf(
    model_path: &Path,
    part_filaments: &[PartFilament],
) -> Result<(StagingDir, PathBuf), ServiceError> {
    let objects = build_objects(model_path)
        .map_err(|e| ServiceError::InvalidParams(format!("cannot apply part_filaments: {e}")))?;
    let mut assignments = Vec::with_capacity(part_filaments.len());
    for pf in part_filaments {
        let matches: Vec<_> = objects.iter().filter(|obj| obj.name == pf.object).collect();
        match matches.as_slice() {
            [obj] => assignments.push(((*obj).clone(), pf.filament)),
            [] => {
                return Err(ServiceError::InvalidParams(format!(
                    "part_filaments references unknown 3MF object '{}'",
                    pf.object
                )));
            }
            _ => {
                return Err(ServiceError::InvalidParams(format!(
                    "part_filaments object '{}' is ambiguous in 3MF model",
                    pf.object
                )));
            }
        }
    }
    let xml = model_settings_config(&assignments)
        .map_err(|e| ServiceError::InvalidParams(e.to_string()))?;
    let staging = StagingDir::create(None)
        .map_err(|e| ServiceError::Failed(format!("staging directory unavailable: {e}")))?;
    let staged_path = staging.path().join("model.3mf");
    stage_with_model_settings(model_path, &staged_path, &xml)
        .map_err(|e| ServiceError::InvalidParams(e.to_string()))?;
    Ok((staging, staged_path))
}

fn validate_local_job_archive(
    file_arg: &str,
    plate_index: u32,
    temp_caps: &TempCaps,
    read_manifest: bool,
) -> Result<Option<VerifiedJobArchive>, ServiceError> {
    if file_arg.bytes().any(|b| b.is_ascii_control()) {
        return Err(ServiceError::InvalidParams(
            "job file path must not contain control characters".to_owned(),
        ));
    }
    let local_path = Path::new(file_arg);
    if local_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(ServiceError::InvalidParams(
            "job file path must not contain '..' traversal".to_owned(),
        ));
    }
    if file_arg.starts_with("ftp:///") || file_arg.starts_with("file:///") {
        return Ok(None);
    }

    match std::fs::symlink_metadata(local_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(ServiceError::Failed(format!(
                "failed to stat local job file '{}': {err}",
                local_path.display()
            )));
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(ServiceError::InvalidParams(
                "local job file must not be a symlink".to_owned(),
            ));
        }
        Ok(_) => {}
    }

    match verify_job_archive(
        local_path,
        plate_index,
        temp_caps,
        &VerifyJobOptions {
            read_manifest,
            verify_md5: true,
            ..VerifyJobOptions::default()
        },
    ) {
        Ok(verified) => Ok(Some(verified)),
        Err(crate::slicer::InspectError::ZipSymlink { .. }) => Err(ServiceError::InvalidParams(
            "local job file must not be a symlink".to_owned(),
        )),
        Err(err) => Err(ServiceError::InvalidParams(format!(
            "pre-upload 3MF safety check failed: {err}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::domain::{AmsUnit, FilamentTray, GcodeState, NozzleState};
    use std::fs::File;

    #[test]
    fn ability_manifest_registers_exact_13_tools() {
        let manifest = print_ability_manifest();
        assert_eq!(manifest.commands.len(), 13);
        let names: Vec<&str> = manifest.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, PRINT_TOOL_NAMES);
    }

    #[test]
    fn ability_manifest_matches_owod_v2_contracts() -> Result<(), Box<dyn std::error::Error>> {
        let manifest: owo_ctl::model::AbilityManifest = print_ability_manifest();
        manifest.validate()?;

        assert_eq!(manifest.surfaces.len(), 1);
        let surf = &manifest.surfaces[0];
        assert_eq!(surf.surface, "print");
        assert_eq!(surf.path.as_deref(), Some("view"));

        for cmd in &manifest.commands {
            match cmd.name.as_str() {
                "print.list_printers"
                | "print.get_status"
                | "print.get_camera_frame"
                | "print.list_models"
                | "print.list_profiles" => {
                    assert_eq!(cmd.risk_tier, RiskTier::ReadOnly);
                    assert!(cmd.idempotent);
                    assert_eq!(cmd.reversibility, None);
                }
                "print.slice" => {
                    assert_eq!(cmd.risk_tier, RiskTier::Write);
                    assert!(!cmd.idempotent);
                    assert_eq!(cmd.reversibility, Some(Reversibility::Reversible));
                }
                "print.start_job" => {
                    assert_eq!(cmd.risk_tier, RiskTier::Physical);
                    assert!(cmd.requires_approval);
                    assert!(!cmd.idempotent);
                    assert_eq!(cmd.reversibility, Some(Reversibility::Compensatable));
                }
                "print.cancel_job" => {
                    assert_eq!(cmd.risk_tier, RiskTier::Physical);
                    assert!(cmd.requires_approval);
                    assert!(cmd.idempotent);
                    assert_eq!(cmd.reversibility, Some(Reversibility::Irreversible));
                }
                "print.set_temperatures" => {
                    assert_eq!(cmd.risk_tier, RiskTier::Physical);
                    assert!(!cmd.requires_approval);
                    assert!(cmd.idempotent);
                    assert_eq!(cmd.reversibility, Some(Reversibility::Reversible));
                }
                "print.pause_job"
                | "print.resume_job"
                | "print.set_speed"
                | "print.control_aux" => {
                    assert_eq!(cmd.risk_tier, RiskTier::Write);
                    assert!(cmd.idempotent);
                    assert_eq!(cmd.reversibility, Some(Reversibility::Reversible));
                }
                other => return Err(format!("unexpected command '{other}'").into()),
            }
        }

        let json_val = serde_json::to_value(&manifest)?;
        assert_eq!(json_val["surfaces"][0]["surface"], json!("print"));
        assert_eq!(json_val["surfaces"][0]["path"], json!("view"));
        Ok(())
    }

    #[test]
    fn print_view_state_payload_surfaces_telemetry_freshness_and_staleness()
    -> Result<(), serde_json::Error> {
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let mut fresh = PrinterTelemetry {
            gcode_state: GcodeState::Running,
            print_percent: Some(50),
            ..PrinterTelemetry::default()
        };
        fresh.stamp_received();
        let fresh_payload = build_print_view_state_payload("h2c", "H2C", Some(&fresh));
        assert_eq!(fresh_payload.get("telemetry_stale"), Some(&json!(false)));
        assert!(
            fresh_payload.get("telemetry_updated_at_unix_ms").is_none(),
            "changing per-tick timestamp must not be embedded in state.publish payloads"
        );
        assert!(serde_json::to_vec(&fresh_payload)?.len() <= PRINT_STATE_MAX_BYTES);

        // Two consecutive heartbeats with identical fields must produce identical maps for dedup.
        let mut fresh2 = fresh.clone();
        fresh2.received_at_unix_ms = fresh.received_at_unix_ms.map(|ts| ts.saturating_add(1_000));
        let fresh_payload2 = build_print_view_state_payload("h2c", "H2C", Some(&fresh2));
        assert_eq!(fresh_payload, fresh_payload2);

        let stale_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(MAX_TELEMETRY_AGE + Duration::from_secs(15));
        let stale = PrinterTelemetry {
            gcode_state: GcodeState::Running,
            received_at: Instant::now().checked_sub(MAX_TELEMETRY_AGE + Duration::from_secs(15)),
            received_at_unix_ms: Some(u64::try_from(stale_ts.as_millis()).unwrap_or(0)),
            ..PrinterTelemetry::default()
        };
        let stale_payload = build_print_view_state_payload("h2c", "H2C", Some(&stale));
        assert_eq!(stale_payload.get("telemetry_stale"), Some(&json!(true)));
        assert!(serde_json::to_vec(&stale_payload)?.len() <= PRINT_STATE_MAX_BYTES);
        Ok(())
    }

    #[test]
    fn service_error_codes_are_canonical_screaming_snake_case() {
        let cases = [
            (
                ServiceError::InvalidParams("bad".to_owned()),
                "INVALID_PARAMS",
            ),
            (
                ServiceError::MethodNotFound("nope".to_owned()),
                "METHOD_NOT_FOUND",
            ),
            (ServiceError::NotFound("missing".to_owned()), "UNAVAILABLE"),
            (
                ServiceError::PolicyDenied("blocked".to_owned()),
                "POLICY_DENIED",
            ),
            (ServiceError::Failed("boom".to_owned()), "INTERNAL_ERROR"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.code(), expected);
            assert_ne!(err.code(), "NOT_FOUND");
            assert!(
                err.code()
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b == b'_')
            );
        }
    }

    #[test]
    fn print_view_state_payload_fits_within_4096_bytes_and_matches_schema()
    -> Result<(), serde_json::Error> {
        let telemetry = PrinterTelemetry {
            gcode_state: GcodeState::Running,
            print_percent: Some(42),
            remaining_minutes: Some(18),
            layer_num: Some(120),
            total_layer_num: Some(285),
            subtask_name: Some("3DBenchy.gcode.3mf".to_owned()),
            bed_temp_c: Some(60.0),
            bed_target_temp_c: Some(60.0),
            nozzles: vec![NozzleState {
                index: 0,
                temp_c: 220.0,
                target_temp_c: 220.0,
                nozzle_type: "hardened_steel".to_owned(),
                nozzle_diameter_mm: 0.4,
                is_active: true,
            }],
            ams_units: vec![AmsUnit {
                id: 0,
                humidity_level: Some(2),
                temp_c: Some(26.0),
                trays: vec![FilamentTray {
                    id: 0,
                    material: Some("PLA".to_owned()),
                    color_rgba: Some("00AE42FF".to_owned()),
                    remain_percent: Some(85),
                    nozzle_temp_min_c: Some(190),
                    nozzle_temp_max_c: Some(230),
                    bed_temp_c: Some(60),
                    tag_uid: None,
                }],
            }],
            ..PrinterTelemetry::default()
        };

        let payload = build_print_view_state_payload("h2c-lab", "Bambu H2C", Some(&telemetry));
        let serialized = serde_json::to_vec(&payload)?;
        assert!(
            serialized.len() <= PRINT_STATE_MAX_BYTES,
            "payload size {} exceeds {PRINT_STATE_MAX_BYTES}",
            serialized.len()
        );
        assert_eq!(payload.get("device_id"), Some(&json!("h2c-lab")));
        assert_eq!(payload.get("state"), Some(&json!("printing")));
        assert_eq!(payload.get("progress_pct"), Some(&json!(42)));
        assert_eq!(
            payload.get("active_job"),
            Some(&json!("3DBenchy.gcode.3mf"))
        );
        assert!(payload.get("print_error").is_none());
        assert!(payload.get("hms_alerts").is_none());
        Ok(())
    }

    #[test]
    fn status_surfaces_nonzero_print_error_and_hms_alerts_within_4096_bytes()
    -> Result<(), serde_json::Error> {
        use crate::core::domain::{HmsAlert, HmsSeverity};

        // Zero print_error and empty hms_alerts stay omitted.
        let clear = PrinterTelemetry {
            gcode_state: GcodeState::Running,
            print_error: Some(0),
            hms_alerts: Vec::new(),
            ..PrinterTelemetry::default()
        };
        let clear_payload = build_print_view_state_payload("h2c", "H2C", Some(&clear));
        assert!(clear_payload.get("print_error").is_none());
        assert!(clear_payload.get("hms_alerts").is_none());

        // Non-zero print_error and non-empty hms_alerts appear in compact form.
        let paused = PrinterTelemetry {
            gcode_state: GcodeState::Pause,
            print_error: Some(0x0500_8051),
            hms_alerts: vec![
                HmsAlert {
                    attr: 0x0500_0500,
                    code: 0x0002_0051,
                    severity: HmsSeverity::Serious,
                    message: Some("Build plate localization marker mismatch".to_owned()),
                },
                HmsAlert {
                    attr: 0x0700_2000,
                    code: 0x0002_0001,
                    severity: HmsSeverity::Common,
                    message: None,
                },
            ],
            ..PrinterTelemetry::default()
        };
        let paused_payload = build_print_view_state_payload("h2c", "H2C", Some(&paused));
        assert_eq!(paused_payload.get("state"), Some(&json!("paused")));
        assert_eq!(paused_payload.get("print_error"), Some(&json!("05008051")));
        let alerts = paused_payload
            .get("hms_alerts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0]["code"], json!("0500-0500-0002-0051"));
        assert_eq!(alerts[0]["severity"], json!("serious"));
        assert_eq!(
            alerts[0]["message"],
            json!("Build plate localization marker mismatch")
        );
        assert_eq!(alerts[1]["code"], json!("0700-2000-0002-0001"));
        assert_eq!(alerts[1]["severity"], json!("common"));
        assert!(alerts[1].get("message").is_none());
        let paused_bytes = serde_json::to_vec(&paused_payload)?;
        assert!(paused_bytes.len() <= PRINT_STATE_MAX_BYTES);

        // Adversarial 16-tray AMS + 20 HMS alerts with JSON-escaped control chars (\u0001 -> 6 B each,
        // 8 * 768 B = 6,144 B > 4,096 B) + oversized Unknown state and device_name must trigger
        // progressive budget shedding while preserving print_error and alert codes.
        let mut heavy_ams = Vec::new();
        for unit_id in 0..4u8 {
            let trays = (0..4u8)
                .map(|tray_id| FilamentTray {
                    id: tray_id,
                    material: Some("PAHT-CF".to_owned()),
                    color_rgba: Some("112233FF".to_owned()),
                    remain_percent: Some(75),
                    nozzle_temp_min_c: Some(260),
                    nozzle_temp_max_c: Some(290),
                    bed_temp_c: Some(100),
                    tag_uid: None,
                })
                .collect();
            heavy_ams.push(AmsUnit {
                id: unit_id,
                humidity_level: Some(2),
                temp_c: Some(30.0),
                trays,
            });
        }
        let heavy_alerts = (0..20u64)
            .map(|i| HmsAlert {
                attr: 0x0500_0000 + i,
                code: 0x0001_0000 + i,
                severity: HmsSeverity::Fatal,
                message: Some("\u{0001}".repeat(200)),
            })
            .collect();
        let adversarial = PrinterTelemetry {
            gcode_state: GcodeState::Unknown("X".repeat(5_000)),
            print_error: Some(0x0500_8051),
            ams_units: heavy_ams,
            hms_alerts: heavy_alerts,
            ..PrinterTelemetry::default()
        };
        let huge_name = "N".repeat(5_000);
        let heavy_payload =
            build_print_view_state_payload(&huge_name, &huge_name, Some(&adversarial));
        let heavy_bytes = serde_json::to_vec(&heavy_payload)?;
        assert!(
            heavy_bytes.len() <= PRINT_STATE_MAX_BYTES,
            "adversarial payload {} exceeds {PRINT_STATE_MAX_BYTES}",
            heavy_bytes.len()
        );
        assert_eq!(heavy_payload.get("print_error"), Some(&json!("05008051")));
        // Progressive shedding must have cleared ams and stripped verbose messages while keeping codes.
        assert_eq!(heavy_payload.get("ams"), Some(&json!([])));
        let shed_alerts = heavy_payload
            .get("hms_alerts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(shed_alerts.len(), MAX_STATUS_HMS_ALERTS);
        assert!(shed_alerts.iter().all(|a| a.get("message").is_none()));

        // Offline payload with oversized device_id/device_name must also stay <= 4,096 B.
        let offline_huge = build_print_view_state_payload(&huge_name, &huge_name, None);
        assert!(serde_json::to_vec(&offline_huge)?.len() <= PRINT_STATE_MAX_BYTES);
        Ok(())
    }

    #[tokio::test]
    async fn call_list_profiles_rejects_symlinked_root_skips_symlink_child_and_lists_depth2()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "owo-printd-service-profiles-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;

        let models = ModelLibrary::open(base.join("models"))?;
        let real_profiles = base.join("real_profiles");
        let nested = real_profiles.join("h2c/machine");
        fs::create_dir_all(&nested)?;
        let custom_json = nested.join("custom.json");
        fs::write(&custom_json, crate::slicer::EMBEDDED_H2C_MACHINE_PRESET)?;
        let too_deep = real_profiles.join("a/b/c");
        fs::create_dir_all(&too_deep)?;
        fs::write(
            too_deep.join("deep.json"),
            crate::slicer::EMBEDDED_H2C_MACHINE_PRESET,
        )?;
        symlink(&custom_json, real_profiles.join("linked.json"))?;

        // Fixture (a): symlinked profiles_dir root must be rejected (never list presets via root symlink).
        let symlink_root = base.join("symlink_profiles");
        symlink(&real_profiles, &symlink_root)?;
        let mut sym_svc = PrintService::new(models.clone());
        sym_svc.set_profiles_dir(symlink_root.clone());
        let sym_res = sym_svc
            .handle_call("print.list_profiles", &Map::new())
            .await;
        assert!(
            sym_res.is_err(),
            "call_list_profiles must reject symlinked profiles_dir root, got {sym_res:?}"
        );

        // Fixture (b): real profiles_dir lists depth-2 regular .json and skips symlinked child & depth-3.
        let mut real_svc = PrintService::new(models);
        real_svc.set_profiles_dir(real_profiles.clone());
        let real_res = real_svc
            .handle_call("print.list_profiles", &Map::new())
            .await?;
        assert_eq!(
            real_res.get("profiles"),
            Some(&json!(["h2c/machine/custom.json"]))
        );

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    struct ShmCameraBackend {
        telem_tx: tokio::sync::watch::Sender<Option<crate::core::domain::PrinterTelemetry>>,
        width: u32,
        height: u32,
        starts: std::sync::atomic::AtomicUsize,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl ShmCameraBackend {
        fn new(width: u32, height: u32) -> Self {
            let (telem_tx, _) = tokio::sync::watch::channel(None);
            Self {
                telem_tx,
                width,
                height,
                starts: std::sync::atomic::AtomicUsize::new(0),
                dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
    }

    #[async_trait::async_trait]
    impl PrinterBackend for ShmCameraBackend {
        async fn connect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        fn telemetry_receiver(
            &self,
        ) -> tokio::sync::watch::Receiver<Option<crate::core::domain::PrinterTelemetry>> {
            self.telem_tx.subscribe()
        }
        async fn send_command(
            &self,
            _cmd: crate::core::domain::PrinterCommand,
        ) -> Result<(), PrintError> {
            Ok(())
        }
        async fn upload_3mf(
            &self,
            _file: File,
            target: crate::core::domain::UploadTarget,
            _plate_index: u32,
            _on_progress: crate::core::backend::ProgressCallback,
        ) -> Result<crate::core::domain::UploadedProjectFile, PrintError> {
            Ok(crate::core::domain::UploadedProjectFile {
                remote_path: format!("/{}", target.remote_filename),
                project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
                bytes_written: 0,
                sha256_hex: "0".repeat(64),
            })
        }
        async fn start_camera_stream(
            &self,
        ) -> Result<crate::core::backend::CameraFrameStream, PrintError> {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let width = self.width;
            let height = self.height;
            let dropped = Arc::clone(&self.dropped);
            tokio::spawn(async move {
                let byte_len = (width as usize) * (height as usize) * 4;
                for idx in 1u64..=1_000 {
                    let frame = crate::core::domain::CameraFrame {
                        format: crate::core::domain::CameraFrameFormat::Rgba,
                        bytes: vec![0xAB; byte_len],
                        timestamp_ms: 50_000 + idx,
                        width: Some(width),
                        height: Some(height),
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                dropped.store(true, std::sync::atomic::Ordering::Release);
            });
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn get_camera_frame_reports_live_per_printer_shm_and_clears_on_close()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("owo-printd-service-shm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let models = ModelLibrary::open(dir.join("models"))?;
        let mut svc = PrintService::new(models);
        let backend_a = Arc::new(ShmCameraBackend::new(8, 4));
        let backend_b = Arc::new(ShmCameraBackend::new(8, 4));
        svc.register_printer(PrinterEntry {
            id: "h2c-a".to_owned(),
            name: "A".to_owned(),
            model: "bambu-h2c".to_owned(),
            backend: Arc::clone(&backend_a) as Arc<dyn PrinterBackend>,
        });
        svc.register_printer(PrinterEntry {
            id: "h2c-b".to_owned(),
            name: "B".to_owned(),
            model: "bambu-h2c".to_owned(),
            backend: Arc::clone(&backend_b) as Arc<dyn PrinterBackend>,
        });

        let mut args_a = Map::new();
        args_a.insert("printer_id".to_owned(), json!("h2c-a"));
        let mut args_b = Map::new();
        args_b.insert("printer_id".to_owned(), json!("h2c-b"));
        let before_a = svc.handle_call("print.get_camera_frame", &args_a).await?;
        let before_b = svc.handle_call("print.get_camera_frame", &args_b).await?;
        assert_eq!(before_a.get("available"), Some(&json!(false)));
        assert_eq!(before_b.get("available"), Some(&json!(false)));

        let writer = Arc::new(ShmCameraWriter::create_in(
            &dir.join("shm"),
            crate::shm_camera::OWOR_HEADER_BYTES + 8 * 4 * 4 + 64,
        )?);
        svc.open_camera_shm_stream(7, Some("h2c-a"), Arc::clone(&writer))
            .await?;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && writer.seq() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(writer.seq() >= 4, "expected committed SHM frames");

        let live_a = svc.handle_call("print.get_camera_frame", &args_a).await?;
        let live_b = svc.handle_call("print.get_camera_frame", &args_b).await?;
        assert_eq!(live_a.get("available"), Some(&json!(true)));
        assert_eq!(live_a.get("width"), Some(&json!(8)));
        assert_eq!(live_a.get("height"), Some(&json!(4)));
        assert_eq!(live_a.get("format"), Some(&json!("owor_rgba8")));
        assert_eq!(live_b.get("available"), Some(&json!(false)));

        svc.close_camera_stream(7);
        let after_a = svc.handle_call("print.get_camera_frame", &args_a).await?;
        assert_eq!(after_a.get("available"), Some(&json!(false)));

        let writer2 = Arc::new(ShmCameraWriter::create_in(
            &dir.join("shm2"),
            crate::shm_camera::OWOR_HEADER_BYTES + 8 * 4 * 4 + 64,
        )?);
        svc.open_camera_shm_stream(7, Some("h2c-a"), Arc::clone(&writer2))
            .await?;
        let replace_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < replace_deadline && writer2.seq() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            writer2.seq() >= 4,
            "replacement stream must write the new SHM writer"
        );
        let replaced = svc.handle_call("print.get_camera_frame", &args_a).await?;
        assert_eq!(replaced.get("available"), Some(&json!(true)));
        svc.close_camera_stream(7);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    struct GatedFailThenSucceedBackend {
        telem_tx: tokio::sync::watch::Sender<Option<crate::core::domain::PrinterTelemetry>>,
        calls: std::sync::atomic::AtomicUsize,
        first_started: Arc<tokio::sync::Notify>,
        release_first: Arc<tokio::sync::Notify>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl PrinterBackend for GatedFailThenSucceedBackend {
        async fn connect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), PrintError> {
            Ok(())
        }
        fn telemetry_receiver(
            &self,
        ) -> tokio::sync::watch::Receiver<Option<crate::core::domain::PrinterTelemetry>> {
            self.telem_tx.subscribe()
        }
        async fn send_command(
            &self,
            _cmd: crate::core::domain::PrinterCommand,
        ) -> Result<(), PrintError> {
            Ok(())
        }
        async fn upload_3mf(
            &self,
            _file: File,
            target: crate::core::domain::UploadTarget,
            _plate_index: u32,
            _on_progress: crate::core::backend::ProgressCallback,
        ) -> Result<crate::core::domain::UploadedProjectFile, PrintError> {
            Ok(crate::core::domain::UploadedProjectFile {
                remote_path: format!("/{}", target.remote_filename),
                project_url: format!("file:///mnt/sdcard/{}", target.remote_filename),
                bytes_written: 0,
                sha256_hex: "0".repeat(64),
            })
        }
        async fn start_camera_stream(
            &self,
        ) -> Result<crate::core::backend::CameraFrameStream, PrintError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                self.first_started.notify_one();
                self.release_first.notified().await;
                return Err(PrintError::LanLiveviewDisabled("offline".to_owned()));
            }
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let dropped = Arc::clone(&self.dropped);
            tokio::spawn(async move {
                for idx in 1u64..=1_000 {
                    let frame = crate::core::domain::CameraFrame {
                        format: crate::core::domain::CameraFrameFormat::Rgba,
                        bytes: vec![0xCD; 8 * 4 * 4],
                        timestamp_ms: 70_000 + idx,
                        width: Some(8),
                        height: Some(4),
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                dropped.store(true, std::sync::atomic::Ordering::Release);
            });
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn failed_camera_start_does_not_close_reused_stream_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("owo-printd-service-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let models = ModelLibrary::open(dir.join("models"))?;
        let mut svc = PrintService::new(models);
        let (telem_tx, _) = tokio::sync::watch::channel(None);
        let first_started = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(GatedFailThenSucceedBackend {
            telem_tx,
            calls: std::sync::atomic::AtomicUsize::new(0),
            first_started: Arc::clone(&first_started),
            release_first: Arc::clone(&release_first),
            dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        svc.register_printer(PrinterEntry {
            id: "h2c-a".to_owned(),
            name: "A".to_owned(),
            model: "bambu-h2c".to_owned(),
            backend: Arc::clone(&backend) as Arc<dyn PrinterBackend>,
        });
        let svc = Arc::new(svc);

        let writer1 = Arc::new(ShmCameraWriter::create_in(
            &dir.join("shm1"),
            crate::shm_camera::OWOR_HEADER_BYTES + 8 * 4 * 4 + 64,
        )?);
        svc.reserve_camera_shm_stream(7, "h2c-a".to_owned(), writer1)?;
        let start_svc = Arc::clone(&svc);
        let first_start =
            tokio::spawn(async move { start_svc.start_reserved_camera_shm_stream(7).await });
        first_started.notified().await;

        let writer2 = Arc::new(ShmCameraWriter::create_in(
            &dir.join("shm2"),
            crate::shm_camera::OWOR_HEADER_BYTES + 8 * 4 * 4 + 64,
        )?);
        svc.reserve_camera_shm_stream(7, "h2c-a".to_owned(), Arc::clone(&writer2))?;
        release_first.notify_one();
        let first_res = first_start.await?;
        assert!(
            first_res.is_err(),
            "first start must fail after the gated backend is released, got {first_res:?}"
        );

        svc.start_reserved_camera_shm_stream(7).await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && writer2.seq() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            writer2.seq() >= 4,
            "replacement reservation must survive a stale failed start"
        );
        let mut args_a = Map::new();
        args_a.insert("printer_id".to_owned(), json!("h2c-a"));
        let live = svc.handle_call("print.get_camera_frame", &args_a).await?;
        assert_eq!(live.get("available"), Some(&json!(true)));
        svc.close_camera_stream(7);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
