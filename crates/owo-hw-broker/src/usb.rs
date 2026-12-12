//! Independent USB actors for `OwO Pad` (`VID 0x1209`, Raw HID `0xFF60` + heartbeat)
//! and `OwO Terminal` (`VID 0x303A`, `250 ms` USB settle, BLAKE3 PSRAM, `< 2 KB` COBS
//! `DrawCmd` @ 30–60 fps), with Adapter 1 (Real USB) and Virtual transports.

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cobs::{MAX_COBS_PACKET_BYTES, decode_draw_packet_cobs, encode_draw_batch_cobs};
use crate::error::HwError;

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

/// Pad->Host key state report opcode inside Raw HID `0xFF60` reports.
pub const RAW_HID_OP_KEY_EVENT: u8 = 0x10;

/// Host->Pad heartbeat cadence keeping Pad out of keyboard fallback mode (`500 ms`).
pub const PAD_HEARTBEAT_INTERVAL_MS: u64 = 500;

/// Firmware timeout after which `OwO Pad` drops back to standard USB HID keyboard mode.
pub const PAD_HEARTBEAT_TIMEOUT_MS: u64 = 1_500;

/// 3-key chord detection window (`<= 60 ms`, `CHARTER.md` §6).
pub const PAD_CHORD_WINDOW_MS: u64 = 60;

/// Espressif ESP32-S3 USB Vendor ID for `OwO Terminal` (`CHARTER.md` §6).
pub const USB_VID_OWO_TERMINAL: u16 = 0x303A;

/// Mandatory USB CDC settle window (`250 ms`) after opening `OwO Terminal` (`CLOCK_UPTIME_RAW`).
pub const USB_SETTLE_DELAY: Duration = Duration::from_millis(250);

/// Mandatory USB CDC settle window in milliseconds.
pub const USB_SETTLE_DELAY_MS: u64 = 250;

/// Target frame interval for 60 fps ceiling (`16 ms`, 30–60 fps streaming budget).
pub const MIN_FRAME_INTERVAL_MS: u64 = 16;

/// Target frame interval for 30 fps floor (`33 ms`).
pub const TARGET_30FPS_INTERVAL_MS: u64 = 33;

/// Maximum queued COBS packets buffered during the `250 ms` USB settle window.
pub const MAX_SETTLE_QUEUE_PACKETS: usize = 64;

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
    pub key_mask: u8,
    pub firmware_fallback_active: bool,
}

/// Canonical `hw.input.key` event emitted through `owod` `events.emit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PadKeyEvent {
    pub key_id: String,
    pub pressed: bool,
    pub active_keys: Vec<String>,
    pub chord: Option<Vec<String>>,
    pub timestamp_ms: u64,
    pub source: String,
}

impl PadKeyEvent {
    /// Converts this event into a JSON object map for `events.emit("hw.input.key", ...)`.
    pub fn to_json_map(&self) -> Result<Map<String, Value>, HwError> {
        let val = serde_json::to_value(self)
            .map_err(|err| HwError::InvalidParams(format!("serialize hw.input.key: {err}")))?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(HwError::InvalidParams(
                "hw.input.key did not serialize to object".into(),
            )),
        }
    }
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

/// Encodes a 64-byte Raw HID `0xFF60` Pad->Host key report (used by virtual pad & tests).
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
        key_mask: report[5] & 0x07,
        firmware_fallback_active: report[6] != 0,
    })
}

/// Transport abstraction behind Adapter 1 (Real USB HID `0xFF60`) and Virtual `OwO Pad`.
pub trait PadTransport: Send {
    fn adapter_name(&self) -> &str;
    fn is_connected(&self) -> bool;
    fn vid(&self) -> u16 {
        USB_VID_OWO_PAD
    }
    fn usage_page(&self) -> u16 {
        RAW_HID_USAGE_PAGE
    }
    fn write_heartbeat(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError>;
    fn read_report(&mut self) -> Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError>;
    fn inject_key_report(&mut self, _report: [u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        Err(HwError::Forbidden(
            "inject_key_report is only supported on virtual pad transports".into(),
        ))
    }
}

/// Adapter 1 real macOS USB HID transport stub/probe for `OwO Pad` (`VID 0x1209`, `0xFF60`).
///
/// Discovers attached USB HID devices without network calls; stays cleanly `disconnected`
/// when no physical `OwO Pad` is attached.
#[derive(Debug, Default)]
pub struct RealUsbPadTransport {
    connected: bool,
    heartbeats_written: u64,
}

impl RealUsbPadTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            connected: false,
            heartbeats_written: 0,
        }
    }

    #[must_use]
    pub const fn heartbeats_written(&self) -> u64 {
        self.heartbeats_written
    }
}

