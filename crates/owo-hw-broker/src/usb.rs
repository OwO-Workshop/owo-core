//! Independent USB actors for `OwO Pad` (`VID 0x1209`, Raw HID `0xFF60` + heartbeat)
//! and `OwO Terminal` (`VID 0x303A`, `250 ms` USB settle, BLAKE3 PSRAM, `< 2 KB` COBS
//! `DrawCmd` @ 30–60 fps), with Adapter 1 (Real USB) and Virtual transports.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::{wait_ready, DrawCmd, FdPollerWaker, PollInterest};
use serde::{Deserialize, Serialize};

use crate::cobs::{
    cobs_decode, compute_asset_blake3, decode_draw_packet_cobs, encode_draw_batch_cobs,
    encode_tone_packet_cobs, terminal_packet_opcode, validate_terminal_packet_cobs, TonePacket,
    BLAKE3_OUT_LEN, MAX_COBS_PACKET_BYTES, OP_ASSET_BEGIN, OP_ASSET_CHUNK, OP_ASSET_COMMIT,
    OP_AUDIO_PLAY_CUE, OP_AUDIO_PLAY_TONE, OP_AUDIO_SET_MUTE, OP_AUDIO_SET_VOLUME, OP_AUDIO_STOP,
    OP_BLIT_ASSET, OP_TONE,
};
use crate::error::HwError;
use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH};
use crate::hash::bytes_to_lower_hex;

/// Standalone `OwO Pad` RP2040 QMK/Vial USB Vendor ID (`CHARTER.md` §6).
pub const USB_VID_OWO_PAD: u16 = 0x1209;

/// Standalone `OwO Pad` QMK Raw HID Usage Page (`0xFF60`).
pub const RAW_HID_USAGE_PAGE: u16 = 0xFF60;

/// Standard QMK Raw HID report length in bytes.
pub const RAW_HID_REPORT_LEN: usize = 64;

/// `OwO Pad` Raw HID protocol header magic (`"OW"`).
pub const RAW_HID_MAGIC: [u8; 2] = [0x4F, 0x57];

/// Host->Pad heartbeat opcode inside Raw HID `0xFF60` reports.
pub const RAW_HID_OP_HEARTBEAT: u8 = 0x01;

/// Host->Pad RGB LED state opcode inside Raw HID `0xFF60` reports (`hw.led`).
pub const RAW_HID_OP_LED: u8 = 0x02;

/// Pad->Host key state report opcode inside Raw HID `0xFF60` reports.
pub const RAW_HID_OP_KEY_EVENT: u8 = 0x10;

/// Number of addressable RGB LEDs on standalone 3-key `OwO Pad` (`K1`, `K2`, `K3`).
pub const PAD_LED_COUNT: u8 = 3;

/// Valid bitmask covering all addressable LEDs on `OwO Pad` (`0b111`).
pub const PAD_LED_MASK_ALL: u8 = (1 << PAD_LED_COUNT) - 1;

/// Host->Pad heartbeat cadence keeping Pad out of keyboard fallback mode (`500 ms`).
pub const PAD_HEARTBEAT_INTERVAL_MS: u64 = 500;

/// Firmware timeout after which `OwO Pad` drops back to standard USB HID keyboard mode.
pub const PAD_HEARTBEAT_TIMEOUT_MS: u64 = 1_500;

/// Host 3-key chord window (`<= 60 ms`, `CHARTER.md` §6). Classification lives in Macros `GestureEngine`.
pub const PAD_CHORD_WINDOW_MS: u64 = 60;

/// Espressif ESP32-S3 USB Vendor ID for `OwO Terminal` (`CHARTER.md` §6).
pub const USB_VID_OWO_TERMINAL: u16 = 0x303A;

/// Mandatory USB CDC settle window in milliseconds (`250 ms`, `CLOCK_UPTIME_RAW`).
pub const USB_SETTLE_DELAY_MS: u64 = 250;

/// Target frame interval for 60 fps ceiling (`16 ms`, 30–60 fps streaming budget).
pub const MIN_FRAME_INTERVAL_MS: u64 = 16;

/// Maximum queued COBS packets buffered during the `250 ms` USB settle window.
pub const MAX_SETTLE_QUEUE_PACKETS: usize = 64;

/// Maximum `POLLOUT` retries on non-blocking USB CDC `EAGAIN` before failing the write.
const MAX_CDC_EAGAIN_RETRIES: usize = 10;

/// Maximum queued Raw HID `0xFF60` input reports buffered from `IOHIDManager`.
pub const MAX_HID_REPORT_QUEUE: usize = 128;

/// Minimum interval between IOKit USB CDC (`VID 0x303A`) auto-open probes when disconnected.
pub const USB_CDC_PROBE_INTERVAL_MS: u64 = 500;

/// macOS IOKit `kIOReturnNotPermitted` (`0xE000_02E2`).
const K_IO_RETURN_NOT_PERMITTED: i32 = 0xE000_02E2_u32 as i32;

/// Canonical permission identifier published in `hw:permissions` and `hw.request_permission`.
pub const INPUT_MONITORING_PERMISSION_ID: &str = "input_monitoring";

/// macOS System Settings deep-link URL for Privacy & Security -> Input Monitoring.
pub const INPUT_MONITORING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

/// Unified macOS TCC permission status mapped from `IOHIDCheckAccess(kIOHIDRequestTypeListenEvent)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionStatus {
    /// `kIOHIDAccessTypeGranted` (`0`).
    Granted,
    /// `kIOHIDAccessTypeDenied` (`1`).
    Denied,
    /// `kIOHIDAccessTypeUnknown` (`2`) — not yet prompted (`can_prompt == true`).
    NotDetermined,
}

impl PermissionStatus {
    /// Converts a raw macOS `IOHIDAccessType` integer (`0=Granted, 1=Denied, 2=Unknown`).
    #[must_use]
    pub const fn from_iokit_access_type(raw: u32) -> Self {
        match raw {
            0 => Self::Granted,
            1 => Self::Denied,
            _ => Self::NotDetermined,
        }
    }
}

/// Typed error returned when opening macOS `IOHIDManager` for `OwO Pad` (`VID 0x1209`, `0xFF60`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidOpenError {
    /// `IOHIDManagerOpen` returned `kIOReturnNotPermitted` (`0xE000_02E2`) or
    /// `IOHIDCheckAccess(kIOHIDRequestTypeListenEvent)` reported `Denied`.
    InputMonitoringDenied,
    /// `IOHIDCheckAccess(kIOHIDRequestTypeListenEvent)` reported `Unknown`; opening was deferred
    /// to avoid triggering unsolicited TCC dialogs at daemon startup or in headless tests.
    InputMonitoringNotDetermined,
    /// `IOHIDManagerOpen` failed with another non-zero `IOReturn`.
    OpenFailed { io_return: i32 },
    /// CoreFoundation matching dictionary or manager initialization failed before open.
    CoreFoundationInitFailed,
}

impl fmt::Display for HidOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputMonitoringDenied => write!(
                f,
                "macOS Input Monitoring permission denied (kIOReturnNotPermitted 0xE00002E2)"
            ),
            Self::InputMonitoringNotDetermined => {
                write!(f, "macOS Input Monitoring permission not yet determined")
            }
            Self::OpenFailed { io_return } => {
                write!(
                    f,
                    "IOHIDManagerOpen failed (IOReturn 0x{:08X})",
                    *io_return as u32
                )
            }
            Self::CoreFoundationInitFailed => {
                write!(f, "CoreFoundation IOHIDManager initialization failed")
            }
        }
    }
}

impl std::error::Error for HidOpenError {}

/// Classifies a non-zero `IOHIDManagerOpen` `IOReturn` without discarding `kIOReturnNotPermitted`.
const fn classify_hid_open_return(io_return: i32) -> HidOpenError {
    if io_return == K_IO_RETURN_NOT_PERMITTED {
        HidOpenError::InputMonitoringDenied
    } else {
        HidOpenError::OpenFailed { io_return }
    }
}

/// Injectable seam for macOS Input Monitoring TCC checks, prompts, and System Settings deep-links.
///
/// Production `RealUsb` mode uses [`SystemPermissionBackend`]; headless CI and tests inject a fake
/// backend so zero real macOS TCC popups or System Settings windows ever trigger during tests.
pub trait PermissionBackend: Send + Sync {
    /// Checks `IOHIDCheckAccess(kIOHIDRequestTypeListenEvent)`.
    fn check_input_monitoring(&self) -> PermissionStatus;

    /// Calls `IOHIDRequestAccess(kIOHIDRequestTypeListenEvent)`.
    fn request_input_monitoring(&self) -> bool;

    /// Opens the macOS System Settings Input Monitoring pane (`Privacy_ListenEvent`) if running in
    /// a local Aqua session. Returns `Ok(true)` if launched, `Ok(false)` if skipped (e.g. headless/SSH).
    fn open_input_monitoring_settings(&self) -> Result<bool, HwError>;
}

fn is_local_aqua_session() -> bool {
    let over_ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some_and(|val| !val.is_empty()));
    if over_ssh {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        macos_iokit::is_on_console_aqua_session()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Production macOS TCC backend backed by IOKit `IOHIDCheckAccess` / `IOHIDRequestAccess`
/// and Aqua-session-gated `/usr/bin/open` (structurally locked to `INPUT_MONITORING_SETTINGS_URL`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SystemPermissionBackend;

impl PermissionBackend for SystemPermissionBackend {
    fn check_input_monitoring(&self) -> PermissionStatus {
        #[cfg(target_os = "macos")]
        {
            macos_iokit::check_input_monitoring_access()
        }
        #[cfg(not(target_os = "macos"))]
        {
            PermissionStatus::Granted
        }
    }

    fn request_input_monitoring(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            macos_iokit::request_input_monitoring_access()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    fn open_input_monitoring_settings(&self) -> Result<bool, HwError> {
        if !is_local_aqua_session() {
            return Ok(false);
        }
        let status = std::process::Command::new("/usr/bin/open")
            .arg(INPUT_MONITORING_SETTINGS_URL)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(HwError::Io)?;
        Ok(status.success())
    }
}

/// No-TCC permission backend for virtual/headless adapters so CI never touches macOS TCC.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AlwaysGrantedPermissionBackend;

impl PermissionBackend for AlwaysGrantedPermissionBackend {
    fn check_input_monitoring(&self) -> PermissionStatus {
        PermissionStatus::Granted
    }

    fn request_input_monitoring(&self) -> bool {
        true
    }

    fn open_input_monitoring_settings(&self) -> Result<bool, HwError> {
        Ok(false)
    }
}

/// Open HID manager session abstraction behind [`RealUsbPadTransport`].
pub trait HidManagerSession: Send {
    fn pump(&mut self);
    fn is_connected(&self) -> bool;
    fn write_output_report(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError>;
    fn read_report(&mut self) -> Option<[u8; RAW_HID_REPORT_LEN]>;
}

// ---------------------------------------------------------------------------
// Actor 1: Standalone `OwO Pad` (`VID 0x1209`, Raw HID `0xFF60` + Heartbeat)
// ---------------------------------------------------------------------------

/// Hardware key identifier on standalone 3-key `OwO Pad`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PadKey {
    K1,
    K2,
    K3,
}

impl PadKey {
    /// Parses `"k1"`, `"k2"`, or `"k3"` (case-insensitive) into a [`PadKey`].
    pub fn parse(raw: &str) -> Result<Self, HwError> {
        match raw.to_ascii_lowercase().as_str() {
            "k1" => Ok(Self::K1),
            "k2" => Ok(Self::K2),
            "k3" => Ok(Self::K3),
            other => Err(HwError::InvalidParams(format!(
                "unknown hardware key_id '{other}' (expected k1, k2, or k3)"
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::K1 => "k1",
            Self::K2 => "k2",
            Self::K3 => "k3",
        }
    }

    #[must_use]
    pub const fn bit(self) -> u8 {
        match self {
            Self::K1 => 1 << 0,
            Self::K2 => 1 << 1,
            Self::K3 => 1 << 2,
        }
    }

    #[must_use]
    pub const fn from_index(idx: u8) -> Option<Self> {
        match idx {
            0 => Some(Self::K1),
            1 => Some(Self::K2),
            2 => Some(Self::K3),
            _ => None,
        }
    }

    #[must_use]
    pub const fn index(self) -> u8 {
        match self {
            Self::K1 => 0,
            Self::K2 => 1,
            Self::K3 => 2,
        }
    }
}

/// Decoded Raw HID `0xFF60` key report emitted by `OwO Pad` firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadKeyReport {
    pub key: PadKey,
    pub pressed: bool,
    pub firmware_fallback_active: bool,
}

/// Canonical `hw.input.key` event emitted through `owod` `events.emit`.
///
/// Host-connected gesture classification belongs to OwO Macros `GestureEngine`.
/// The broker emits raw edges only; `chord` stays `None` for payload compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PadKeyEvent {
    pub key_id: String,
    pub pressed: bool,
    pub active_keys: Vec<String>,
    pub chord: Option<Vec<String>>,
    pub timestamp_ms: u64,
    pub source: String,
}

/// Encodes a 64-byte Raw HID `0xFF60` Host->Pad heartbeat frame.
#[must_use]
pub fn encode_pad_heartbeat_report(seq: u32, interval_ms: u16) -> [u8; RAW_HID_REPORT_LEN] {
    let mut report = [0u8; RAW_HID_REPORT_LEN];
    report[0] = RAW_HID_MAGIC[0];
    report[1] = RAW_HID_MAGIC[1];
    report[2] = RAW_HID_OP_HEARTBEAT;
    report[3] = (RAW_HID_USAGE_PAGE >> 8) as u8;
    report[4] = (RAW_HID_USAGE_PAGE & 0xFF) as u8;
    report[5..9].copy_from_slice(&seq.to_le_bytes());
    report[9..11].copy_from_slice(&interval_ms.to_le_bytes());
    report
}

/// Encodes a 64-byte Raw HID `0xFF60` Pad->Host key report.
#[must_use]
pub fn encode_pad_key_report(
    key: PadKey,
    pressed: bool,
    key_mask: u8,
    firmware_fallback_active: bool,
) -> [u8; RAW_HID_REPORT_LEN] {
    let mut report = [0u8; RAW_HID_REPORT_LEN];
    report[0] = RAW_HID_MAGIC[0];
    report[1] = RAW_HID_MAGIC[1];
    report[2] = RAW_HID_OP_KEY_EVENT;
    report[3] = key.index();
    report[4] = u8::from(pressed);
    report[5] = key_mask & 0x07;
    report[6] = u8::from(firmware_fallback_active);
    report
}

/// Decodes and validates a 64-byte Raw HID `0xFF60` Pad->Host key report.
pub fn decode_pad_key_report(report: &[u8; RAW_HID_REPORT_LEN]) -> Result<PadKeyReport, HwError> {
    if report[0] != RAW_HID_MAGIC[0] || report[1] != RAW_HID_MAGIC[1] {
        return Err(HwError::InvalidParams(
            "invalid OwO Pad Raw HID magic bytes".into(),
        ));
    }
    if report[2] != RAW_HID_OP_KEY_EVENT {
        return Err(HwError::InvalidParams(format!(
            "unexpected OwO Pad Raw HID opcode 0x{:02X}",
            report[2]
        )));
    }
    let key = PadKey::from_index(report[3]).ok_or_else(|| {
        HwError::InvalidParams(format!("invalid OwO Pad key index {}", report[3]))
    })?;
    let pressed = match report[4] {
        0 => false,
        1 => true,
        other => {
            return Err(HwError::InvalidParams(format!(
                "invalid OwO Pad pressed flag {other}"
            )));
        }
    };
    Ok(PadKeyReport {
        key,
        pressed,
        firmware_fallback_active: report[6] != 0,
    })
}

/// Animation mode for `OwO Pad` Raw HID `0xFF60` RGB LED commands (`hw.led`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedMode {
    #[default]
    Solid,
    Pulse,
    Blink,
    Off,
}

impl LedMode {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Solid => 0,
            Self::Pulse => 1,
            Self::Blink => 2,
            Self::Off => 3,
        }
    }

    pub fn from_u8(raw: u8) -> Result<Self, HwError> {
        match raw {
            0 => Ok(Self::Solid),
            1 => Ok(Self::Pulse),
            2 => Ok(Self::Blink),
            3 => Ok(Self::Off),
            other => Err(HwError::InvalidParams(format!(
                "unknown OwO Pad LED mode 0x{other:02X}"
            ))),
        }
    }
}

