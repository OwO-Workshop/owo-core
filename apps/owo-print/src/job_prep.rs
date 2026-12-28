// SPDX-License-Identifier: Apache-2.0

//! Pure slice/start-job AMS tray matching, Vortek slot planning, `use_ams` conflict checks,
//! and commit-time mapping validation. Disk, slicer, and printer I/O stay in `PrintService`.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use crate::core::domain::{AmsMapping, AmsSlotRef, PrinterModel, PrinterTelemetry};
use crate::slicer::{
    loaded_trays, match_tray_by_color, plan_filament_slots, plate_filaments,
    topology_from_telemetry, LoadedTray, ProjectSettingsSummary, SlicedPlateManifest, SlotMapError,
    SlotMappingPlan, TraySource,
};

/// Typed job-prep failure. Callers map this onto service or protocol errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobPrepError {
    /// Caller arguments or planned mapping are invalid.
    InvalidParams(String),
    /// Another `start_job` is already in flight for this printer.
    InFlight(String),
}

impl std::fmt::Display for JobPrepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams(msg) | Self::InFlight(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for JobPrepError {}

/// Planned AMS mapping for `print.start_job`.
#[derive(Debug, Clone, PartialEq)]
pub struct StartJobAmsPlan {
    /// Final mapping sent with `StartProjectFile`, if any.
    pub mapping: Option<AmsMapping>,
    /// Whether the printer should pull from AMS.
    pub use_ams: bool,
}

/// Planned tray match and optional Vortek slot plan for `print.slice`.
#[derive(Debug, Clone, PartialEq)]
pub struct SliceTrayPlan {
    /// Color-matched or default AMS tray, if resolved.
    pub matched_tray: Option<LoadedTray>,
    /// `true` when `matched_tray` came from default AMS selection rather than a color hint.
    pub default_selected: bool,
    /// Vortek/AMS slot plan when topology and plate metadata are complete.
    pub slot_plan: Option<SlotMappingPlan>,
}

/// Returns `(ams_id, slot_id)` for a loaded tray source.
#[must_use]
pub fn tray_source_ids(source: TraySource) -> (u8, u8) {
    match source {
        TraySource::Ams { ams_id, slot_id } => (ams_id, slot_id),
        TraySource::External => (254, 254),
    }
}

/// Drops AMS trays when the caller forced `use_ams=false`.
#[must_use]
pub fn filter_trays_for_use_ams(
    mut trays: Vec<LoadedTray>,
    use_ams: Option<bool>,
) -> Vec<LoadedTray> {
    if use_ams == Some(false) {
        trays.retain(|tray| matches!(tray.source, TraySource::External));
    }
    trays
}

/// Picks the lowest-id loaded AMS tray, optionally filtered by material.
#[must_use]
pub fn default_ams_tray_from_telemetry(
    telemetry: &PrinterTelemetry,
    material_hint: Option<&str>,
) -> Option<LoadedTray> {
    let trays = loaded_trays(telemetry, None).ok()?;
    let ams_trays = trays
        .into_iter()
        .filter(|tray| matches!(tray.source, TraySource::Ams { .. }));
    if let Some(material) = material_hint {
        ams_trays
            .filter(|tray| tray.material.eq_ignore_ascii_case(material))
            .min_by_key(|tray| tray_source_ids(tray.source))
    } else {
        ams_trays.min_by_key(|tray| tray_source_ids(tray.source))
    }
}

/// Resolves the slice-time tray match from live telemetry.
pub fn plan_slice_matched_tray(
    telemetry: Option<&PrinterTelemetry>,
    color_hint: Option<&str>,
    material_hint: Option<&str>,
    use_ams_hint: Option<bool>,
) -> Result<Option<(LoadedTray, bool)>, JobPrepError> {
    if let Some(color) = color_hint {
        let telemetry = telemetry.ok_or_else(|| {
            JobPrepError::InvalidParams(
                "printer telemetry unavailable for color matching".to_owned(),
            )
        })?;
        let trays = loaded_trays(telemetry, None)
            .map_err(|err| JobPrepError::InvalidParams(err.to_string()))?;
        let trays = filter_trays_for_use_ams(trays, use_ams_hint);
        let matched = match_tray_by_color(&trays, color, material_hint)
            .map_err(|err| JobPrepError::InvalidParams(err.to_string()))?;
        let tray = LoadedTray {
            source: matched.source,
            material: matched.material,
            color: Some(matched.color),
            feed: crate::slicer::FeedSide::Both,
        };
        return Ok(Some((tray, false)));
    }
    if use_ams_hint != Some(false) {
        return Ok(telemetry
            .and_then(|telem| default_ams_tray_from_telemetry(telem, material_hint))
            .map(|tray| (tray, true)));
    }
    Ok(None)
}

/// Plans H2C Vortek / H2D / single-nozzle filament slots.
///
/// Returns `Ok(None)` when metadata or topology telemetry is sparse. Genuine hardware,
/// material, and nozzle incompatibilities surface as [`JobPrepError::InvalidParams`].
pub fn plan_vortek_slots_for_plate(
    model: &PrinterModel,
    telemetry: &PrinterTelemetry,
    plate: &SlicedPlateManifest,
    project_settings: Option<&ProjectSettingsSummary>,
    external_only: bool,
) -> Result<Option<SlotMappingPlan>, JobPrepError> {
    if plate.filaments.is_empty() {
        return Ok(None);
    }
    let Ok(topology) = topology_from_telemetry(model, telemetry, None) else {
        return Ok(None);
    };
    let Ok(mut trays) = loaded_trays(telemetry, None) else {
        return Ok(None);
    };
    if external_only {
        trays.retain(|tray| matches!(tray.source, TraySource::External));
    }
    let Ok(filaments) = plate_filaments(plate, project_settings) else {
        return Ok(None);
    };
    match plan_filament_slots(&topology, &trays, &filaments, &[]) {
        Ok(plan) => Ok(Some(plan)),
        // `use_ams=false` keeps only the external spool. A plate whose material is
        // not loaded there has no slot plan; slice still succeeds and omits it.
        Err(SlotMapError::NoMatchingTray { .. }) if external_only => Ok(None),
        Err(
            err @ (SlotMapError::AbrasiveRequiresHardenedNozzle { .. }
            | SlotMapError::TemperatureExceedsHotendLimit { .. }
            | SlotMapError::MixedNozzleDiameter { .. }
            | SlotMapError::FeedUnavailable { .. }
            | SlotMapError::NoCompatibleHotend { .. }
            | SlotMapError::NoMatchingTray { .. }),
        ) => Err(JobPrepError::InvalidParams(format!(
            "Vortek/AMS slot planning rejected plate: {err}"
        ))),
        Err(_) => Ok(None),
    }
}

/// Rejects `use_ams` values that contradict an explicit mapping.
pub fn validate_use_ams_against_mapping(
    mapping: &AmsMapping,
    use_ams: Option<bool>,
) -> Result<(), JobPrepError> {
    if use_ams == Some(true) && !mapping.uses_ams() {
        return Err(JobPrepError::InvalidParams(
            "cannot set use_ams=true when mapping targets only the external spool (254, 254)"
                .to_owned(),
        ));
    }
    if use_ams == Some(false) && mapping.uses_ams() {
        return Err(JobPrepError::InvalidParams(
            "cannot set use_ams=false when explicit mapping targets an AMS tray".to_owned(),
        ));
    }
    Ok(())
}

/// Resolves the AMS mapping and `use_ams` flag for `print.start_job`.
pub fn plan_start_job_ams(
    model: &PrinterModel,
    telemetry: Option<&PrinterTelemetry>,
    plate: Option<&SlicedPlateManifest>,
    project_settings: Option<&ProjectSettingsSummary>,
    explicit_mapping: Option<AmsMapping>,
    use_ams_arg: Option<bool>,
) -> Result<StartJobAmsPlan, JobPrepError> {
    if let Some(mapping) = explicit_mapping {
        validate_use_ams_against_mapping(&mapping, use_ams_arg)?;
        let use_ams = use_ams_arg.unwrap_or_else(|| mapping.uses_ams());
        return Ok(StartJobAmsPlan {
            mapping: Some(mapping),
            use_ams,
        });
    }
    if use_ams_arg == Some(false) {
        return Ok(StartJobAmsPlan {
            mapping: None,
            use_ams: false,
        });
    }

    let planned = match (telemetry, plate) {
        (Some(telem), Some(plate)) => {
            plan_vortek_slots_for_plate(model, telem, plate, project_settings, false)?
        }
        _ => None,
    };

    if let Some(plan) = planned {
        if use_ams_arg == Some(true) && !plan.use_ams {
            return Err(JobPrepError::InvalidParams(
                "use_ams=true requested but planned slot mapping uses external spool only"
                    .to_owned(),
            ));
        }
        let use_ams = use_ams_arg.unwrap_or(plan.use_ams);
        return Ok(StartJobAmsPlan {
            mapping: Some(plan.mapping),
            use_ams,
        });
    }

    if plate.is_some_and(|p| p.filaments.len() > 1) {
        return Err(JobPrepError::InvalidParams(
            "multi-filament plate requires explicit AMS mapping or full printer topology telemetry"
                .to_owned(),
        ));
    }
    if let Some(tray) = telemetry.and_then(|telem| default_ams_tray_from_telemetry(telem, None)) {
        let (ams_id, slot_id) = tray_source_ids(tray.source);
        let mapping = AmsMapping::from_slot_refs_auto(vec![AmsSlotRef { ams_id, slot_id }])
            .map_err(|err| JobPrepError::InvalidParams(err.to_string()))?;
        return Ok(StartJobAmsPlan {
            mapping: Some(mapping),
            use_ams: true,
        });
    }
    Ok(StartJobAmsPlan {
        mapping: None,
        use_ams: use_ams_arg.unwrap_or(false),
    })
}

/// Re-validates a planned mapping against live telemetry immediately before dispatch.
pub fn validate_commit_state(
    telemetry: Option<&PrinterTelemetry>,
    mapping: Option<&AmsMapping>,
) -> Result<(), JobPrepError> {
    match (mapping, telemetry) {
        (Some(mapping), Some(telem)) => mapping
            .validate(&telem.ams_units, telem.vt_tray.is_some())
            .map_err(|err| JobPrepError::InvalidParams(err.to_string())),
        (Some(_), None) => Err(JobPrepError::InvalidParams(
            "printer telemetry unavailable for commit-time AMS mapping check".to_owned(),
        )),
        (None, _) => Ok(()),
    }
}

/// Per-printer in-flight `start_job` reservation table.
#[derive(Debug, Default)]
pub struct StartJobReservations {
    in_flight: Mutex<HashSet<String>>,
}

impl StartJobReservations {
    /// Creates an empty reservation table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves `printer_id` or returns [`JobPrepError::InFlight`] when already held.
    pub fn try_reserve(&self, printer_id: &str) -> Result<StartJobReservation<'_>, JobPrepError> {
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.insert(printer_id.to_owned()) {
            return Err(JobPrepError::InFlight(format!(
                "printer '{printer_id}' already has a start_job in flight"
            )));
        }
        Ok(StartJobReservation {
            table: self,
            printer_id: printer_id.to_owned(),
        })
    }

    fn release(&self, printer_id: &str) {
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(printer_id);
    }
}

