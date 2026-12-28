// SPDX-License-Identifier: Apache-2.0

//! Pure physical-safety validators: per-model heater bounds and the fail-closed G-code filter.

use std::collections::BTreeSet;

use crate::core::domain::PrinterModel;
use crate::core::error::PrintError;

/// Maximum number of G-code lines accepted in one staged `send_gcode` payload.
pub const MAX_GCODE_LINES: usize = 32;

/// Maximum byte length of a single G-code line.
pub const MAX_GCODE_LINE_BYTES: usize = 96;

/// Hard-blocked `(letter, major code)` pairs, with every minor variant (`M303.1`) included.
/// Only a human-managed allowlist can lift one.
pub const GCODE_HARD_BLOCKLIST: &[(char, u32)] = &[
    ('M', 303),  // PID autotune: unattended heating to arbitrary targets
    ('M', 302),  // allow cold extrusion
    ('M', 500),  // save settings to EEPROM
    ('M', 502),  // factory reset settings
    ('M', 997),  // firmware update
    ('M', 999),  // restart after a halt, clearing thermal-runaway stops
    ('M', 1002), // Bambu calibration/action claims
    ('M', 92),   // steps/mm motor calibration
    ('M', 906),  // stepper motor current
    ('M', 211),  // software endstops on/off
    ('M', 121),  // disable endstops
    ('M', 42),   // raw pin write; `I1` can drive a heater pin past every cap
    ('M', 301),  // hotend PID tuning values
    ('M', 304),  // bed PID tuning values
    ('M', 306),  // hotend thermal model (MPC) values
    ('M', 851),  // Z probe offset: can drive the nozzle into the bed
    ('M', 290),  // babystep Z: same crash risk
    ('M', 206),  // home offsets
    ('M', 428),  // set home offsets from current position
    ('M', 201),  // max acceleration limits
    ('M', 203),  // max feedrate limits
    ('M', 3),    // laser/spindle on (H2 laser module)
    ('M', 4),    // laser/spindle on, counter-clockwise
];

/// Stock Bambu Lab sliced-plate commands that remain on [`GCODE_HARD_BLOCKLIST`] for
/// interactive `send_gcode`, but are allowed in genuine H2C start/end G-code.
pub const SLICED_PLATE_STOCK_COMMANDS: &[(char, u32)] = &[
    ('M', 201),  // max acceleration limits
    ('M', 203),  // max feedrate limits
    ('M', 211),  // software endstops on/off
    ('M', 500),  // save settings to EEPROM
    ('M', 1002), // Bambu calibration/action claims
];

/// Which G-code gate is applying [`GCODE_HARD_BLOCKLIST`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcodePolicy {
    /// Interactive `send_gcode`: every hard-blocked command is rejected unless allowlisted.
    Interactive,
    /// Sliced `.gcode.3mf` plates: hard-blocked commands except [`SLICED_PLATE_STOCK_COMMANDS`].
    SlicedPlate,
}

impl GcodePolicy {
    /// Returns `true` when `letter`/`major` is forbidden under this policy.
    #[must_use]
    pub fn forbids(self, letter: char, major: u32) -> bool {
        if !GCODE_HARD_BLOCKLIST.contains(&(letter, major)) {
            return false;
        }
        match self {
            Self::Interactive => true,
            Self::SlicedPlate => !SLICED_PLATE_STOCK_COMMANDS.contains(&(letter, major)),
        }
    }

    /// Derived forbidden `(letter, major)` pairs for this policy.
    #[must_use]
    pub fn forbidden_commands(self) -> Vec<(char, u32)> {
        GCODE_HARD_BLOCKLIST
            .iter()
            .copied()
            .filter(|&(letter, major)| self.forbids(letter, major))
            .collect()
    }
}

/// Heater targeted by a G-code temperature command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaterKind {
    /// Hotend / nozzle (`M104` / `M109`).
    Nozzle,
    /// Bed (`M140` / `M190`).
    Bed,
    /// Chamber (`M141` / `M191`).
    Chamber,
}