/// Validated Host->Pad RGB LED command encoded in a 64-byte Raw HID `0xFF60` report (`hw.led`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedCommand {
    pub mask: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
    pub mode: LedMode,
}

impl LedCommand {
    /// Validates the LED target bitmask fail-closed (`0x01..=0x07`).
    pub fn validate(&self) -> Result<(), HwError> {
        if self.mask == 0 || (self.mask & !PAD_LED_MASK_ALL) != 0 {
            return Err(HwError::InvalidParams(format!(
                "hw.led mask 0x{:02X} outside valid 0x01..=0x{:02X}",
                self.mask, PAD_LED_MASK_ALL
            )));
        }
        Ok(())
    }
}

/// Snapshot of a single addressable `OwO Pad` LED slot exposed via `hw.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedSlotState {
    pub index: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
    pub mode: LedMode,
}

impl LedSlotState {
    #[must_use]
    pub const fn off(index: u8) -> Self {
        Self {
            index,
            r: 0,
            g: 0,
            b: 0,
            brightness: 0,
            mode: LedMode::Off,
        }
    }
}

/// Encodes a validated 64-byte Raw HID `0xFF60` Host->Pad RGB LED frame.
pub fn encode_pad_led_report(cmd: &LedCommand) -> Result<[u8; RAW_HID_REPORT_LEN], HwError> {
    cmd.validate()?;
    let mut report = [0u8; RAW_HID_REPORT_LEN];
    report[0] = RAW_HID_MAGIC[0];
    report[1] = RAW_HID_MAGIC[1];
    report[2] = RAW_HID_OP_LED;
    report[3] = cmd.mask;
    report[4] = cmd.r;
    report[5] = cmd.g;
    report[6] = cmd.b;
    report[7] = cmd.brightness;
    report[8] = cmd.mode.as_u8();
    Ok(report)
}

/// Decodes and validates a 64-byte Raw HID `0xFF60` Host->Pad RGB LED frame.
pub fn decode_pad_led_report(report: &[u8; RAW_HID_REPORT_LEN]) -> Result<LedCommand, HwError> {
    if report[0] != RAW_HID_MAGIC[0] || report[1] != RAW_HID_MAGIC[1] {
        return Err(HwError::InvalidParams(
            "invalid OwO Pad Raw HID magic bytes".into(),
        ));
    }
    if report[2] != RAW_HID_OP_LED {
        return Err(HwError::InvalidParams(format!(
            "unexpected OwO Pad Raw HID LED opcode 0x{:02X}",
            report[2]
        )));
    }
    let cmd = LedCommand {
        mask: report[3],
        r: report[4],
        g: report[5],
        b: report[6],
        brightness: report[7],
        mode: LedMode::from_u8(report[8])?,
    };
    cmd.validate()?;
    Ok(cmd)
}

/// Transport abstraction behind Adapter 1 (Real USB HID `0xFF60`) and Virtual `OwO Pad`.
pub trait PadTransport: Send {
    fn adapter_name(&self) -> &str;
    fn is_connected(&self) -> bool;
    /// Polls underlying transport attach/detach state non-blockingly before heartbeats or reads.
    fn poll_connection(&mut self) {}
    fn write_heartbeat(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError>;
    /// Sends a 64-byte Raw HID `0xFF60` LED report to `OwO Pad`.
    fn write_led_report(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        self.write_heartbeat(report)
    }
    fn read_report(&mut self) -> Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError>;
    fn inject_key_report(&mut self, _report: [u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        Err(HwError::Forbidden(
            "inject_key_report is only supported on virtual pad transports".into(),
        ))
    }
    /// Returns `true` when TCC reports granted yet `IOHIDManagerOpen` still returns
    /// `kIOReturnNotPermitted`, meaning macOS requires restarting the daemon.
    fn requires_restart(&self) -> bool {
        false
    }
    /// Re-attempts opening the underlying HID manager after permission grant.
    fn try_reopen(&mut self) -> Result<(), HidOpenError> {
        Ok(())
    }
    /// Attaches (or detaches) an [`FdPollerWaker`] driven by OS HID hotplug notifications
    /// (`IOKit` `IONotificationPort` for `"IOHIDDevice"` on macOS) for `0 Hz` idle waits.
    fn set_hotplug_waker(&mut self, _waker: Option<FdPollerWaker>) {}
    /// Returns `true` when OS hotplug notifications are active (no periodic HID probe needed).
    fn uses_hotplug_notifications(&self) -> bool {
        false
    }
}

fn enqueue_hid_report(queue: &mut VecDeque<[u8; RAW_HID_REPORT_LEN]>, raw: &[u8]) -> bool {
    let Some(report) = RealUsbPadTransport::normalize_input_report(raw) else {
        return false;
    };
    if queue.len() >= MAX_HID_REPORT_QUEUE {
        let _ = queue.pop_front();
    }
    queue.push_back(report);
    true
}

type HidOpener =
    Box<dyn FnMut(u16, u16) -> Result<Box<dyn HidManagerSession>, HidOpenError> + Send>;

fn default_hid_opener() -> HidOpener {
    Box::new(|vid, usage_page| {
        #[cfg(target_os = "macos")]
        {
            macos_iokit::MacOsHidManager::open(vid, usage_page)
                .map(|mgr| Box::new(mgr) as Box<dyn HidManagerSession>)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (vid, usage_page);
            Err(HidOpenError::OpenFailed { io_return: -1 })
        }
    })
}

/// Adapter 1 real macOS IOKit `IOHIDManager` USB HID transport for `OwO Pad`
/// (`VID 0x1209`, Usage Page `0xFF60`).
///
/// Checks macOS Input Monitoring TCC state before opening, preserves `kIOReturnNotPermitted`
/// as [`HidOpenError::InputMonitoringDenied`], and supports live [`Self::try_reopen`] after grant.
pub struct RealUsbPadTransport {
    hid: Option<Box<dyn HidManagerSession>>,
    permissions: Arc<dyn PermissionBackend>,
    opener: HidOpener,
    last_open_error: Option<HidOpenError>,
    requires_restart: bool,
    hid_dirty: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    hotplug_watcher: Option<macos_iokit::IoServiceHotplugWatcher>,
}

impl std::fmt::Debug for RealUsbPadTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealUsbPadTransport")
            .field("hid_open", &self.hid.is_some())
            .field("connected", &self.is_connected())
            .field("last_open_error", &self.last_open_error)
            .field("requires_restart", &self.requires_restart)
            .finish()
    }
}

impl Default for RealUsbPadTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl RealUsbPadTransport {
    /// Creates an Adapter 1 `OwO Pad` transport using the system macOS TCC permission backend.
    #[must_use]
    pub fn new() -> Self {
        Self::with_permissions(Arc::new(SystemPermissionBackend))
    }

    /// Creates an Adapter 1 `OwO Pad` transport with a shared [`PermissionBackend`].
    #[must_use]
    pub(crate) fn with_permissions(permissions: Arc<dyn PermissionBackend>) -> Self {
        Self::with_backend(permissions, default_hid_opener())
    }

    /// Creates an Adapter 1 `OwO Pad` transport with injectable [`PermissionBackend`] and HID
    /// opener seam so tests never touch real macOS TCC or physical USB hardware.
    #[must_use]
    pub fn with_backend<F>(permissions: Arc<dyn PermissionBackend>, opener: F) -> Self
    where
        F: FnMut(u16, u16) -> Result<Box<dyn HidManagerSession>, HidOpenError> + Send + 'static,
    {
        let mut transport = Self {
            hid: None,
            permissions,
            opener: Box::new(opener),
            last_open_error: None,
            requires_restart: false,
            hid_dirty: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            hotplug_watcher: None,
        };
        let _ = transport.try_reopen();
        transport
    }

    /// Returns the most recent typed HID open error, if the HID manager is not open.
    #[must_use]
    pub const fn open_error(&self) -> Option<HidOpenError> {
        self.last_open_error
    }

    /// Returns `true` when the HID manager opened cleanly.
    #[must_use]
    pub fn is_hid_open(&self) -> bool {
        self.hid.is_some()
    }

    /// Returns `true` when TCC reports `Granted` yet `IOHIDManagerOpen` still returned
    /// `kIOReturnNotPermitted`, requiring a daemon restart to pick up the new TCC grant.
    #[must_use]
    pub const fn requires_restart(&self) -> bool {
        self.requires_restart
    }