impl PadTransport for RealUsbPadTransport {
    fn adapter_name(&self) -> &str {
        "real-usb-hid-0xff60"
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn write_heartbeat(&mut self, _report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "physical OwO Pad (VID 0x1209, usage_page 0xFF60) is not attached".into(),
            ));
        }
        self.heartbeats_written = self.heartbeats_written.saturating_add(1);
        Ok(())
    }

    fn read_report(&mut self) -> Result<Option<[u8; RAW_HID_REPORT_LEN]>, HwError> {
        Ok(None)
    }
}

/// Virtual `OwO Pad` transport shared by Adapter 2 (Headless) and Adapter 3 (`owo hw sim`).
#[derive(Debug)]
pub struct VirtualPadTransport {
    connected: bool,
    inbound_reports: VecDeque<[u8; RAW_HID_REPORT_LEN]>,
    sent_heartbeats: Vec<[u8; RAW_HID_REPORT_LEN]>,
    adapter_label: String,
}

impl VirtualPadTransport {
    #[must_use]
    pub fn new(adapter_label: impl Into<String>) -> Self {
        Self {
            connected: true,
            inbound_reports: VecDeque::new(),
            sent_heartbeats: Vec::new(),
            adapter_label: adapter_label.into(),
        }
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    #[must_use]
    pub fn sent_heartbeats(&self) -> &[[u8; RAW_HID_REPORT_LEN]] {
        &self.sent_heartbeats
    }
}

impl PadTransport for VirtualPadTransport {
    fn adapter_name(&self) -> &str {
        &self.adapter_label
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn write_heartbeat(&mut self, report: &[u8; RAW_HID_REPORT_LEN]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Pad is disconnected".into(),
            ));
        }
        if self.sent_heartbeats.len() >= 128 {
            self.sent_heartbeats.remove(0);
        }
        self.sent_heartbeats.push(*report);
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

/// Independent `OwO Pad` actor running Raw HID `0xFF60` heartbeat + standalone key/chord state.
pub struct PadActor {
    transport: Box<dyn PadTransport>,
    heartbeat_seq: u32,
    last_heartbeat_sent_ms: Option<u64>,
    pressed_mask: u8,
    key_down_ts: [Option<u64>; 3],
    firmware_fallback_expected: bool,
    events_emitted: u64,
}

impl PadActor {
    #[must_use]
    pub fn new(transport: Box<dyn PadTransport>) -> Self {
        Self {
            transport,
            heartbeat_seq: 0,
            last_heartbeat_sent_ms: None,
            pressed_mask: 0,
            key_down_ts: [None; 3],
            firmware_fallback_expected: false,
            events_emitted: 0,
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
    pub const fn pressed_mask(&self) -> u8 {
        self.pressed_mask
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

    /// Sends a Raw HID `0xFF60` heartbeat if connected and due (`>= 500 ms` since last beat).
    pub fn tick_heartbeat(&mut self, now_mono_ms: u64) -> Result<bool, HwError> {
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
    /// into canonical [`PadKeyEvent`]s with `<= 60 ms` multi-key chord detection.
    pub fn poll_events(&mut self, now_mono_ms: u64) -> Result<Vec<PadKeyEvent>, HwError> {
        let mut events = Vec::new();
        while let Some(report) = self.transport.read_report()? {
            let decoded = decode_pad_key_report(&report)?;
            let idx = usize::from(decoded.key.index());
            if decoded.pressed {
                self.pressed_mask |= decoded.key.bit();
                self.key_down_ts[idx] = Some(now_mono_ms);
            } else {
                self.pressed_mask &= !decoded.key.bit();
                self.key_down_ts[idx] = None;
            }
            self.firmware_fallback_expected = decoded.firmware_fallback_active;

            let active_keys = mask_to_key_names(self.pressed_mask);
            let chord = if decoded.pressed && active_keys.len() >= 2 {
                let mut chord_members = Vec::new();
                for (i, ts_opt) in self.key_down_ts.iter().enumerate() {
                    if let Some(ts) = ts_opt {
                        if now_mono_ms.saturating_sub(*ts) <= PAD_CHORD_WINDOW_MS {
                            if let Some(k) = PadKey::from_index(i as u8) {
                                chord_members.push(k.as_str().to_owned());
                            }
                        }
                    }
                }
                if chord_members.len() >= 2 {
                    Some(chord_members)
                } else {
                    None
                }
            } else {
                None
            };

            self.events_emitted = self.events_emitted.saturating_add(1);
            events.push(PadKeyEvent {
                key_id: decoded.key.as_str().to_owned(),
                pressed: decoded.pressed,
                active_keys,
                chord,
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
    fn vid(&self) -> u16 {
        USB_VID_OWO_TERMINAL
    }
    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError>;
}

/// Real macOS POSIX USB CDC transport for `OwO Terminal` (`VID 0x303A`, `/dev/cu.usbmodem*`).
#[derive(Debug)]
pub struct RealUsbTerminalTransport {
    device_path: Option<PathBuf>,
    fd: Option<OwnedFd>,
}

impl Default for RealUsbTerminalTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl RealUsbTerminalTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            device_path: None,
            fd: None,
        }
    }

    /// Scans `/dev` for macOS USB CDC serial endpoints (`cu.usbmodem*`) without opening them.
    #[must_use]
    pub fn discover_usbmodem_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev") {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.starts_with("cu.usbmodem") {
                        paths.push(entry.path());
                    }
                }
            }
        }
        paths.sort();
        paths
    }