impl HeaterKind {
    /// Returns this heater's ceiling from `caps`.
    #[must_use]
    pub fn cap_c(self, caps: &TempCaps) -> u16 {
        match self {
            Self::Nozzle => caps.nozzle_c,
            Self::Bed => caps.bed_c,
            Self::Chamber => caps.chamber_c,
        }
    }

    /// Stable heater name used in safety errors.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nozzle => "nozzle",
            Self::Bed => "bed",
            Self::Chamber => "chamber",
        }
    }
}

/// G/M/T command with its minor code (`M620.1` is `('M', 620, 1)`).
type Command = (char, u32, u32);

/// Per-model heater ceilings in whole degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TempCaps {
    /// Hottest nozzle target accepted, per hotend.
    pub nozzle_c: u16,
    /// Hottest bed target accepted.
    pub bed_c: u16,
    /// `0` on printers without an active chamber heater.
    pub chamber_c: u16,
}

impl TempCaps {
    /// Returns the heater ceilings for `model`; unknown models get the conservative caps
    /// (minimum ceiling across all supported Bambu Lab models: 300 C nozzle, 80 C bed, 0 C chamber).
    #[must_use]
    pub fn for_model(model: &PrinterModel) -> Self {
        let (nozzle_c, bed_c, chamber_c) = match model {
            PrinterModel::H2C | PrinterModel::H2D => (350, 120, 65),
            PrinterModel::X1E => (300, 120, 65),
            PrinterModel::X1C => (300, 120, 0),
            PrinterModel::P1S | PrinterModel::P1P | PrinterModel::A1 => (300, 100, 0),
            PrinterModel::A1Mini | PrinterModel::Unknown(_) => (300, 80, 0),
        };
        Self {
            nozzle_c,
            bed_c,
            chamber_c,
        }
    }

    /// Validates a nozzle target against `0..=nozzle_c`, returning it as whole degrees.
    pub fn validate_nozzle(&self, target_c: f64) -> Result<u16, PrintError> {
        validate_temp("nozzle", target_c, self.nozzle_c)
    }

    /// Validates a bed target against `0..=bed_c`.
    pub fn validate_bed(&self, target_c: f64) -> Result<u16, PrintError> {
        validate_temp("bed", target_c, self.bed_c)
    }

    /// Validates a chamber target against `0..=chamber_c`.
    pub fn validate_chamber(&self, target_c: f64) -> Result<u16, PrintError> {
        validate_temp("chamber", target_c, self.chamber_c)
    }

    /// Maps a G-code command to the heater it targets, if any.
    #[must_use]
    pub fn heater_kind_for_command(letter: char, major: u32) -> Option<HeaterKind> {
        match (letter, major) {
            ('M', 104 | 109) => Some(HeaterKind::Nozzle),
            ('M', 140 | 190) => Some(HeaterKind::Bed),
            ('M', 141 | 191) => Some(HeaterKind::Chamber),
            _ => None,
        }
    }

    /// Returns the heater ceiling for `letter`/`major`, if that command sets a heater.
    #[must_use]
    pub fn cap_for_command(&self, letter: char, major: u32) -> Option<u16> {
        Self::heater_kind_for_command(letter, major).map(|kind| kind.cap_c(self))
    }

    /// Validates a scanned peak heater temperature against this printer's ceiling.
    pub fn validate_peak(
        &self,
        plate_index: u32,
        heater: HeaterKind,
        peak: Option<f64>,
    ) -> Result<(), PrintError> {
        let cap_c = heater.cap_c(self);
        if let Some(temp) = peak
            && (!temp.is_finite() || temp < 0.0 || temp > f64::from(cap_c))
        {
            return Err(PrintError::SafetyRejected(format!(
                "plate {plate_index} peak {} temperature {temp} C exceeds 0..={cap_c} C limit",
                heater.as_str()
            )));
        }
        Ok(())
    }
}