/// RAII reservation released when the `start_job` call finishes.
#[derive(Debug)]
pub struct StartJobReservation<'a> {
    table: &'a StartJobReservations,
    printer_id: String,
}

impl Drop for StartJobReservation<'_> {
    fn drop(&mut self) {
        self.table.release(&self.printer_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::domain::{
        AmsUnit, FilamentTray, GcodeState, NozzleState, VortekRackState, VortekSlot,
    };
    use crate::slicer::{FilamentUsage, ProjectSettingsSummary};

    fn tray(id: u8, material: &str) -> FilamentTray {
        FilamentTray {
            id,
            material: Some(material.to_owned()),
            color_rgba: Some("FFFFFFFF".to_owned()),
            remain_percent: Some(80),
            nozzle_temp_min_c: Some(190),
            nozzle_temp_max_c: Some(230),
            bed_temp_c: Some(55),
            tag_uid: None,
        }
    }

    fn telemetry_with_ams() -> PrinterTelemetry {
        PrinterTelemetry {
            gcode_state: GcodeState::Idle,
            nozzles: vec![NozzleState {
                index: 0,
                temp_c: 25.0,
                target_temp_c: 0.0,
                nozzle_type: "hardened_steel".to_owned(),
                nozzle_diameter_mm: 0.4,
                is_active: true,
            }],
            ams_units: vec![AmsUnit {
                id: 0,
                humidity_level: Some(1),
                temp_c: Some(25.0),
                trays: vec![tray(0, "PLA"), tray(1, "PETG")],
            }],
            ..PrinterTelemetry::default()
        }
    }

    fn plate_with_filaments(count: usize) -> SlicedPlateManifest {
        SlicedPlateManifest {
            index: 1,
            filaments: (1..=count)
                .map(|id| FilamentUsage {
                    id: u32::try_from(id).unwrap_or(1),
                    filament_type: Some("PLA".to_owned()),
                    color: Some("FFFFFFFF".to_owned()),
                    used_g: Some(1.0),
                    used_m: Some(1.0),
                    nozzle_diameter: Some(0.4),
                    ..FilamentUsage::default()
                })
                .collect(),
            ..SlicedPlateManifest::default()
        }
    }

    #[test]
    fn use_ams_false_keeps_only_external_trays() {
        let trays = vec![
            LoadedTray {
                source: TraySource::Ams {
                    ams_id: 0,
                    slot_id: 0,
                },
                material: "PLA".to_owned(),
                color: None,
                feed: crate::slicer::FeedSide::Both,
            },
            LoadedTray {
                source: TraySource::External,
                material: "PLA".to_owned(),
                color: None,
                feed: crate::slicer::FeedSide::Both,
            },
        ];
        let filtered = filter_trays_for_use_ams(trays, Some(false));
        assert_eq!(filtered.len(), 1);
        assert!(matches!(filtered[0].source, TraySource::External));
    }

    #[test]
    fn explicit_mapping_rejects_contradictory_use_ams() -> Result<(), Box<dyn std::error::Error>> {
        let mapping = AmsMapping::from_slot_refs_auto(vec![AmsSlotRef {
            ams_id: 254,
            slot_id: 254,
        }])?;
        let err = validate_use_ams_against_mapping(&mapping, Some(true))
            .err()
            .ok_or("contradictory use_ams must fail")?;
        assert_eq!(
            err,
            JobPrepError::InvalidParams(
                "cannot set use_ams=true when mapping targets only the external spool (254, 254)"
                    .to_owned()
            )
        );
        Ok(())
    }

    #[test]
    fn multi_filament_plate_without_topology_fails_closed() -> Result<(), Box<dyn std::error::Error>>
    {
        let plate = plate_with_filaments(2);
        let err = plan_start_job_ams(&PrinterModel::H2C, None, Some(&plate), None, None, None)
            .err()
            .ok_or("multi-filament requires mapping")?;
        assert!(matches!(err, JobPrepError::InvalidParams(_)));
        Ok(())
    }

    #[test]
    fn default_ams_tray_selects_lowest_slot() -> Result<(), Box<dyn std::error::Error>> {
        let telem = telemetry_with_ams();
        let tray = default_ams_tray_from_telemetry(&telem, None).ok_or("ams tray")?;
        assert_eq!(tray_source_ids(tray.source), (0, 0));
        let petg = default_ams_tray_from_telemetry(&telem, Some("PETG")).ok_or("petg")?;
        assert_eq!(tray_source_ids(petg.source), (0, 1));
        Ok(())
    }

    #[test]
    fn commit_state_rejects_missing_tray_and_missing_telemetry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mapping = AmsMapping::from_slot_refs_auto(vec![AmsSlotRef {
            ams_id: 0,
            slot_id: 0,
        }])?;
        let mut telem = telemetry_with_ams();
        validate_commit_state(Some(&telem), Some(&mapping))?;
        telem.ams_units[0].trays.clear();
        assert!(validate_commit_state(Some(&telem), Some(&mapping)).is_err());
        assert!(validate_commit_state(None, Some(&mapping)).is_err());
        validate_commit_state(None, None)?;
        Ok(())
    }

    #[test]
    fn h2c_pla_plate_plans_against_loaded_ams_tray() -> Result<(), Box<dyn std::error::Error>> {
        let telem = PrinterTelemetry {
            gcode_state: GcodeState::Idle,
            nozzles: vec![NozzleState {
                index: 0,
                temp_c: 26.0,
                target_temp_c: 0.0,
                nozzle_type: "hardened_steel".to_owned(),
                nozzle_diameter_mm: 0.4,
                is_active: true,
            }],
            vortek: Some(VortekRackState {
                slots: vec![VortekSlot {
                    slot: 1,
                    nozzle_type: "hardened_steel".to_owned(),
                    nozzle_diameter_mm: 0.4,
                    filament_id: None,
                    filament_name: None,
                    wear: None,
                    status: "docked".to_owned(),
                }],
                ..VortekRackState::default()
            }),
            ams_units: vec![AmsUnit {
                id: 0,
                humidity_level: Some(2),
                temp_c: Some(25.0),
                trays: vec![tray(0, "PLA"), tray(1, "PETG")],
            }],
            vt_tray: Some(tray(254, "TPU")),
            ..PrinterTelemetry::default()
        };
        let plate = SlicedPlateManifest {
            index: 1,
            filaments: vec![FilamentUsage {
                id: 1,
                filament_type: Some("PLA".to_owned()),
                color: Some("#00AE42".to_owned()),
                used_g: Some(13.25),
                used_m: Some(4.4),
                group_id: Some("0".to_owned()),
                nozzle_diameter: Some(0.4),
                used_for_object: Some(true),
                used_for_support: Some(false),
                ..FilamentUsage::default()
            }],
            ..SlicedPlateManifest::default()
        };
        let settings = ProjectSettingsSummary {
            printer_model: Some("Bambu Lab H2C".to_owned()),
            nozzle_temperatures_c: vec![220.0],
            ..ProjectSettingsSummary::default()
        };
        let plan =
            plan_vortek_slots_for_plate(&PrinterModel::H2C, &telem, &plate, Some(&settings), false)
                .map_err(|err| format!("H2C PLA plate should plan: {err}"))?;
        assert!(plan.is_some(), "expected a slot plan, got {plan:?}");
        let external_only =
            plan_vortek_slots_for_plate(&PrinterModel::H2C, &telem, &plate, Some(&settings), true)
                .map_err(|err| {
                    format!("external-only PLA miss is not a hard slice error: {err}")
                })?;
        assert!(external_only.is_none());
        Ok(())
    }

    #[test]
    fn second_in_flight_start_is_rejected_until_release() -> Result<(), Box<dyn std::error::Error>>
    {
        let table = StartJobReservations::new();
        let first = table.try_reserve("h2c-lab")?;
        let err = table
            .try_reserve("h2c-lab")
            .err()
            .ok_or("duplicate reservation must fail")?;
        assert!(matches!(err, JobPrepError::InFlight(_)));
        drop(first);
        table.try_reserve("h2c-lab")?;
        Ok(())
    }
}