    /// Checks Input Monitoring permission and attempts to open `IOHIDManager` when granted.
    pub fn try_reopen(&mut self) -> Result<(), HidOpenError> {
        if self.hid.is_some() {
            self.last_open_error = None;
            self.requires_restart = false;
            return Ok(());
        }
        match self.permissions.check_input_monitoring() {
            PermissionStatus::Denied => {
                self.last_open_error = Some(HidOpenError::InputMonitoringDenied);
                self.requires_restart = false;
                Err(HidOpenError::InputMonitoringDenied)
            }
            PermissionStatus::NotDetermined => {
                self.last_open_error = Some(HidOpenError::InputMonitoringNotDetermined);
                self.requires_restart = false;
                Err(HidOpenError::InputMonitoringNotDetermined)
            }
            PermissionStatus::Granted => match (self.opener)(USB_VID_OWO_PAD, RAW_HID_USAGE_PAGE) {
                Ok(session) => {
                    self.hid = Some(session);
                    self.last_open_error = None;
                    self.requires_restart = false;
                    Ok(())
                }
                Err(HidOpenError::InputMonitoringDenied) => {
                    self.last_open_error = Some(HidOpenError::InputMonitoringDenied);
                    self.requires_restart = true;
                    Err(HidOpenError::InputMonitoringDenied)
                }
                Err(other) => {
                    self.last_open_error = Some(other);
                    self.requires_restart = false;
                    Err(other)
                }
            },
        }
    }

    /// Normalizes a raw HID input report buffer into a canonical 64-byte Raw HID `0xFF60` frame.
    ///
    /// Accepts exact 64-byte payloads and 65-byte payloads with a leading `0x00` report ID byte.
    #[must_use]
    pub fn normalize_input_report(raw: &[u8]) -> Option<[u8; RAW_HID_REPORT_LEN]> {
        let payload = if raw.len() == RAW_HID_REPORT_LEN {
            raw
        } else if raw.len() == RAW_HID_REPORT_LEN + 1 && raw[0] == 0 {
            &raw[1..]
        } else {
            return None;
        };
        let mut out = [0u8; RAW_HID_REPORT_LEN];
        out.copy_from_slice(payload);
        Some(out)
    }
}

impl PadTransport for RealUsbPadTransport {
    fn adapter_name(&self) -> &str {
        "real-usb-hid-0xff60"
    }

    fn is_connected(&self) -> bool {
        self.hid
            .as_deref()
            .is_some_and(HidManagerSession::is_connected)
    }

    fn poll_connection(&mut self) {
        let _ = self.hid_dirty.swap(false, Ordering::AcqRel);
        if let Some(ref mut hid) = self.hid {
            hid.pump();
        }
    }

    fn set_hotplug_waker(&mut self, waker: Option<FdPollerWaker>) {
        #[cfg(target_os = "macos")]
        {
            self.hotplug_watcher = None;
            if let Some(w) = waker {
                self.hotplug_watcher = macos_iokit::IoServiceHotplugWatcher::start(
                    c"IOHIDDevice",
                    c"dev.owo.hw-broker.hid-notify",
                    w,
                    Arc::clone(&self.hid_dirty),
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = waker;
        }
    }

    fn uses_hotplug_notifications(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.hotplug_watcher.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn write_heartbeat(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if let Some(ref mut hid) = self.hid {
            return hid.write_output_report(report);
        }
        let msg = match self.last_open_error {
            Some(err) => {
                format!("physical OwO Pad (VID 0x1209, usage_page 0xFF60) unavailable: {err}")
            }
            None => "physical OwO Pad (VID 0x1209, usage_page 0xFF60) is not attached".to_owned(),
        };
        Err(HwError::DeviceOffline(msg))
    }

    fn read_report(&mut self) -> Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError> {
        if let Some(ref mut hid) = self.hid {
            return Ok(hid.read_report());
        }
        Ok(None)
    }

    fn requires_restart(&self) -> bool {
        self.requires_restart
    }

    fn try_reopen(&mut self) -> Result<(), HidOpenError> {
        Self::try_reopen(self)
    }
}

/// Virtual `OwO Pad` transport used by `--virtual-pad` and `hw.inject` / live simulator tests.
#[derive(Debug)]
pub struct VirtualPadTransport {
    connected: bool,
    inbound_reports: VecDeque<[u8; RAW_HID_REPORT_LEN]>,
    adapter_label: String,
}

impl VirtualPadTransport {
    #[must_use]
    pub fn new(adapter_label: impl Into<String>) -> Self {
        Self {
            connected: true,
            inbound_reports: VecDeque::new(),
            adapter_label: adapter_label.into(),
        }
    }
}

impl PadTransport for VirtualPadTransport {
    fn adapter_name(&self) -> &str {
        &self.adapter_label
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn write_heartbeat(&mut self, _report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Pad is disconnected".into(),
            ));
        }
        Ok(())
    }

    fn write_led_report(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Pad is disconnected".into(),
            ));
        }
        let _ = decode_pad_led_report(report)?;
        Ok(())
    }

    fn read_report(&mut self) -> Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError> {
        if !self.connected {
            return Ok(None);
        }
        Ok(self.inbound_reports.pop_front())
    }

    fn inject_key_report(&mut self, report: [u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Pad is disconnected".into(),
            ));
        }
        self.inbound_reports.push_back(report);
        Ok(())
    }
}

/// Independent `OwO Pad` actor running Raw HID `0xFF60` heartbeat + raw key-edge state.
pub struct PadActor {
    transport: Box<dyn PadTransport>,
    heartbeat_seq: u32,
    last_heartbeat_sent_ms: Option<u64>,
    pressed_mask: u8,
    firmware_fallback_expected: bool,
    events_emitted: u64,
    led_states: [LedSlotState; 3],
}

impl PadActor {
    #[must_use]
    pub fn new(transport: Box<dyn PadTransport>) -> Self {
        Self {
            transport,
            heartbeat_seq: 0,
            last_heartbeat_sent_ms: None,
            pressed_mask: 0,
            firmware_fallback_expected: false,
            events_emitted: 0,
            led_states: [
                LedSlotState::off(0),
                LedSlotState::off(1),
                LedSlotState::off(2),
            ],
        }
    }

    #[must_use]
    pub fn led_states(&self) -> &[LedSlotState; 3] {
        &self.led_states
    }