fn validate_temp(heater: &str, target_c: f64, cap: u16) -> Result<u16, PrintError> {
    if !target_c.is_finite() || target_c < 0.0 || target_c.fract() != 0.0 {
        return Err(PrintError::SafetyRejected(format!(
            "{heater} temperature must be a whole number of degrees in 0..={cap} C"
        )));
    }
    if target_c > f64::from(cap) {
        return Err(PrintError::SafetyRejected(format!(
            "{heater} temperature {target_c} C exceeds this printer's {cap} C limit"
        )));
    }
    u16::try_from(target_c as u32)
        .map_err(|_| PrintError::SafetyRejected(format!("{heater} temperature out of range")))
}

/// Line-by-line G-code filter with a hard blocklist and an optional human-managed allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcodeFilter {
    allowlist: BTreeSet<Command>,
}

impl GcodeFilter {
    /// Filter with no allowlist: every blocklisted command is rejected.
    #[must_use]
    pub fn strict() -> Self {
        Self::default()
    }

    /// Filter lifting the blocklist for exactly `codes` (e.g. `"M500"`).
    pub fn with_allowlist<I, S>(codes: I) -> Result<Self, PrintError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let allowlist = codes
            .into_iter()
            .map(|code| parse_command(&code.as_ref().to_ascii_uppercase()))
            .collect::<Result<_, _>>()?;
        Ok(Self { allowlist })
    }

    /// Validates every line and returns them normalized (uppercase, single-spaced).
    pub fn validate_lines(
        &self,
        lines: &[String],
        caps: &TempCaps,
    ) -> Result<Vec<String>, PrintError> {
        if lines.is_empty() || lines.len() > MAX_GCODE_LINES {
            return Err(PrintError::SafetyRejected(format!(
                "G-code payload must contain 1..={MAX_GCODE_LINES} lines"
            )));
        }
        lines
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                self.validate_line(line, caps).map_err(|reason| {
                    PrintError::SafetyRejected(format!("line {}: {reason}", idx + 1))
                })
            })
            .collect()
    }

    fn validate_line(&self, line: &str, caps: &TempCaps) -> Result<String, String> {
        if line.len() > MAX_GCODE_LINE_BYTES {
            return Err(format!("exceeds {MAX_GCODE_LINE_BYTES} bytes"));
        }
        if !line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'-' | b'+'))
        {
            return Err(
                "only ASCII letters, digits, spaces and . + - are allowed (no comments, \
                 checksums, control characters or newlines)"
                    .to_owned(),
            );
        }
        let upper = line.to_ascii_uppercase();
        let mut tokens = upper.split_ascii_whitespace();
        let command = tokens.next().ok_or_else(|| "empty line".to_owned())?;
        let code = parse_command(command).map_err(|err| err.to_string())?;
        let params: Vec<&str> = tokens.collect();

        let (letter, major, _) = code;
        if GCODE_HARD_BLOCKLIST.contains(&(letter, major)) && !self.allowlist.contains(&code) {
            return Err(format!("{command} is hard-blocked"));
        }

        let heater_cap = caps
            .cap_for_command(letter, major)
            .or_else(|| (letter == 'M' && major == 303).then_some(caps.nozzle_c));
        let heater_only_srt = heater_cap.is_some() && major != 303;
        for param in &params {
            let mut chars = param.chars();
            let letter = chars.next().unwrap_or(' ');
            let value = chars.as_str();
            if !letter.is_ascii_alphabetic() || matches!(letter, 'G' | 'M' | 'N') {
                return Err(format!("parameter {param:?} is not allowed"));
            }
            if heater_only_srt && !matches!(letter, 'R'..='T') {
                return Err(format!(
                    "heater command only takes S, R or T, not {param:?}"
                ));
            }
            if !value
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+'))
            {
                return Err(format!("parameter {param:?} has a non-numeric value"));
            }
            if let Some(cap) = heater_cap
                && matches!(letter, 'S' | 'R')
            {
                let target: f64 = value
                    .parse()
                    .map_err(|_| format!("heater target {param:?} is not a number"))?;
                if !(0.0..=f64::from(cap)).contains(&target) {
                    return Err(format!("heater target {target} C outside 0..={cap} C"));
                }
            }
        }

        Ok(std::iter::once(command)
            .chain(params)
            .collect::<Vec<_>>()
            .join(" "))
    }
}