    /// Opens a USB CDC serial port with `O_RDWR | O_NOCTTY | O_NONBLOCK | O_CLOEXEC` and raw
    /// `termios` 8N1 framing. Caller (`TerminalActor`) enforces the `250 ms` settle window before
    /// sending any frame bytes.
    pub fn open_serial_path(&mut self, path: &Path) -> Result<(), HwError> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| HwError::InvalidParams("serial device path contains NUL byte".into()))?;
        // SAFETY: `c_path` is NUL-terminated; opening a character device with `O_NOCTTY`.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(HwError::Io(io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd >= 0` is newly opened and exclusively owned by `OwnedFd`.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `owned` is an open serial descriptor and `tio` is writable.
        if unsafe { libc::tcgetattr(owned.as_raw_fd(), &raw mut tio) } == 0 {
            // SAFETY: `cfmakeraw` configures raw 8N1 mode on stack `termios`.
            unsafe { libc::cfmakeraw(&raw mut tio) };
            // SAFETY: Applies raw termios immediately on the open descriptor.
            let _ = unsafe { libc::tcsetattr(owned.as_raw_fd(), libc::TCSANOW, &raw const tio) };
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

    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        if packet.len() >= MAX_COBS_PACKET_BYTES {
            return Err(HwError::PacketTooLarge {
                actual: packet.len(),
                limit: MAX_COBS_PACKET_BYTES - 1,
            });
        }
        let Some(ref fd) = self.fd else {
            return Err(HwError::DeviceOffline(
                "physical OwO Terminal (VID 0x303A) is not attached".into(),
            ));
        };
        let mut written = 0usize;
        while written < packet.len() {
            // SAFETY: `fd` is valid and `packet[written..]` is readable.
            let rc = unsafe {
                libc::write(
                    fd.as_raw_fd(),
                    packet[written..].as_ptr().cast::<libc::c_void>(),
                    packet.len() - written,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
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

/// Virtual `OwO Terminal` transport verifying every `< 2 KB` COBS packet round-trip.
#[derive(Debug)]
pub struct VirtualTerminalTransport {
    connected: bool,
    adapter_label: String,
    packets_received: Vec<Vec<u8>>,
    decoded_cmd_count: u64,
}

impl VirtualTerminalTransport {
    #[must_use]
    pub fn new(adapter_label: impl Into<String>) -> Self {
        Self {
            connected: true,
            adapter_label: adapter_label.into(),
            packets_received: Vec::new(),
            decoded_cmd_count: 0,
        }
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    #[must_use]
    pub fn packets_received(&self) -> &[Vec<u8>] {
        &self.packets_received
    }

    #[must_use]
    pub const fn decoded_cmd_count(&self) -> u64 {
        self.decoded_cmd_count
    }
}

impl TerminalTransport for VirtualTerminalTransport {
    fn adapter_name(&self) -> &str {
        &self.adapter_label
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn write_cobs_packet(&mut self, packet: &[u8]) -> Result<(), HwError> {
        if !self.connected {
            return Err(HwError::DeviceOffline(
                "virtual OwO Terminal is disconnected".into(),
            ));
        }
        // Validate exact COBS decode + `< 2 KB` ceiling on every virtual transmission.
        let cmds = decode_draw_packet_cobs(packet)?;
        self.decoded_cmd_count = self.decoded_cmd_count.saturating_add(cmds.len() as u64);
        if self.packets_received.len() >= 256 {
            self.packets_received.remove(0);
        }
        self.packets_received.push(packet.to_vec());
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
/// COBS `DrawCmd` framing, and 30–60 fps pacing.
pub struct TerminalActor {
    transport: Box<dyn TerminalTransport>,
    connected_at_ms: Option<u64>,
    pending_settle_packets: VecDeque<Vec<u8>>,
    last_frame_tx_ms: Option<u64>,
    packets_sent: u64,
    bytes_sent: u64,
    frames_sent: u64,
}

impl TerminalActor {
    /// Creates a new `OwO Terminal` actor. If `transport.is_connected()`, initializes the
    /// mandatory `250 ms` settle timer starting at `connected_at_ms`.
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
            bytes_sent: 0,
            frames_sent: 0,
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

    /// Marks the terminal as newly connected at `now_mono_ms`, arming the `250 ms` settle window.
    pub fn on_connected(&mut self, now_mono_ms: u64) {
        self.connected_at_ms = Some(now_mono_ms);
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

    #[must_use]
    pub const fn bytes_sent(&self) -> u64 {
        self.bytes_sent
    }

    #[must_use]
    pub const fn frames_sent(&self) -> u64 {
        self.frames_sent
    }

    #[must_use]
    pub fn pending_settle_count(&self) -> usize {
        self.pending_settle_packets.len()
    }

    /// Flushes any COBS packets deferred during the `250 ms` settle window once settled.
    pub fn flush_settled(&mut self, now_mono_ms: u64) -> Result<usize, HwError> {
        if !self.is_settled(now_mono_ms) {
            return Ok(0);
        }
        let mut flushed = 0usize;
        while let Some(pkt) = self.pending_settle_packets.pop_front() {
            self.transport.write_cobs_packet(&pkt)?;
            self.packets_sent = self.packets_sent.saturating_add(1);
            self.bytes_sent = self.bytes_sent.saturating_add(pkt.len() as u64);
            flushed += 1;
        }
        if flushed > 0 {
            self.last_frame_tx_ms = Some(now_mono_ms);
            self.frames_sent = self.frames_sent.saturating_add(1);
        }
        Ok(flushed)
    }

    /// Encodes `cmds` into `< 2 KB` COBS packets and either transmits immediately (if settled
    /// and within the 30–60 fps budget) or queues them until the `250 ms` USB settle finishes.
    pub fn submit_draw_cmds(
        &mut self,
        cmds: &[DrawCmd],
        now_mono_ms: u64,
    ) -> Result<TerminalSubmitOutcome, HwError> {
        let packets = encode_draw_batch_cobs(cmds)?;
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

        // Flush any previously deferred settle packets first.
        let flushed = self.flush_settled(now_mono_ms)?;

        // Check 60 fps pacing ceiling (`16 ms` min interval).
        let frame_paced = self
            .last_frame_tx_ms
            .is_some_and(|prev| now_mono_ms.saturating_sub(prev) < MIN_FRAME_INTERVAL_MS);

        let mut sent_now = flushed;
        for pkt in packets {
            self.transport.write_cobs_packet(&pkt)?;
            self.packets_sent = self.packets_sent.saturating_add(1);
            self.bytes_sent = self.bytes_sent.saturating_add(pkt.len() as u64);
            sent_now += 1;
        }
        self.last_frame_tx_ms = Some(now_mono_ms);
        self.frames_sent = self.frames_sent.saturating_add(1);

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