    /// Validates and updates pad LED state, transmitting a Raw HID `0xFF60` report when connected.
    ///
    /// Returns `Ok(true)` when the report was transmitted to an attached pad, or `Ok(false)` when
    /// running offline (virtual LED state is still recorded for deterministic inspection).
    pub fn send_led(&mut self, cmd: LedCommand) -> Result<bool, HwError> {
        let report = encode_pad_led_report(&cmd)?;
        for (idx, slot) in self.led_states.iter_mut().enumerate() {
            if (cmd.mask & (1u8 << idx)) != 0 {
                slot.r = cmd.r;
                slot.g = cmd.g;
                slot.b = cmd.b;
                slot.brightness = cmd.brightness;
                slot.mode = cmd.mode;
            }
        }
        self.transport.poll_connection();
        if !self.transport.is_connected() {
            return Ok(false);
        }
        match self.transport.write_led_report(&report) {
            Ok(()) => Ok(true),
            Err(HwError::DeviceOffline(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    #[must_use]
    pub fn adapter_name(&self) -> &str {
        self.transport.adapter_name()
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    #[must_use]
    pub fn requires_restart(&self) -> bool {
        self.transport.requires_restart()
    }

    pub fn try_reopen(&mut self) -> Result<(), HidOpenError> {
        self.transport.try_reopen()
    }

    /// Wires an [`FdPollerWaker`] into the underlying pad transport's OS hotplug notification port.
    pub fn set_hotplug_waker(&mut self, waker: Option<FdPollerWaker>) {
        self.transport.set_hotplug_waker(waker);
    }

    /// Returns `true` when OS hotplug notifications replace periodic HID polling while idle.
    #[must_use]
    pub fn uses_hotplug_notifications(&self) -> bool {
        self.transport.uses_hotplug_notifications()
    }

    #[must_use]
    pub const fn heartbeat_seq(&self) -> u32 {
        self.heartbeat_seq
    }

    #[must_use]
    pub const fn firmware_fallback_expected(&self) -> bool {
        self.firmware_fallback_expected
    }

    #[must_use]
    pub const fn events_emitted(&self) -> u64 {
        self.events_emitted
    }

    /// Evaluates whether the broker heartbeat has stalled past [`PAD_HEARTBEAT_TIMEOUT_MS`],
    /// meaning standalone `OwO Pad` firmware will automatically fall back to standard USB HID
    /// keyboard mode.
    #[must_use]
    pub fn is_heartbeat_timed_out(&self, now_mono_ms: u64) -> bool {
        match self.last_heartbeat_sent_ms {
            Some(last) => now_mono_ms.saturating_sub(last) >= PAD_HEARTBEAT_TIMEOUT_MS,
            None => true,
        }
    }

    /// Sends a Raw HID `0xFF60` heartbeat if connected and due (`>= 500 ms` since last beat),
    /// or marks `firmware_fallback_expected = true` whenever the pad is disconnected.
    pub fn tick_heartbeat(&mut self, now_mono_ms: u64) -> Result<bool, HwError> {
        self.transport.poll_connection();
        if !self.transport.is_connected() {
            self.firmware_fallback_expected = true;
            return Ok(false);
        }
        let due = match self.last_heartbeat_sent_ms {
            None => true,
            Some(last) => now_mono_ms.saturating_sub(last) >= PAD_HEARTBEAT_INTERVAL_MS,
        };
        if !due {
            return Ok(false);
        }
        self.heartbeat_seq = self.heartbeat_seq.wrapping_add(1).max(1);
        let report =
            encode_pad_heartbeat_report(self.heartbeat_seq, PAD_HEARTBEAT_INTERVAL_MS as u16);
        match self.transport.write_heartbeat(&report) {
            Ok(()) => {
                self.last_heartbeat_sent_ms = Some(now_mono_ms);
                self.firmware_fallback_expected = false;
                Ok(true)
            }
            Err(err) => {
                if self.is_heartbeat_timed_out(now_mono_ms) {
                    self.firmware_fallback_expected = true;
                }
                Err(err)
            }
        }
    }

    /// Injects a synthetic key press/release into a virtual pad transport using canonical
    /// Raw HID `0xFF60` framing so virtual input exercises the exact report decoder.
    pub fn inject_key(&mut self, key: PadKey, pressed: bool) -> Result<(), HwError> {
        let next_mask = if pressed {
            self.pressed_mask | key.bit()
        } else {
            self.pressed_mask & !key.bit()
        };
        let report = encode_pad_key_report(key, pressed, next_mask, false);
        self.transport.inject_key_report(report)
    }

    /// Drains all pending Raw HID `0xFF60` key reports from the pad transport and converts them
    /// into canonical raw-edge [`PadKeyEvent`]s. Chord/tap/hold classification is owned by
    /// OwO Macros `GestureEngine`.
    pub fn poll_events(&mut self, now_mono_ms: u64) -> Result<Vec<PadKeyEvent>, HwError> {
        let mut events = Vec::new();
        while let Some(report) = self.transport.read_report()? {
            let decoded = decode_pad_key_report(&report)?;
            if decoded.pressed {
                self.pressed_mask |= decoded.key.bit();
            } else {
                self.pressed_mask &= !decoded.key.bit();
            }
            self.firmware_fallback_expected = decoded.firmware_fallback_active;

            let active_keys = mask_to_key_names(self.pressed_mask);
            self.events_emitted = self.events_emitted.saturating_add(1);
            events.push(PadKeyEvent {
                key_id: decoded.key.as_str().to_owned(),
                pressed: decoded.pressed,
                active_keys,
                chord: None,
                timestamp_ms: now_mono_ms,
                source: self.transport.adapter_name().to_owned(),
            });
        }
        Ok(events)
    }
}

fn mask_to_key_names(mask: u8) -> Vec<String> {
    let mut out = Vec::with_capacity(3);
    for key in [PadKey::K1, PadKey::K2, PadKey::K3] {
        if (mask & key.bit()) != 0 {
            out.push(key.as_str().to_owned());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Actor 2: `OwO Terminal` (`VID 0x303A`, `250 ms` settle, `< 2 KB` COBS @ 30–60 fps)
// ---------------------------------------------------------------------------

/// Transport abstraction behind Adapter 1 (Real USB CDC `VID 0x303A`) and Virtual Terminal.
pub trait TerminalTransport: Send {
    fn adapter_name(&self) -> &str;
    fn is_connected(&self) -> bool;
    /// Polls transport connection health or probes for newly attached USB CDC hardware.
    fn poll_connection(&mut self, _now_mono_ms: u64) {}
    /// Attaches (or detaches) an [`FdPollerWaker`] driven by OS USB hotplug notifications
    /// (`IOKit` `IONotificationPort` for `"IOSerialBSDClient"` on macOS) for `0 Hz` idle waits.
    fn set_hotplug_waker(&mut self, _waker: Option<FdPollerWaker>) {}
    /// Returns `true` when OS hotplug notifications are active (no periodic USB scan needed).
    fn uses_hotplug_notifications(&self) -> bool {
        false
    }
    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError>;
    /// Snapshot of a stateful virtual terminal, or `None` for real USB transports.
    fn inspect_virtual(&self) -> Option<VirtualTerminalSnapshot> {
        None
    }
    /// Test/sim hook to drop or restore a virtual terminal connection.
    fn set_virtual_connected(&mut self, _connected: bool) {}
}

/// Observable state of [`VirtualTerminalTransport`] for tests and Control replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualTerminalSnapshot {
    /// BLAKE3 hex digests currently resident in the virtual PSRAM cache.
    pub psram_digests: Vec<String>,
    /// `true` while a tone or cue is considered in-flight.
    pub audio_active: bool,
    /// `true` after `OP_AUDIO_SET_MUTE(muted=1)`.
    pub audio_muted: bool,
    /// Last opcode accepted by the virtual terminal.
    pub last_opcode: Option<u8>,
    /// RGB565 pixel at `(10, 12)` after the last successful blit, if any.
    pub sample_pixel: Option<u16>,
}

/// Returns `true` when `errno` signals a USB CDC serial disconnect/hangup.
const fn is_cdc_disconnect_errno(errno: Option<i32>) -> bool {
    matches!(
        errno,
        Some(libc::ENXIO | libc::EIO | libc::ENODEV | libc::EBADF | libc::EPIPE | libc::ECONNRESET)
    )
}

/// Real macOS POSIX USB CDC transport for `OwO Terminal` (`VID 0x303A`, `/dev/cu.usbmodem*`).
///
/// Discovers `/dev/cu.usbmodem*` callout devices filtered to IOKit `idVendor == 0x303A`,
/// auto-opens them on startup and IOKit `IONotificationPort` hotplug callbacks (`0 Hz` idle),
/// and degrades cleanly when absent.
pub struct RealUsbTerminalTransport {
    device_path: Option<PathBuf>,
    fd: Option<OwnedFd>,
    last_probe_mono_ms: Option<u64>,
    serial_dirty: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    hotplug_watcher: Option<macos_iokit::IoServiceHotplugWatcher>,
}

impl fmt::Debug for RealUsbTerminalTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RealUsbTerminalTransport")
            .field("device_path", &self.device_path)
            .field("connected", &self.fd.is_some())
            .field("hotplug_active", &self.uses_hotplug_notifications())
            .finish()
    }
}

impl Default for RealUsbTerminalTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl RealUsbTerminalTransport {
    /// Creates an Adapter 1 `OwO Terminal` transport and immediately probes IOKit for a matching
    /// `VID 0x303A` `/dev/cu.usbmodem*` endpoint without touching unrelated serial devices.
    #[must_use]
    pub fn new() -> Self {
        let mut transport = Self {
            device_path: None,
            fd: None,
            last_probe_mono_ms: None,
            serial_dirty: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            hotplug_watcher: None,
        };
        let _ = transport.probe_and_open();
        transport
    }

    /// Returns `true` iff `path` is a macOS `/dev/cu.usbmodem*` callout device path.
    #[must_use]
    pub fn is_usbmodem_callout_path(path: &Path) -> bool {
        path.parent() == Some(Path::new("/dev"))
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("cu.usbmodem"))
    }

    /// Scans `/dev` for macOS USB CDC serial endpoints (`cu.usbmodem*`) without opening them.
    #[must_use]
    pub fn discover_usbmodem_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev") {
            for entry in entries.flatten() {
                let path = entry.path();
                if Self::is_usbmodem_callout_path(&path) {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        paths
    }

    /// Queries macOS IOKit `IOSerialBSDClient` entries whose ancestor USB device matches `vid`
    /// (`idVendor == vid`) and whose `IOCalloutDevice` is a `/dev/cu.usbmodem*` path.
    #[must_use]
    pub fn discover_vid_usbmodem_paths(vid: u16) -> Vec<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            macos_iokit::discover_serial_callout_paths_for_vid(vid)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = vid;
            Vec::new()
        }
    }

    /// Probes IOKit for `VID 0x303A` `/dev/cu.usbmodem*` endpoints and opens the first available
    /// TTY if not already connected.
    pub fn probe_and_open(&mut self) -> bool {
        self.probe_and_open_with(|| Self::discover_vid_usbmodem_paths(USB_VID_OWO_TERMINAL))
    }

    /// Probes candidate serial paths from `discover` and opens the first valid TTY.
    pub fn probe_and_open_with<F>(&mut self, discover: F) -> bool
    where
        F: FnOnce() -> Vec<PathBuf>,
    {
        if self.fd.is_some() {
            return true;
        }
        for path in discover() {
            if self.open_serial_path(&path).is_ok() {
                return true;
            }
        }
        false
    }

    /// Closes any open serial file descriptor and clears the tracked device path.
    pub fn disconnect(&mut self) {
        self.fd = None;
        self.device_path = None;
    }

    /// Opens a USB CDC serial TTY with `O_RDWR | O_NOCTTY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC`
    /// and validates raw `termios` 8N1 (`CLOCAL | CREAD`, `B115200`) setup.
    pub fn open_serial_path(&mut self, path: &Path) -> Result<(), HwError> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| HwError::InvalidParams("serial device path contains NUL byte".into()))?;
        // SAFETY: `c_path` is NUL-terminated; `O_NOFOLLOW` prevents symlink traversal.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR
                    | libc::O_NOCTTY
                    | libc::O_NONBLOCK
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd >= 0` is newly opened and exclusively owned by `OwnedFd`.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `owned` is open and `tio` is writable; fails closed if not a TTY.
        if unsafe { libc::tcgetattr(owned.as_raw_fd(), &raw mut tio) } != 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        // SAFETY: Configures raw 8N1 mode + CLOCAL/CREAD + 115200 baud on stack `termios`.
        unsafe {
            libc::cfmakeraw(&raw mut tio);
            tio.c_cflag |= libc::CLOCAL | libc::CREAD;
            let _ = libc::cfsetspeed(&raw mut tio, libc::B115200);
            if libc::tcsetattr(owned.as_raw_fd(), libc::TCSANOW, &raw const tio) != 0 {
                return Err(HwError::Io(io::Error::last_os_error()));
            }
        }
        self.device_path = Some(path.to_path_buf());
        self.fd = Some(owned);
        Ok(())
    }

    #[must_use]
    pub fn device_path(&self) -> Option<&Path> {
        self.device_path.as_deref()
    }
}

impl TerminalTransport for RealUsbTerminalTransport {
    fn adapter_name(&self) -> &str {
        "real-usb-cdc-0x303a"
    }

    fn is_connected(&self) -> bool {
        self.fd.is_some()
    }

    fn poll_connection(&mut self, now_mono_ms: u64) {
        if let Some(ref fd) = self.fd {
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid 1-element `pollfd` array; timeout `0` is non-blocking.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
            let hung_up =
                rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
            let mut tio: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `tcgetattr` probes live TTY health (`ENXIO`/`EIO` on USB CDC unplug).
            let tty_gone = unsafe { libc::tcgetattr(fd.as_raw_fd(), &raw mut tio) } != 0
                && is_cdc_disconnect_errno(io::Error::last_os_error().raw_os_error());
            if hung_up || tty_gone {
                self.disconnect();
            }
        }
        if self.fd.is_none() {
            if self.uses_hotplug_notifications() {
                // Event-driven via IOKit `IONotificationPort` (`0 Hz` idle scan).
                if self.serial_dirty.swap(false, Ordering::AcqRel) {
                    self.last_probe_mono_ms = Some(now_mono_ms);
                    let _ = self.probe_and_open();
                }
            } else {
                let probe_due = self.last_probe_mono_ms.is_none_or(|prev| {
                    now_mono_ms.saturating_sub(prev) >= USB_CDC_PROBE_INTERVAL_MS
                });
                if probe_due {
                    self.last_probe_mono_ms = Some(now_mono_ms);
                    let _ = self.probe_and_open();
                }
            }
        } else {
            let _ = self.serial_dirty.swap(false, Ordering::AcqRel);
        }
    }

    fn set_hotplug_waker(&mut self, waker: Option<FdPollerWaker>) {
        #[cfg(target_os = "macos")]
        {
            self.hotplug_watcher = None;
            if let Some(w) = waker {
                // Probe once on attach if disconnected so devices plugged in during startup/reconnect
                // are not missed before the first hotplug notification.
                if self.fd.is_none() {
                    self.serial_dirty.store(true, Ordering::Release);
                }
                self.hotplug_watcher = macos_iokit::IoServiceHotplugWatcher::start(
                    c"IOSerialBSDClient",
                    c"dev.owo.hw-broker.serial-notify",
                    w,
                    Arc::clone(&self.serial_dirty),
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = waker;
        }
    }

    fn uses_hotplug_notifications(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.hotplug_watcher.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        if packet.len() >= MAX_COBS_PACKET_BYTES {
            return Err(HwError::PacketTooLarge {
                actual: packet.len(),
                limit: MAX_COBS_PACKET_BYTES - 1,
            });
        }
        let Some(raw_fd) = self.fd.as_ref().map(AsRawFd::as_raw_fd) else {
            return Err(HwError::DeviceOffline(
                "physical OwO Terminal (VID 0x303A) is not attached".into(),
            ));
        };
        let mut written = 0usize;
        let mut eagain_retries = 0usize;
        while written < packet.len() {
            // SAFETY: `raw_fd` is owned by `self.fd` for this call and `packet[written..]` is readable.
            let rc = unsafe {
                libc::write(
                    raw_fd,
                    packet[written..].as_ptr().cast::<libc::c_void>(),
                    packet.len() - written,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock
                    && eagain_retries < MAX_CDC_EAGAIN_RETRIES
                {
                    eagain_retries += 1;
                    let ready =
                        wait_ready(raw_fd, PollInterest::Writable, Duration::from_millis(50))?;
                    if ready.hangup {
                        self.disconnect();
                        return Err(HwError::DeviceOffline(
                            "physical OwO Terminal (VID 0x303A) disconnected during write".into(),
                        ));
                    }
                    if ready.writable {
                        continue;
                    }
                }
                if is_cdc_disconnect_errno(err.raw_os_error()) {
                    self.disconnect();
                    return Err(HwError::DeviceOffline(format!(
                        "physical OwO Terminal (VID 0x303A) disconnected: {err}"
                    )));
                }
                return Err(HwError::Io(err));
            }
            if rc == 0 {
                return Err(HwError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write to OwO Terminal USB CDC",
                )));
            }
            written += rc as usize;
        }
        Ok(())
    }
}

/// In-progress chunked PSRAM upload on the virtual terminal.
#[derive(Debug)]
struct VirtualAssetStaging {
    digest: [u8; BLAKE3_OUT_LEN],
    width: u16,
    height: u16,
    bytes: Vec<u8>,
}

/// Virtual `OwO Terminal` transport that tracks PSRAM residency, blit pixels, and audio mute.
#[derive(Debug)]
pub struct VirtualTerminalTransport {
    connected: bool,
    adapter_label: String,
    assets: HashMap<String, (u16, u16, Vec<u16>)>,
    staging: Option<VirtualAssetStaging>,
    pixels: Vec<u16>,
    audio_active: bool,
    audio_muted: bool,
    last_opcode: Option<u8>,
}

impl VirtualTerminalTransport {
    #[must_use]
    pub fn new(adapter_label: impl Into<String>) -> Self {
        let pixel_count = (DISPLAY_WIDTH as usize).saturating_mul(DISPLAY_HEIGHT as usize);
        Self {
            connected: true,
            adapter_label: adapter_label.into(),
            assets: HashMap::new(),
            staging: None,
            pixels: vec![0; pixel_count],
            audio_active: false,
            audio_muted: false,
            last_opcode: None,
        }
    }

    fn reset_session_state(&mut self) {
        self.assets.clear();
        self.staging = None;
        self.pixels.fill(0);
        self.audio_active = false;
        self.audio_muted = false;
        self.last_opcode = None;
    }

    fn pixel_index(x: i16, y: i16) -> Option<usize> {
        if x < 0 || y < 0 {
            return None;
        }
        let xu = u32::try_from(x).ok()?;
        let yu = u32::try_from(y).ok()?;
        if xu >= DISPLAY_WIDTH || yu >= DISPLAY_HEIGHT {
            return None;
        }
        usize::try_from(yu.saturating_mul(DISPLAY_WIDTH).saturating_add(xu)).ok()
    }

    fn apply_draw_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        let cmds = decode_draw_packet_cobs(packet)?;
        for cmd in cmds {
            match cmd {
                DrawCmd::Clear { color_rgb565 } => {
                    self.pixels.fill(color_rgb565);
                }
                DrawCmd::BlitAsset {
                    asset_blake3,
                    x,
                    y,
                    src_x,
                    src_y,
                    width,
                    height,
                } => {
                    let Some((aw, ah, asset_pixels)) = self.assets.get(&asset_blake3) else {
                        return Err(HwError::NotFound(format!(
                            "PSRAM asset '{asset_blake3}' is not cached; upload via hw.asset_upload first"
                        )));
                    };
                    let sx = src_x.unwrap_or(0);
                    let sy = src_y.unwrap_or(0);
                    let req_w = width.unwrap_or(*aw);
                    let req_h = height.unwrap_or(*ah);
                    for row in 0..req_h {
                        for col in 0..req_w {
                            let src_x_px = sx.saturating_add(col);
                            let src_y_px = sy.saturating_add(row);
                            if src_x_px >= *aw || src_y_px >= *ah {
                                continue;
                            }
                            let src_idx = usize::from(src_y_px)
                                .saturating_mul(usize::from(*aw))
                                .saturating_add(usize::from(src_x_px));
                            let Some(&px) = asset_pixels.get(src_idx) else {
                                continue;
                            };
                            let dx = x.saturating_add(i16::try_from(col).unwrap_or(i16::MAX));
                            let dy = y.saturating_add(i16::try_from(row).unwrap_or(i16::MAX));
                            if let Some(dst) = Self::pixel_index(dx, dy) {
                                if let Some(slot) = self.pixels.get_mut(dst) {
                                    *slot = px;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn apply_asset_packet(&mut self, raw: &[u8]) -> Result<(), HwError> {
        match raw[2] {
            OP_ASSET_BEGIN => {
                let mut digest = [0u8; BLAKE3_OUT_LEN];
                digest.copy_from_slice(&raw[3..3 + BLAKE3_OUT_LEN]);
                let width = u16::from_le_bytes([raw[35], raw[36]]);
                let height = u16::from_le_bytes([raw[37], raw[38]]);
                let digest_hex = bytes_to_lower_hex(&digest);
                if self.assets.contains_key(&digest_hex) {
                    self.staging = None;
                    return Ok(());
                }
                let expected = usize::from(width)
                    .checked_mul(usize::from(height))
                    .and_then(|px| px.checked_mul(2))
                    .ok_or_else(|| HwError::InvalidParams("asset begin size overflow".into()))?;
                self.staging = Some(VirtualAssetStaging {
                    digest,
                    width,
                    height,
                    bytes: vec![0; expected],
                });
                Ok(())
            }
            OP_ASSET_CHUNK => {
                let offset = usize::try_from(u32::from_le_bytes([raw[3], raw[4], raw[5], raw[6]]))
                    .map_err(|_| HwError::InvalidParams("asset chunk offset overflow".into()))?;
                let clen = usize::from(u16::from_le_bytes([raw[7], raw[8]]));
                let payload = raw.get(9..9 + clen).ok_or_else(|| {
                    HwError::InvalidParams("asset chunk payload truncated".into())
                })?;
                let staging = self.staging.as_mut().ok_or_else(|| {
                    HwError::InvalidParams("asset chunk without OP_ASSET_BEGIN".into())
                })?;
                let end = offset
                    .checked_add(clen)
                    .ok_or_else(|| HwError::InvalidParams("asset chunk range overflow".into()))?;
                let dest = staging.bytes.get_mut(offset..end).ok_or_else(|| {
                    HwError::InvalidParams("asset chunk exceeds declared asset size".into())
                })?;
                dest.copy_from_slice(payload);
                Ok(())
            }
            OP_ASSET_COMMIT => {
                let mut digest = [0u8; BLAKE3_OUT_LEN];
                digest.copy_from_slice(&raw[3..3 + BLAKE3_OUT_LEN]);
                let staging = self.staging.take().ok_or_else(|| {
                    HwError::InvalidParams("asset commit without OP_ASSET_BEGIN".into())
                })?;
                if staging.digest != digest {
                    return Err(HwError::InvalidParams(
                        "asset commit digest does not match begin digest".into(),
                    ));
                }
                if staging.bytes.len() % 2 != 0 {
                    return Err(HwError::InvalidParams(
                        "asset payload length must be even RGB565 bytes".into(),
                    ));
                }
                let mut pixels = Vec::with_capacity(staging.bytes.len() / 2);
                for pair in staging.bytes.as_chunks::<2>().0 {
                    pixels.push(u16::from_le_bytes(*pair));
                }
                let actual = compute_asset_blake3(staging.width, staging.height, &pixels);
                let expected = bytes_to_lower_hex(&digest);
                if actual != expected {
                    return Err(HwError::InvalidParams(
                        "asset commit BLAKE3 digest mismatch".into(),
                    ));
                }
                self.assets
                    .insert(expected, (staging.width, staging.height, pixels));
                Ok(())
            }
            other => Err(HwError::InvalidParams(format!(
                "unexpected asset opcode 0x{other:02X}"
            ))),
        }
    }
}

impl TerminalTransport for VirtualTerminalTransport {
    fn adapter_name(&self) -> &str {
        &self.adapter_label
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn inspect_virtual(&self) -> Option<VirtualTerminalSnapshot> {
        let mut psram_digests: Vec<String> = self.assets.keys().cloned().collect();
        psram_digests.sort();
        Some(VirtualTerminalSnapshot {
            psram_digests,
            audio_active: self.audio_active,
            audio_muted: self.audio_muted,
            last_opcode: self.last_opcode,
            sample_pixel: Self::pixel_index(10, 12).and_then(|idx| self.pixels.get(idx).copied()),
        })
    }

    fn set_virtual_connected(&mut self, connected: bool) {
        if self.connected && !connected {
            self.reset_session_state();
        }
        self.connected = connected;
    }

    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Terminal is disconnected".into(),
            ));
        }
        validate_terminal_packet_cobs(packet)?;
        let opcode = terminal_packet_opcode(packet)?;
        match opcode {
            OP_TONE | OP_AUDIO_PLAY_TONE | OP_AUDIO_PLAY_CUE => {
                if !self.audio_muted {
                    self.audio_active = true;
                }
            }
            OP_AUDIO_STOP => {
                self.audio_active = false;
            }
            OP_AUDIO_SET_MUTE => {
                let raw = cobs_decode(packet)?;
                self.audio_muted = raw.get(3) == Some(&1);
                if self.audio_muted {
                    self.audio_active = false;
                }
            }
            OP_AUDIO_SET_VOLUME => {}
            OP_ASSET_BEGIN | OP_ASSET_CHUNK | OP_ASSET_COMMIT => {
                let raw = cobs_decode(packet)?;
                self.apply_asset_packet(&raw)?;
            }
            OP_BLIT_ASSET => {
                self.apply_draw_packet(packet)?;
            }
            _ => {
                self.apply_draw_packet(packet)?;
            }
        }
        self.last_opcode = Some(opcode);
        Ok(())
    }
}

/// Outcome of submitting a `DrawCmd` batch to [`TerminalActor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSubmitOutcome {
    pub packets_encoded: usize,
    pub packets_sent_now: usize,
    pub packets_deferred_settling: usize,
    pub bytes_encoded: usize,
    pub settled: bool,
    pub settle_remaining_ms: u64,
    pub frame_paced: bool,
}

/// Independent `OwO Terminal` actor enforcing `250 ms` `CLOCK_UPTIME_RAW` settle, `< 2 KB`
/// COBS `DrawCmd` framing, and 30–60 fps pacing diagnostics.
pub struct TerminalActor {
    transport: Box<dyn TerminalTransport>,
    connected_at_ms: Option<u64>,
    pending_settle_packets: VecDeque<Vec<u8>>,
    last_frame_tx_ms: Option<u64>,
    packets_sent: u64,
}

impl TerminalActor {
    /// Creates a new `OwO Terminal` actor, arming the `250 ms` settle timer if connected.
    #[must_use]
    pub fn new(transport: Box<dyn TerminalTransport>, connected_at_ms: u64) -> Self {
        let initial_conn = if transport.is_connected() {
            Some(connected_at_ms)
        } else {
            None
        };
        Self {
            transport,
            connected_at_ms: initial_conn,
            pending_settle_packets: VecDeque::new(),
            last_frame_tx_ms: None,
            packets_sent: 0,
        }
    }

    #[must_use]
    pub fn adapter_name(&self) -> &str {
        self.transport.adapter_name()
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    /// Returns remaining milliseconds in the mandatory `250 ms` USB settle window (`0` = settled).
    #[must_use]
    pub fn settle_remaining_ms(&self, now_mono_ms: u64) -> u64 {
        let Some(since) = self.connected_at_ms else {
            return USB_SETTLE_DELAY_MS;
        };
        let elapsed = now_mono_ms.saturating_sub(since);
        USB_SETTLE_DELAY_MS.saturating_sub(elapsed)
    }

    #[must_use]
    pub fn is_settled(&self, now_mono_ms: u64) -> bool {
        self.transport.is_connected() && self.settle_remaining_ms(now_mono_ms) == 0
    }

    #[must_use]
    pub const fn packets_sent(&self) -> u64 {
        self.packets_sent
    }

    /// Snapshot of a stateful virtual terminal, if the actor is using that adapter.
    #[must_use]
    pub fn virtual_snapshot(&self) -> Option<VirtualTerminalSnapshot> {
        self.transport.inspect_virtual()
    }

    /// Drops or restores a virtual terminal connection for reconnect tests.
    pub fn set_virtual_connected(&mut self, connected: bool) {
        self.transport.set_virtual_connected(connected);
    }

    /// Wires an [`FdPollerWaker`] into the underlying transport's OS hotplug notification port.
    pub fn set_hotplug_waker(&mut self, waker: Option<FdPollerWaker>) {
        self.transport.set_hotplug_waker(waker);
    }

    /// Returns `true` when OS hotplug notifications replace periodic USB CDC scanning.
    #[must_use]
    pub fn uses_hotplug_notifications(&self) -> bool {
        self.transport.uses_hotplug_notifications()
    }

    /// Returns `true` if deferred settle packets are still queued for transmission.
    #[must_use]
    pub fn has_pending_settle_packets(&self) -> bool {
        !self.pending_settle_packets.is_empty()
    }

    /// Drops deferred `OP_ASSET_*` packets from the settle queue.
    ///
    /// FIFO eviction can leave a truncated upload in that queue. After settle the host
    /// re-streams complete assets from its BLAKE3 cache, so leftover chunks must not
    /// race a later blit.
    pub fn drop_pending_asset_packets(&mut self) -> usize {
        let before = self.pending_settle_packets.len();
        self.pending_settle_packets.retain(|packet| {
            !matches!(
                terminal_packet_opcode(packet),
                Ok(OP_ASSET_BEGIN | OP_ASSET_CHUNK | OP_ASSET_COMMIT)
            )
        });
        before.saturating_sub(self.pending_settle_packets.len())
    }

    /// Writes already-encoded packets immediately without flushing the settle queue.
    ///
    /// Used to resync PSRAM assets after settle and before deferred draw packets flush.
    pub fn write_encoded_packets_now(
        &mut self,
        packets: Vec<Vec<u8>>,
        now_mono_ms: u64,
    ) -> Result<TerminalSubmitOutcome, HwError> {
        let _ = self.sync_connection(now_mono_ms);
        let packets_encoded = packets.len();
        let bytes_encoded: usize = packets.iter().map(Vec::len).sum();
        if !self.transport.is_connected() {
            return Ok(TerminalSubmitOutcome {
                packets_encoded,
                packets_sent_now: 0,
                packets_deferred_settling: 0,
                bytes_encoded,
                settled: false,
                settle_remaining_ms: USB_SETTLE_DELAY_MS,
                frame_paced: false,
            });
        }
        if !self.is_settled(now_mono_ms) {
            return Err(HwError::InvalidParams(
                "write_encoded_packets_now requires a settled terminal".into(),
            ));
        }
        let mut sent_now = 0usize;
        for pkt in packets {
            if let Err(err) = self.transport.write_cobs_packet(&pkt) {
                let _ = self.sync_connection(now_mono_ms);
                return Err(err);
            }
            self.packets_sent = self.packets_sent.saturating_add(1);
            sent_now = sent_now.saturating_add(1);
        }
        if sent_now > 0 {
            self.last_frame_tx_ms = Some(now_mono_ms);
        }
        Ok(TerminalSubmitOutcome {
            packets_encoded,
            packets_sent_now: sent_now,
            packets_deferred_settling: 0,
            bytes_encoded,
            settled: true,
            settle_remaining_ms: 0,
            frame_paced: false,
        })
    }

    /// Polls transport connection health / auto-open and re-arms the mandatory `250 ms`
    /// USB settle window whenever connection transitions `false -> true`.
    ///
    /// Returns `true` when the terminal connection state changed.
    pub fn sync_connection(&mut self, now_mono_ms: u64) -> bool {
        self.transport.poll_connection(now_mono_ms);
        let now_connected = self.transport.is_connected();
        match (self.connected_at_ms.is_some(), now_connected) {
            (false, true) => {
                self.connected_at_ms = Some(now_mono_ms);
                self.last_frame_tx_ms = None;
                true
            }
            (true, false) => {
                self.connected_at_ms = None;
                self.pending_settle_packets.clear();
                self.last_frame_tx_ms = None;
                true
            }
            _ => false,
        }
    }

    /// Flushes any COBS packets deferred during the `250 ms` settle window once settled.
    pub fn flush_settled(&mut self, now_mono_ms: u64) -> Result<usize, HwError> {
        let _ = self.sync_connection(now_mono_ms);
        if !self.is_settled(now_mono_ms) {
            return Ok(0);
        }
        let mut flushed = 0usize;
        while let Some(pkt) = self.pending_settle_packets.pop_front() {
            if let Err(err) = self.transport.write_cobs_packet(&pkt) {
                let _ = self.sync_connection(now_mono_ms);
                return Err(err);
            }
            self.packets_sent = self.packets_sent.saturating_add(1);
            flushed += 1;
        }
        if flushed > 0 {
            self.last_frame_tx_ms = Some(now_mono_ms);
        }
        Ok(flushed)
    }

    /// Encodes `cmds` into `< 2 KB` COBS packets and submits them via [`Self::submit_encoded_packets`].
    pub fn submit_draw_cmds(
        &mut self,
        cmds: &[DrawCmd],
        now_mono_ms: u64,
    ) -> Result<TerminalSubmitOutcome, HwError> {
        let packets = encode_draw_batch_cobs(cmds)?;
        self.submit_encoded_packets(packets, now_mono_ms)
    }

    /// Encodes one validated buzzer [`TonePacket`] into a `< 2 KB` COBS packet and submits it.
    pub fn submit_tone(
        &mut self,
        tone: &TonePacket,
        now_mono_ms: u64,
    ) -> Result<TerminalSubmitOutcome, HwError> {
        let packet = encode_tone_packet_cobs(tone)?;
        self.submit_encoded_packets(vec![packet], now_mono_ms)
    }

    /// Submits already-encoded `< 2 KB` COBS packets, deferring them if the `250 ms` USB settle
    /// window is still active.
    pub fn submit_encoded_packets(
        &mut self,
        packets: Vec<Vec<u8>>,
        now_mono_ms: u64,
    ) -> Result<TerminalSubmitOutcome, HwError> {
        let _ = self.sync_connection(now_mono_ms);
        let packets_encoded = packets.len();
        let bytes_encoded: usize = packets.iter().map(Vec::len).sum();

        if !self.transport.is_connected() {
            return Ok(TerminalSubmitOutcome {
                packets_encoded,
                packets_sent_now: 0,
                packets_deferred_settling: 0,
                bytes_encoded,
                settled: false,
                settle_remaining_ms: USB_SETTLE_DELAY_MS,
                frame_paced: false,
            });
        }

        let settle_rem = self.settle_remaining_ms(now_mono_ms);
        if settle_rem > 0 {
            for pkt in packets {
                if self.pending_settle_packets.len() >= MAX_SETTLE_QUEUE_PACKETS {
                    let _ = self.pending_settle_packets.pop_front();
                }
                self.pending_settle_packets.push_back(pkt);
            }
            return Ok(TerminalSubmitOutcome {
                packets_encoded,
                packets_sent_now: 0,
                packets_deferred_settling: packets_encoded,
                bytes_encoded,
                settled: false,
                settle_remaining_ms: settle_rem,
                frame_paced: false,
            });
        }

        // Compute 60 fps pacing status BEFORE flushing deferred settle packets so the first
        // post-settle frame is not falsely flagged as paced.
        let frame_paced = self
            .last_frame_tx_ms
            .is_some_and(|prev| now_mono_ms.saturating_sub(prev) < MIN_FRAME_INTERVAL_MS);

        let flushed = self.flush_settled(now_mono_ms)?;
        let mut sent_now = flushed;
        for pkt in packets {
            if let Err(err) = self.transport.write_cobs_packet(&pkt) {
                let _ = self.sync_connection(now_mono_ms);
                return Err(err);
            }
            self.packets_sent = self.packets_sent.saturating_add(1);
            sent_now += 1;
        }
        self.last_frame_tx_ms = Some(now_mono_ms);

        Ok(TerminalSubmitOutcome {
            packets_encoded,
            packets_sent_now: sent_now,
            packets_deferred_settling: 0,
            bytes_encoded,
            settled: true,
            settle_remaining_ms: 0,
            frame_paced,
        })
    }
}

#[cfg(target_os = "macos")]
mod macos_iokit {
    use std::collections::VecDeque;
    use std::ffi::{c_char, c_void, CStr};
    use std::path::{Path, PathBuf};
    use std::ptr::{self, NonNull};

    use super::{
        classify_hid_open_return, enqueue_hid_report, HidManagerSession, HidOpenError,
        PermissionStatus, RealUsbTerminalTransport, RAW_HID_REPORT_LEN,
    };
    use crate::error::HwError;

    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const CF_NUMBER_SINT32_TYPE: isize = 3;
    const CF_NUMBER_SINT64_TYPE: isize = 4;
    const IO_MAIN_PORT_DEFAULT: u32 = 0;
    const IO_REGISTRY_ITERATE_RECURSIVELY: u32 = 0x0001;
    const IO_REGISTRY_ITERATE_PARENTS: u32 = 0x0002;
    const IO_HID_REPORT_TYPE_INPUT: i32 = 0;
    const IO_HID_REPORT_TYPE_OUTPUT: i32 = 1;
    const K_IO_HID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;

    type IoHidDeviceCallback = unsafe extern "C" fn(*mut c_void, i32, *mut c_void, *mut c_void);
    type IoHidReportCallback =
        unsafe extern "C" fn(*mut c_void, i32, *mut c_void, i32, u32, *mut u8, isize);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: *const c_void) -> u8;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFDictionaryCreateMutable(
            allocator: *const c_void,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *mut c_void;
        fn CFDictionarySetValue(the_dict: *mut c_void, key: *const c_void, value: *const c_void);
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOHIDCheckAccess(request_type: u32) -> u32;
        fn IOHIDRequestAccess(request_type: u32) -> bool;
        fn IOHIDManagerCreate(allocator: *const c_void, options: u32) -> *mut c_void;
        fn IOHIDManagerOpen(manager: *mut c_void, options: u32) -> i32;
        fn IOHIDManagerClose(manager: *mut c_void, options: u32) -> i32;
        fn IOHIDManagerSetDeviceMatching(manager: *mut c_void, matching: *const c_void);
        fn IOHIDManagerScheduleWithRunLoop(
            manager: *mut c_void,
            run_loop: *mut c_void,
            run_loop_mode: *const c_void,
        );
        fn IOHIDManagerUnscheduleFromRunLoop(
            manager: *mut c_void,
            run_loop: *mut c_void,
            run_loop_mode: *const c_void,
        );
        fn IOHIDManagerRegisterDeviceMatchingCallback(
            manager: *mut c_void,
            callback: Option<IoHidDeviceCallback>,
            context: *mut c_void,
        );
        fn IOHIDManagerRegisterDeviceRemovalCallback(
            manager: *mut c_void,
            callback: Option<IoHidDeviceCallback>,
            context: *mut c_void,
        );
        fn IOHIDManagerRegisterInputReportCallback(
            manager: *mut c_void,
            callback: Option<IoHidReportCallback>,
            context: *mut c_void,
        );
        fn IOHIDDeviceSetReport(
            device: *mut c_void,
            report_type: i32,
            report_id: isize,
            report: *const u8,
            report_length: isize,
        ) -> i32;

        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingServices(
            main_port: u32,
            matching: *mut c_void,
            existing: *mut u32,
        ) -> i32;
        fn IONotificationPortCreate(main_port: u32) -> *mut c_void;
        fn IONotificationPortDestroy(notify: *mut c_void);
        fn IONotificationPortSetDispatchQueue(notify: *mut c_void, queue: *mut c_void);
        fn IOServiceAddMatchingNotification(
            notify_port: *mut c_void,
            notification_type: *const c_char,
            matching: *mut c_void,
            callback: unsafe extern "C" fn(*mut c_void, u32),
            ref_con: *mut c_void,
            notification: *mut u32,
        ) -> i32;
        fn IOIteratorNext(iterator: u32) -> u32;
        fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
        fn IORegistryEntrySearchCFProperty(
            entry: u32,
            plane: *const c_char,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
        fn IOObjectRelease(object: u32) -> i32;
    }

    unsafe extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
        fn dispatch_sync_f(
            queue: *mut c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        fn dispatch_release(object: *mut c_void);
    }

    struct CfRef(NonNull<c_void>);

    impl CfRef {
        fn new(ptr: *const c_void) -> Option<Self> {
            NonNull::new(ptr.cast_mut()).map(Self)
        }

        fn as_ptr(&self) -> *const c_void {
            self.0.as_ptr().cast_const()
        }

        fn as_mut_ptr(&self) -> *mut c_void {
            self.0.as_ptr()
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned CoreFoundation object reference.
            unsafe { CFRelease(self.as_ptr()) };
        }
    }

    struct IoObject(u32);

    impl IoObject {
        fn new(handle: u32) -> Option<Self> {
            (handle != 0).then_some(Self(handle))
        }
    }

    impl Drop for IoObject {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a live non-zero `io_object_t` handle owned by this guard.
            let _ = unsafe { IOObjectRelease(self.0) };
        }
    }

    fn cf_string(cstr: &CStr) -> Option<CfRef> {
        // SAFETY: `cstr` is NUL-terminated UTF-8; `ptr::null()` selects `kCFAllocatorDefault`.
        let ptr = unsafe {
            CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), CF_STRING_ENCODING_UTF8)
        };
        CfRef::new(ptr)
    }

    fn cf_number_i32(value: i32) -> Option<CfRef> {
        // SAFETY: `value` is a valid stack `i32` matching `CF_NUMBER_SINT32_TYPE`.
        let ptr = unsafe {
            CFNumberCreate(
                ptr::null(),
                CF_NUMBER_SINT32_TYPE,
                (&raw const value).cast::<c_void>(),
            )
        };
        CfRef::new(ptr)
    }

    fn cf_string_to_rust(cf: &CfRef) -> Option<String> {
        // SAFETY: `cf.as_ptr()` is a valid CoreFoundation object.
        if unsafe { CFGetTypeID(cf.as_ptr()) != CFStringGetTypeID() } {
            return None;
        }
        let mut buf = [0 as c_char; 512];
        // SAFETY: `cf` is verified to be a `CFString` and `buf` is writable for `buf.len()` bytes.
        let ok = unsafe {
            CFStringGetCString(
                cf.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as isize,
                CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` writes a NUL-terminated UTF-8 string on success.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .ok()
            .map(str::to_owned)
    }

    fn cf_number_to_i64(cf: &CfRef) -> Option<i64> {
        // SAFETY: `cf.as_ptr()` is a valid CoreFoundation object.
        if unsafe { CFGetTypeID(cf.as_ptr()) != CFNumberGetTypeID() } {
            return None;
        }
        let mut out: i64 = 0;
        // SAFETY: `cf` is verified to be a `CFNumber` and `out` matches `CF_NUMBER_SINT64_TYPE`.
        let ok = unsafe {
            CFNumberGetValue(
                cf.as_ptr(),
                CF_NUMBER_SINT64_TYPE,
                (&raw mut out).cast::<c_void>(),
            )
        };
        (ok != 0).then_some(out)
    }

    #[derive(Default)]
    struct HidCallbackState {
        active_device: Option<NonNull<c_void>>,
        inbound_reports: VecDeque<[u8; RAW_HID_REPORT_LEN]>,
    }

    impl HidCallbackState {
        fn clear_active_device(&mut self) {
            if let Some(dev) = self.active_device.take() {
                // SAFETY: `dev` was retained via `CFRetain` when stored.
                unsafe { CFRelease(dev.as_ptr().cast_const()) };
            }
        }
    }

    unsafe extern "C" fn hid_device_matching_cb(
        context: *mut c_void,
        result: i32,
        _sender: *mut c_void,
        device: *mut c_void,
    ) {
        if result != 0 || context.is_null() {
            return;
        }
        let Some(dev_nn) = NonNull::new(device) else {
            return;
        };
        // SAFETY: `context` points to `HidCallbackState` which outlives all registered callbacks.
        let state = unsafe { &mut *context.cast::<HidCallbackState>() };
        if state.active_device == Some(dev_nn) {
            return;
        }
        state.clear_active_device();
        // SAFETY: Retaining `IOHIDDeviceRef` keeps it valid until removal or `Drop`.
        let _ = unsafe { CFRetain(dev_nn.as_ptr().cast_const()) };
        state.active_device = Some(dev_nn);
    }

    unsafe extern "C" fn hid_device_removal_cb(
        context: *mut c_void,
        _result: i32,
        _sender: *mut c_void,
        device: *mut c_void,
    ) {
        if context.is_null() {
            return;
        }
        let Some(dev_nn) = NonNull::new(device) else {
            return;
        };
        // SAFETY: `context` points to `HidCallbackState` which outlives all registered callbacks.
        let state = unsafe { &mut *context.cast::<HidCallbackState>() };
        if state.active_device == Some(dev_nn) {
            state.clear_active_device();
        }
    }

    unsafe extern "C" fn hid_input_report_cb(
        context: *mut c_void,
        result: i32,
        _sender: *mut c_void,
        report_type: i32,
        _report_id: u32,
        report: *mut u8,
        report_length: isize,
    ) {
        if result != 0
            || report_type != IO_HID_REPORT_TYPE_INPUT
            || context.is_null()
            || report.is_null()
            || report_length <= 0
        {
            return;
        }
        let Ok(len) = usize::try_from(report_length) else {
            return;
        };
        if len > RAW_HID_REPORT_LEN + 1 {
            return;
        }
        // SAFETY: `report` is non-null and valid for `len` bytes during the callback.
        let raw = unsafe { std::slice::from_raw_parts(report.cast_const(), len) };
        // SAFETY: `context` points to `HidCallbackState` which outlives all registered callbacks.
        let state = unsafe { &mut *context.cast::<HidCallbackState>() };
        let _ = enqueue_hid_report(&mut state.inbound_reports, raw);
    }

    /// Owns an `IOHIDManagerRef` scheduled exclusively on a private `CFRunLoopMode` so callbacks
    /// run strictly synchronously inside `&mut self` calls and never interfere with default modes.
    pub(super) struct MacOsHidManager {
        manager: NonNull<c_void>,
        run_loop_mode: CfRef,
        scheduled_run_loop: Option<NonNull<c_void>>,
        state: NonNull<HidCallbackState>,
    }

    // SAFETY: `MacOsHidManager` is exclusively owned, schedules callbacks ONLY on its private
    // `run_loop_mode` (never `kCFRunLoopDefaultMode`), and reschedules onto the current thread's
    // `CFRunLoop` before pumping inside `&mut self` methods. Thus no concurrent access to `state`
    // or the manager can occur across threads.
    unsafe impl Send for MacOsHidManager {}

    pub(super) fn check_input_monitoring_access() -> PermissionStatus {
        // SAFETY: `IOHIDCheckAccess` is a read-only IOKit query taking a constant enum value.
        let raw = unsafe { IOHIDCheckAccess(K_IO_HID_REQUEST_TYPE_LISTEN_EVENT) };
        PermissionStatus::from_iokit_access_type(raw)
    }

    pub(super) fn request_input_monitoring_access() -> bool {
        // SAFETY: `IOHIDRequestAccess` takes a constant `IOHIDRequestType` enum value.
        unsafe { IOHIDRequestAccess(K_IO_HID_REQUEST_TYPE_LISTEN_EVENT) }
    }

    pub(super) fn is_on_console_aqua_session() -> bool {
        // SAFETY: `CGSessionCopyCurrentDictionary` returns an owned `CFDictionaryRef` or NULL.
        let Some(dict) = CfRef::new(unsafe { CGSessionCopyCurrentDictionary() }) else {
            return false;
        };
        let Some(key) = cf_string(c"kCGSSessionOnConsoleKey") else {
            return false;
        };
        // SAFETY: `dict` and `key` are valid CoreFoundation objects; returned value is borrowed.
        let val = unsafe { CFDictionaryGetValue(dict.as_ptr(), key.as_ptr()) };
        if val.is_null() {
            return false;
        }
        // SAFETY: `val` is non-null; type-checked before calling `CFBooleanGetValue`.
        unsafe { CFGetTypeID(val) == CFBooleanGetTypeID() && CFBooleanGetValue(val) != 0 }
    }

    impl MacOsHidManager {
        pub(super) fn open(vid: u16, usage_page: u16) -> Result<Self, HidOpenError> {
            // Prepare CoreFoundation objects first so early `?` returns never leak `manager`.
            let run_loop_mode = cf_string(c"com.owo.hw-broker.hid")
                .ok_or(HidOpenError::CoreFoundationInitFailed)?;
            let vid_key = cf_string(c"VendorID").ok_or(HidOpenError::CoreFoundationInitFailed)?;
            let vid_val =
                cf_number_i32(i32::from(vid)).ok_or(HidOpenError::CoreFoundationInitFailed)?;
            let up_key =
                cf_string(c"PrimaryUsagePage").ok_or(HidOpenError::CoreFoundationInitFailed)?;
            let up_val = cf_number_i32(i32::from(usage_page))
                .ok_or(HidOpenError::CoreFoundationInitFailed)?;
            // SAFETY: Standard CoreFoundation dictionary creation with standard CF callbacks.
            let matching_raw = unsafe {
                CFDictionaryCreateMutable(
                    ptr::null(),
                    2,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                )
            };
            let matching = CfRef::new(matching_raw.cast_const())
                .ok_or(HidOpenError::CoreFoundationInitFailed)?;
            // SAFETY: All keys and values are live CoreFoundation objects retained by `matching`.
            unsafe {
                CFDictionarySetValue(matching.as_mut_ptr(), vid_key.as_ptr(), vid_val.as_ptr());
                CFDictionarySetValue(matching.as_mut_ptr(), up_key.as_ptr(), up_val.as_ptr());
            }

            // SAFETY: `ptr::null()` selects `kCFAllocatorDefault`; `0` = `kIOHIDOptionsTypeNone`.
            let manager = NonNull::new(unsafe { IOHIDManagerCreate(ptr::null(), 0) })
                .ok_or(HidOpenError::CoreFoundationInitFailed)?;
            // SAFETY: `manager` and `matching` are live CoreFoundation objects.
            unsafe { IOHIDManagerSetDeviceMatching(manager.as_ptr(), matching.as_ptr()) };

            let state_ptr = Box::into_raw(Box::new(HidCallbackState::default()));
            let Some(state) = NonNull::new(state_ptr) else {
                // SAFETY: `manager` was created by `IOHIDManagerCreate`.
                unsafe { CFRelease(manager.as_ptr().cast_const()) };
                return Err(HidOpenError::CoreFoundationInitFailed);
            };

            let mut this = Self {
                manager,
                run_loop_mode,
                scheduled_run_loop: None,
                state,
            };

            // SAFETY: `this.state` stays at a fixed heap address until `Drop` unregisters and closes.
            unsafe {
                IOHIDManagerRegisterDeviceMatchingCallback(
                    this.manager.as_ptr(),
                    Some(hid_device_matching_cb),
                    this.state.as_ptr().cast::<c_void>(),
                );
                IOHIDManagerRegisterDeviceRemovalCallback(
                    this.manager.as_ptr(),
                    Some(hid_device_removal_cb),
                    this.state.as_ptr().cast::<c_void>(),
                );
                IOHIDManagerRegisterInputReportCallback(
                    this.manager.as_ptr(),
                    Some(hid_input_report_cb),
                    this.state.as_ptr().cast::<c_void>(),
                );
            }

            this.ensure_scheduled_on_current_thread();

            // SAFETY: `this.manager` is configured and scheduled; `0` = non-exclusive open.
            let kr = unsafe { IOHIDManagerOpen(this.manager.as_ptr(), 0) };
            if kr != 0 {
                // `Drop` cleans up callbacks, run loop scheduling, manager, and `state`.
                return Err(classify_hid_open_return(kr));
            }

            this.pump();
            Ok(this)
        }

        fn ensure_scheduled_on_current_thread(&mut self) {
            // SAFETY: Returns the current thread's `CFRunLoopRef`.
            let Some(current_rl) = NonNull::new(unsafe { CFRunLoopGetCurrent() }) else {
                return;
            };
            if self.scheduled_run_loop == Some(current_rl) {
                return;
            }
            if let Some(old_rl) = self.scheduled_run_loop.take() {
                // SAFETY: Unschedules from the previously retained run loop before releasing it.
                unsafe {
                    IOHIDManagerUnscheduleFromRunLoop(
                        self.manager.as_ptr(),
                        old_rl.as_ptr(),
                        self.run_loop_mode.as_ptr(),
                    );
                    CFRelease(old_rl.as_ptr().cast_const());
                }
            }
            // SAFETY: Retains `current_rl` while scheduled so `Drop` can safely unschedule from it.
            unsafe {
                let _ = CFRetain(current_rl.as_ptr().cast_const());
                IOHIDManagerScheduleWithRunLoop(
                    self.manager.as_ptr(),
                    current_rl.as_ptr(),
                    self.run_loop_mode.as_ptr(),
                );
            }
            self.scheduled_run_loop = Some(current_rl);
        }

        pub(super) fn pump(&mut self) {
            self.ensure_scheduled_on_current_thread();
            // SAFETY: Runs only our private mode non-blockingly (`0.0` seconds) on current thread.
            let _ = unsafe { CFRunLoopRunInMode(self.run_loop_mode.as_ptr(), 0.0, 0) };
        }

        pub(super) fn is_connected(&self) -> bool {
            // SAFETY: Callbacks only run during `&mut self` calls on our private run loop mode,
            // so reading `state` under `&self` is free of data races.
            unsafe { (*self.state.as_ptr()).active_device.is_some() }
        }

        pub(super) fn write_output_report(
            &mut self,
            report: &[u8; RAW_HID_REPORT_LEN],
        ) -> Result<(), HwError> {
            self.pump();
            // SAFETY: Exclusive `&mut self` access to `state`.
            let active_dev = unsafe { (*self.state.as_ptr()).active_device };
            let Some(dev) = active_dev else {
                return Err(HwError::DeviceOffline(
                    "physical OwO Pad (VID 0x1209, usage_page 0xFF60) is not attached".into(),
                ));
            };
            // SAFETY: `dev` is a retained `IOHIDDeviceRef`; `report` is readable for 64 bytes.
            let kr = unsafe {
                IOHIDDeviceSetReport(
                    dev.as_ptr(),
                    IO_HID_REPORT_TYPE_OUTPUT,
                    0,
                    report.as_ptr(),
                    report.len() as isize,
                )
            };
            if kr == 0 {
                Ok(())
            } else {
                // Clear stale device reference on I/O failure so the next attach callback rebinds cleanly.
                // SAFETY: Exclusive `&mut self` access to `state`.
                unsafe { (*self.state.as_ptr()).clear_active_device() };
                Err(HwError::DeviceOffline(format!(
                    "physical OwO Pad HID output report failed (IOReturn 0x{:08X})",
                    kr as u32
                )))
            }
        }

        pub(super) fn read_report(&mut self) -> Option<[u8; RAW_HID_REPORT_LEN]> {
            self.pump();
            // SAFETY: Exclusive `&mut self` access to `state`.
            unsafe { (*self.state.as_ptr()).inbound_reports.pop_front() }
        }
    }

    impl HidManagerSession for MacOsHidManager {
        fn pump(&mut self) {
            Self::pump(self);
        }

        fn is_connected(&self) -> bool {
            Self::is_connected(self)
        }

        fn write_output_report(
            &mut self,
            report: &[u8; RAW_HID_REPORT_LEN],
        ) -> Result<(), HwError> {
            Self::write_output_report(self, report)
        }

        fn read_report(&mut self) -> Option<[u8; RAW_HID_REPORT_LEN]> {
            Self::read_report(self)
        }
    }

    impl Drop for MacOsHidManager {
        fn drop(&mut self) {
            // SAFETY: Unregister all callbacks, unschedule from the exact retained run loop,
            // close and release `IOHIDManagerRef`, then release retained device & box `state`.
            unsafe {
                IOHIDManagerRegisterDeviceMatchingCallback(
                    self.manager.as_ptr(),
                    None,
                    ptr::null_mut(),
                );
                IOHIDManagerRegisterDeviceRemovalCallback(
                    self.manager.as_ptr(),
                    None,
                    ptr::null_mut(),
                );
                IOHIDManagerRegisterInputReportCallback(
                    self.manager.as_ptr(),
                    None,
                    ptr::null_mut(),
                );
                if let Some(rl) = self.scheduled_run_loop.take() {
                    IOHIDManagerUnscheduleFromRunLoop(
                        self.manager.as_ptr(),
                        rl.as_ptr(),
                        self.run_loop_mode.as_ptr(),
                    );
                    CFRelease(rl.as_ptr().cast_const());
                }
                let _ = IOHIDManagerClose(self.manager.as_ptr(), 0);
                CFRelease(self.manager.as_ptr().cast_const());

                let mut boxed_state = Box::from_raw(self.state.as_ptr());
                boxed_state.clear_active_device();
            }
        }
    }

    /// Queries macOS IOKit `IOSerialBSDClient` registry entries and returns sorted
    /// `/dev/cu.usbmodem*` callout paths whose parent USB device matches `target_vid`.
    pub(super) fn discover_serial_callout_paths_for_vid(target_vid: u16) -> Vec<PathBuf> {
        let Some(callout_key) = cf_string(c"IOCalloutDevice") else {
            return Vec::new();
        };
        let Some(vid_key) = cf_string(c"idVendor") else {
            return Vec::new();
        };

        // SAFETY: `IOServiceMatching` returns a newly created dictionary consumed by
        // `IOServiceGetMatchingServices` even on error.
        let matching = unsafe { IOServiceMatching(c"IOSerialBSDClient".as_ptr()) };
        if matching.is_null() {
            return Vec::new();
        }

        let mut iter_raw: u32 = 0;
        // SAFETY: `matching` is consumed by `IOServiceGetMatchingServices`; `iter_raw` receives iterator.
        let kr = unsafe {
            IOServiceGetMatchingServices(IO_MAIN_PORT_DEFAULT, matching, &raw mut iter_raw)
        };
        if kr != 0 {
            return Vec::new();
        }
        let Some(iter) = IoObject::new(iter_raw) else {
            return Vec::new();
        };

        let mut paths = Vec::new();
        loop {
            // SAFETY: `iter.0` is a live `io_iterator_t`.
            let next_raw = unsafe { IOIteratorNext(iter.0) };
            let Some(service) = IoObject::new(next_raw) else {
                break;
            };

            // SAFETY: `service.0` is a live `io_registry_entry_t`; returned CFRef is owned by us.
            let callout_prop = unsafe {
                IORegistryEntryCreateCFProperty(service.0, callout_key.as_ptr(), ptr::null(), 0)
            };
            let Some(callout_cf) = CfRef::new(callout_prop) else {
                continue;
            };
            let Some(callout_str) = cf_string_to_rust(&callout_cf) else {
                continue;
            };
            let path = Path::new(&callout_str);
            if !RealUsbTerminalTransport::is_usbmodem_callout_path(path) {
                continue;
            }

            // Walk parent entries in `IOService` plane to locate USB device `idVendor`.
            // SAFETY: `service.0` is live; returned CFRef (if non-null) is owned by us.
            let vid_prop = unsafe {
                IORegistryEntrySearchCFProperty(
                    service.0,
                    c"IOService".as_ptr(),
                    vid_key.as_ptr(),
                    ptr::null(),
                    IO_REGISTRY_ITERATE_RECURSIVELY | IO_REGISTRY_ITERATE_PARENTS,
                )
            };
            let Some(vid_cf) = CfRef::new(vid_prop) else {
                continue;
            };
            if cf_number_to_i64(&vid_cf) == Some(i64::from(target_vid)) {
                paths.push(path.to_path_buf());
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }

    struct SerialNotifyCtx {
        waker: owo_ctl::FdPollerWaker,
        dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    unsafe extern "C" fn drain_serial_notify_cb(ref_con: *mut c_void, iterator: u32) {
        if iterator != 0 {
            loop {
                // SAFETY: `iterator` is a valid IOKit `io_iterator_t` owned by this notification.
                let next = unsafe { IOIteratorNext(iterator) };
                if next == 0 {
                    break;
                }
                // SAFETY: Releases each matched/terminated `io_object_t` handle.
                let _ = unsafe { IOObjectRelease(next) };
            }
        }
        if !ref_con.is_null() {
            // SAFETY: `ref_con` is kept alive by `SerialBsdClientWatcher` until after the GCD
            // barrier in `Drop` completes.
            let ctx = unsafe { &*ref_con.cast::<SerialNotifyCtx>() };
            ctx.dirty.store(true, std::sync::atomic::Ordering::Release);
            let _ = ctx.waker.wake();
        }
    }

    unsafe extern "C" fn gcd_noop_barrier(_ctx: *mut c_void) {}

    /// Event-driven IOKit `IONotificationPort` watcher for an IOKit service class
    /// (e.g. `"IOSerialBSDClient"` or `"IOHIDDevice"`) delivered on a private serial GCD queue
    /// (`0 Hz` idle CPU).
    pub(super) struct IoServiceHotplugWatcher {
        notify_port: NonNull<c_void>,
        queue: NonNull<c_void>,
        matched_iter: Option<IoObject>,
        terminated_iter: Option<IoObject>,
        ctx_raw: *const SerialNotifyCtx,
    }

    // SAFETY: All IOKit/GCD handles are exclusively owned; callbacks execute serially on `queue`
    // and `Drop` drops iterators, destroys the notification port, and barriers `queue` via
    // `dispatch_sync_f` before freeing `ctx_raw`.
    unsafe impl Send for IoServiceHotplugWatcher {}

    impl IoServiceHotplugWatcher {
        pub(super) fn start(
            service_class: &'static CStr,
            queue_label: &'static CStr,
            waker: owo_ctl::FdPollerWaker,
            dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Option<Self> {
            // SAFETY: Creates a new IOKit notification port on the default main port.
            let port_ptr = unsafe { IONotificationPortCreate(IO_MAIN_PORT_DEFAULT) };
            let notify_port = NonNull::new(port_ptr)?;

            // SAFETY: Creates a private serial GCD dispatch queue (`attr = NULL`).
            let queue_ptr = unsafe { dispatch_queue_create(queue_label.as_ptr(), ptr::null()) };
            let Some(queue) = NonNull::new(queue_ptr) else {
                // SAFETY: Releases the notification port on early failure.
                unsafe { IONotificationPortDestroy(notify_port.as_ptr()) };
                return None;
            };
            // SAFETY: Associates `notify_port` with our dedicated serial GCD queue.
            unsafe { IONotificationPortSetDispatchQueue(notify_port.as_ptr(), queue.as_ptr()) };

            let ctx_raw =
                std::sync::Arc::into_raw(std::sync::Arc::new(SerialNotifyCtx { waker, dirty }));
            // Construct `Self` immediately so every subsequent `?` early-return cleans up through
            // one audited `Drop` implementation (zero duplicated unsafe teardown).
            let mut watcher = Self {
                notify_port,
                queue,
                matched_iter: None,
                terminated_iter: None,
                ctx_raw,
            };

            let matched_matching = unsafe { IOServiceMatching(service_class.as_ptr()) };
            if matched_matching.is_null() {
                return None;
            }
            let mut matched_raw: u32 = 0;
            // SAFETY: Consumes `matched_matching` and arms `kIOFirstMatchNotification`.
            let kr_match = unsafe {
                IOServiceAddMatchingNotification(
                    watcher.notify_port.as_ptr(),
                    c"IOServiceFirstMatch".as_ptr(),
                    matched_matching,
                    drain_serial_notify_cb,
                    watcher.ctx_raw.cast_mut().cast::<c_void>(),
                    &raw mut matched_raw,
                )
            };
            let matched_iter = (kr_match == 0)
                .then(|| IoObject::new(matched_raw))
                .flatten()?;
            loop {
                let next = unsafe { IOIteratorNext(matched_iter.0) };
                if next == 0 {
                    break;
                }
                let _ = unsafe { IOObjectRelease(next) };
            }
            watcher.matched_iter = Some(matched_iter);

            let term_matching = unsafe { IOServiceMatching(service_class.as_ptr()) };
            if term_matching.is_null() {
                return None;
            }
            let mut term_raw: u32 = 0;
            // SAFETY: Consumes `term_matching` and arms `kIOTerminatedNotification`.
            let kr_term = unsafe {
                IOServiceAddMatchingNotification(
                    watcher.notify_port.as_ptr(),
                    c"IOServiceTerminate".as_ptr(),
                    term_matching,
                    drain_serial_notify_cb,
                    watcher.ctx_raw.cast_mut().cast::<c_void>(),
                    &raw mut term_raw,
                )
            };
            let terminated_iter = (kr_term == 0).then(|| IoObject::new(term_raw)).flatten()?;
            loop {
                let next = unsafe { IOIteratorNext(terminated_iter.0) };
                if next == 0 {
                    break;
                }
                let _ = unsafe { IOObjectRelease(next) };
            }
            watcher.terminated_iter = Some(terminated_iter);

            Some(watcher)
        }
    }

    impl Drop for IoServiceHotplugWatcher {
        fn drop(&mut self) {
            // Release both IOKit iterators first so no new notifications arm while tearing down.
            drop(self.matched_iter.take());
            drop(self.terminated_iter.take());
            // SAFETY: `notify_port` and `queue` are live owned handles; destroying the port then
            // barriering the serial queue drains any in-flight callback before freeing `ctx_raw`.
            unsafe {
                IONotificationPortDestroy(self.notify_port.as_ptr());
                dispatch_sync_f(self.queue.as_ptr(), ptr::null_mut(), gcd_noop_barrier);
                dispatch_release(self.queue.as_ptr());
                let _ = std::sync::Arc::from_raw(self.ctx_raw);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn real_usb_cdc_transport_writes_complete_cobs_packet_over_pipe() -> Result<(), HwError> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe()`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        // SAFETY: `fds[0]` and `fds[1]` are fresh pipe descriptors.
        let mut reader = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fds[0]) });
        let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let mut transport = RealUsbTerminalTransport {
            device_path: None,
            fd: Some(writer),
            last_probe_mono_ms: None,
            serial_dirty: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            hotplug_watcher: None,
        };
        let packets = encode_draw_batch_cobs(&[
            DrawCmd::Clear {
                color_rgb565: 0x07E0,
            },
            DrawCmd::Present,
        ])?;
        transport.write_cobs_packet(&packets[0])?;

        let mut received = vec![0u8; packets[0].len()];
        reader.read_exact(&mut received)?;
        assert_eq!(received, packets[0]);

        // Closing the peer triggers disconnect errno (`EPIPE`) -> clears `fd` & returns `DeviceOffline`.
        drop(reader);
        assert!(matches!(
            transport.write_cobs_packet(&packets[0]),
            Err(HwError::DeviceOffline(_))
        ));
        assert!(!transport.is_connected());
        Ok(())
    }