fn parse_command(token: &str) -> Result<Command, PrintError> {
    let mut chars = token.chars();
    let letter = chars.next().unwrap_or(' ');
    let digits = chars.as_str();
    let (major, minor) = digits.split_once('.').unwrap_or((digits, "0"));
    let numeric = |s: &str| !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit());
    if !matches!(letter, 'G' | 'M' | 'T') || !numeric(major) || !numeric(minor) {
        return Err(PrintError::SafetyRejected(format!(
            "{token:?} is not a G/M/T command"
        )));
    }
    let number = |s: &str| {
        s.parse()
            .map_err(|_| PrintError::SafetyRejected(format!("{token:?} has an invalid code")))
    };
    Ok((letter, number(major)?, number(minor)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h2c_temp_caps_and_gcode_filter_enforce_limits() -> Result<(), PrintError> {
        let caps = TempCaps::for_model(&PrinterModel::H2C);
        assert_eq!(caps.nozzle_c, 350);
        assert_eq!(caps.bed_c, 120);
        assert_eq!(caps.chamber_c, 65);
        assert_eq!(caps.validate_nozzle(350.0)?, 350);
        assert!(caps.validate_nozzle(351.0).is_err());
        assert!(caps.validate_bed(121.0).is_err());
        assert!(caps.validate_chamber(66.0).is_err());

        let filter = GcodeFilter::strict();
        let ok = filter.validate_lines(&["m104 s220 t0".to_owned()], &caps)?;
        assert_eq!(ok, vec!["M104 S220 T0"]);
        assert!(
            filter
                .validate_lines(&["M104 S360".to_owned()], &caps)
                .is_err()
        );
        assert!(
            filter
                .validate_lines(&["M303 S200".to_owned()], &caps)
                .is_err()
        );
        assert!(
            filter
                .validate_lines(&["G28 ; comment".to_owned()], &caps)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn per_model_temp_caps_cover_all_known_and_unknown_models() -> Result<(), PrintError> {
        let h2d = TempCaps::for_model(&PrinterModel::H2D);
        assert_eq!((h2d.nozzle_c, h2d.bed_c, h2d.chamber_c), (350, 120, 65));

        let x1e = TempCaps::for_model(&PrinterModel::X1E);
        assert_eq!((x1e.nozzle_c, x1e.bed_c, x1e.chamber_c), (300, 120, 65));

        let x1c = TempCaps::for_model(&PrinterModel::X1C);
        assert_eq!((x1c.nozzle_c, x1c.bed_c, x1c.chamber_c), (300, 120, 0));
        assert!(x1c.validate_nozzle(310.0).is_err());
        assert!(x1c.validate_chamber(40.0).is_err());

        let p1s = TempCaps::for_model(&PrinterModel::P1S);
        assert_eq!((p1s.nozzle_c, p1s.bed_c, p1s.chamber_c), (300, 100, 0));
        assert!(p1s.validate_bed(110.0).is_err());

        let a1_mini = TempCaps::for_model(&PrinterModel::A1Mini);
        assert_eq!(
            (a1_mini.nozzle_c, a1_mini.bed_c, a1_mini.chamber_c),
            (300, 80, 0)
        );
        assert!(a1_mini.validate_bed(85.0).is_err());
        assert_eq!(a1_mini.validate_bed(80.0)?, 80);

        let unknown = TempCaps::for_model(&PrinterModel::parse("custom-model"));
        assert_eq!(
            (unknown.nozzle_c, unknown.bed_c, unknown.chamber_c),
            (300, 80, 0)
        );
        assert_eq!(
            TempCaps::for_model(&PrinterModel::parse("bambu-h2c")),
            TempCaps::for_model(&PrinterModel::H2C)
        );
        Ok(())
    }

    #[test]
    fn sliced_plate_policy_is_hard_blocklist_minus_stock_exemptions() {
        let interactive = GcodePolicy::Interactive.forbidden_commands();
        let sliced = GcodePolicy::SlicedPlate.forbidden_commands();
        assert_eq!(interactive, GCODE_HARD_BLOCKLIST);
        for cmd in SLICED_PLATE_STOCK_COMMANDS {
            assert!(
                GCODE_HARD_BLOCKLIST.contains(cmd),
                "stock exemption {cmd:?} must stay on the hard blocklist"
            );
            assert!(
                !sliced.contains(cmd),
                "stock exemption {cmd:?} must be allowed on sliced plates"
            );
            assert!(GcodePolicy::Interactive.forbids(cmd.0, cmd.1));
            assert!(!GcodePolicy::SlicedPlate.forbids(cmd.0, cmd.1));
        }
        for cmd in GCODE_HARD_BLOCKLIST {
            if SLICED_PLATE_STOCK_COMMANDS.contains(cmd) {
                continue;
            }
            assert!(
                sliced.contains(cmd),
                "hard-blocked {cmd:?} must also be forbidden on sliced plates"
            );
        }
        assert_eq!(
            sliced.len() + SLICED_PLATE_STOCK_COMMANDS.len(),
            GCODE_HARD_BLOCKLIST.len()
        );
        assert!(GcodePolicy::SlicedPlate.forbids('M', 42));
        assert!(GcodePolicy::SlicedPlate.forbids('M', 303));
        assert!(GcodePolicy::SlicedPlate.forbids('M', 999));
        assert!(!GcodePolicy::SlicedPlate.forbids('M', 1002));
        assert!(!GcodePolicy::SlicedPlate.forbids('M', 201));
        assert!(!GcodePolicy::SlicedPlate.forbids('M', 500));
    }

    #[test]
    fn heater_command_caps_and_peak_validation_share_one_mapping() -> Result<(), PrintError> {
        let x1c = TempCaps::for_model(&PrinterModel::X1C);
        assert_eq!(
            TempCaps::heater_kind_for_command('M', 104),
            Some(HeaterKind::Nozzle)
        );
        assert_eq!(
            TempCaps::heater_kind_for_command('M', 190),
            Some(HeaterKind::Bed)
        );
        assert_eq!(
            TempCaps::heater_kind_for_command('M', 141),
            Some(HeaterKind::Chamber)
        );
        assert_eq!(x1c.cap_for_command('M', 104), Some(300));
        assert_eq!(x1c.cap_for_command('M', 140), Some(120));
        assert_eq!(x1c.cap_for_command('M', 191), Some(0));
        assert_eq!(x1c.cap_for_command('G', 1), None);
        x1c.validate_peak(1, HeaterKind::Nozzle, Some(300.0))?;
        assert!(
            x1c.validate_peak(1, HeaterKind::Nozzle, Some(310.0))
                .is_err()
        );
        assert!(
            x1c.validate_peak(1, HeaterKind::Chamber, Some(40.0))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn interactive_strict_filter_rejects_stock_slice_commands_and_hard_blocks() {
        let caps = TempCaps::for_model(&PrinterModel::H2C);
        let filter = GcodeFilter::strict();
        assert!(
            filter
                .validate_lines(&["M42 P1 S1".to_owned()], &caps)
                .is_err()
        );
        assert!(
            filter
                .validate_lines(&["M303 S200".to_owned()], &caps)
                .is_err()
        );
        assert!(filter.validate_lines(&["M999".to_owned()], &caps).is_err());
        assert!(filter.validate_lines(&["M1002".to_owned()], &caps).is_err());
        assert!(
            filter
                .validate_lines(&["M201 X1000".to_owned()], &caps)
                .is_err()
        );
        assert!(filter.validate_lines(&["M500".to_owned()], &caps).is_err());
        assert!(
            filter
                .validate_lines(&["M104 S220".to_owned()], &caps)
                .is_ok()
        );
    }
}