    #[test]
    fn enqueue_hid_report_bounds_queue_and_preserves_latest_reports() -> Result<(), HwError> {
        let mut queue = VecDeque::new();
        for seq in 0..(MAX_HID_REPORT_QUEUE + 5) {
            let key = PadKey::from_index((seq % 3) as u8).unwrap_or(PadKey::K1);
            let mut report = encode_pad_key_report(key, true, key.bit(), false);
            report[63] = seq as u8;
            assert!(enqueue_hid_report(&mut queue, &report));
        }
        assert_eq!(queue.len(), MAX_HID_REPORT_QUEUE);
        let oldest = queue
            .front()
            .ok_or_else(|| HwError::InvalidParams("queue unexpectedly empty".into()))?;
        assert_eq!(oldest[63], 5);
        assert!(!enqueue_hid_report(&mut queue, &[0u8; 4]));
        assert_eq!(queue.len(), MAX_HID_REPORT_QUEUE);
        Ok(())
    }

    #[test]
    fn pad_led_raw_hid_report_round_trips_and_rejects_invalid_masks_and_modes(
    ) -> Result<(), HwError> {
        let cmd = LedCommand {
            mask: 0b101,
            r: 0x12,
            g: 0xAB,
            b: 0xEF,
            brightness: 220,
            mode: LedMode::Pulse,
        };
        let report = encode_pad_led_report(&cmd)?;
        assert_eq!(
            report[0..3],
            [RAW_HID_MAGIC[0], RAW_HID_MAGIC[1], RAW_HID_OP_LED]
        );
        assert_eq!(decode_pad_led_report(&report)?, cmd);

        // Zero mask and out-of-range mask bits fail closed.
        for bad_mask in [0u8, 0x08, 0xFF] {
            let bad = LedCommand {
                mask: bad_mask,
                ..cmd
            };
            assert!(matches!(
                encode_pad_led_report(&bad),
                Err(HwError::InvalidParams(_))
            ));
        }

        // Corrupt mode byte in report fails closed.
        let mut corrupt = report;
        corrupt[8] = 99;
        assert!(matches!(
            decode_pad_led_report(&corrupt),
            Err(HwError::InvalidParams(_))
        ));
        Ok(())
    }

    #[test]
    fn iokit_access_type_and_open_return_classify_precisely() {
        assert_eq!(
            PermissionStatus::from_iokit_access_type(0),
            PermissionStatus::Granted
        );
        assert_eq!(
            PermissionStatus::from_iokit_access_type(1),
            PermissionStatus::Denied
        );
        assert_eq!(
            PermissionStatus::from_iokit_access_type(2),
            PermissionStatus::NotDetermined
        );
        assert_eq!(
            classify_hid_open_return(K_IO_RETURN_NOT_PERMITTED),
            HidOpenError::InputMonitoringDenied
        );
        assert_eq!(
            classify_hid_open_return(-536_870_212),
            HidOpenError::OpenFailed {
                io_return: -536_870_212
            }
        );
    }
}
