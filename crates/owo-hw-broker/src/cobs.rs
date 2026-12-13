//! COBS framing, `< 2 KB` binary `DrawCmd` wire codec, and BLAKE3 PSRAM asset cache
//! for `OwO Terminal` (`VID 0x303A`, `CHARTER.md` §6).

use std::collections::{HashMap, VecDeque};

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};

use crate::error::HwError;
use crate::hash::{blake3_hex, bytes_to_lower_hex, parse_blake3_hex};

/// Strict upper bound on any COBS-framed `DrawCmd` USB packet (strictly `< 2 KB`).
pub const MAX_COBS_PACKET_BYTES: usize = 2_048;

/// Default ESP32-S3 PSRAM asset cache capacity (`4 MiB`).
pub const DEFAULT_PSRAM_BUDGET_BYTES: usize = 4 * 1024 * 1024;

/// Binary wire protocol version for `OwO Terminal` `DrawCmd` COBS packets.
pub const DRAW_WIRE_VERSION: u8 = 1;

const OP_CLEAR: u8 = 0x01;
const OP_FILL_RECT: u8 = 0x02;
const OP_DRAW_RECT: u8 = 0x03;
const OP_BLIT_ASSET: u8 = 0x04;
const OP_DRAW_TEXT: u8 = 0x05;
const OP_SET_BRIGHTNESS: u8 = 0x06;
const OP_PRESENT: u8 = 0x07;
/// Terminal buzzer/tone opcode (`hw.tone`) inside COBS wire version 1.
pub const OP_TONE: u8 = 0x08;

/// Minimum audible tone frequency in Hertz (`20 Hz`, matching `owo_ctl::AudioCmd::PlayTone`).
pub const MIN_TONE_FREQ_HZ: u16 = 20;
/// Maximum audible tone frequency in Hertz (`20 kHz`, matching `owo_ctl::AudioCmd::PlayTone`).
pub const MAX_TONE_FREQ_HZ: u16 = 20_000;
/// Minimum tone duration in milliseconds (`1 ms`).
pub const MIN_TONE_DURATION_MS: u16 = 1;
/// Maximum tone duration in milliseconds (`10 s`, matching `owo_ctl::AudioCmd::PlayTone`).
pub const MAX_TONE_DURATION_MS: u16 = 10_000;
/// Default buzzer PWM duty cycle percentage (`50%` square wave).
pub const DEFAULT_TONE_DUTY: u8 = 50;
/// Minimum valid buzzer PWM duty cycle percentage (`1%`).
pub const MIN_TONE_DUTY: u8 = 1;
/// Maximum valid buzzer PWM duty cycle percentage (`100%`).
pub const MAX_TONE_DUTY: u8 = 100;
/// Default buzzer output volume percentage (`100%`).
pub const DEFAULT_TONE_VOLUME: u8 = 100;
/// Maximum valid buzzer output volume percentage (`100%`).
pub const MAX_TONE_VOLUME: u8 = 100;

const BLIT_FLAG_SRC_X: u8 = 1 << 0;
const BLIT_FLAG_SRC_Y: u8 = 1 << 1;
const BLIT_FLAG_WIDTH: u8 = 1 << 2;
const BLIT_FLAG_HEIGHT: u8 = 1 << 3;
const BLIT_FLAG_KNOWN_MASK: u8 =
    BLIT_FLAG_SRC_X | BLIT_FLAG_SRC_Y | BLIT_FLAG_WIDTH | BLIT_FLAG_HEIGHT;

/// Computes the exact byte length of `cobs_encode(input)` without allocating.
#[must_use]
pub fn cobs_encoded_len(input: &[u8]) -> usize {
    let mut len = 1usize; // initial code byte
    let mut run = 1u8;
    for (idx, &byte) in input.iter().enumerate() {
        if byte == 0 {
            len += 1;
            run = 1;
        } else {
            len += 1;
            run += 1;
            if run == 0xFF && idx + 1 < input.len() {
                len += 1;
                run = 1;
            }
        }
    }
    len + 1 // trailing 0x00 delimiter
}

/// Encodes `input` using canonical Consistent Overhead Byte Stuffing (COBS) with a trailing
/// `0x00` packet delimiter. Encoded bytes before the final delimiter contain zero `0x00` bytes.
#[must_use]
pub fn cobs_encode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(cobs_encoded_len(input));
    let mut code_idx = 0usize;
    out.push(0u8);
    let mut code = 1u8;

    for (idx, &byte) in input.iter().enumerate() {
        if byte == 0 {
            out[code_idx] = code;
            code_idx = out.len();
            out.push(0u8);
            code = 1;
        } else {
            out.push(byte);
            code += 1;
            if code == 0xFF && idx + 1 < input.len() {
                out[code_idx] = code;
                code_idx = out.len();
                out.push(0u8);
                code = 1;
            }
        }
    }
    out[code_idx] = code;
    out.push(0x00);
    out
}

/// Decodes a `0x00`-delimited COBS packet back into its original raw payload.
pub fn cobs_decode(packet: &[u8]) -> Result<Vec<u8>, HwError> {
    let Some((&last, body)) = packet.split_last() else {
        return Err(HwError::InvalidParams("empty COBS packet".into()));
    };
    if last != 0x00 {
        return Err(HwError::InvalidParams(
            "COBS packet missing trailing 0x00 delimiter".into(),
        ));
    }
    if body.is_empty() {
        return Err(HwError::InvalidParams("COBS packet body is empty".into()));
    }

    let mut out = Vec::with_capacity(body.len());
    let mut idx = 0usize;
    while idx < body.len() {
        let code = body[idx];
        if code == 0 {
            return Err(HwError::InvalidParams(
                "COBS packet contains unexpected 0x00 byte inside frame".into(),
            ));
        }
        idx += 1;
        let count = usize::from(code - 1);
        let end = idx.saturating_add(count);
        if end > body.len() {
            return Err(HwError::InvalidParams(
                "COBS packet truncated before code run ended".into(),
            ));
        }
        for &b in &body[idx..end] {
            if b == 0 {
                return Err(HwError::InvalidParams(
                    "COBS packet contains embedded 0x00 byte".into(),
                ));
            }
            out.push(b);
        }
        idx = end;
        if code < 0xFF && idx < body.len() {
            out.push(0x00);
        }
    }
    Ok(out)
}

fn encode_single_draw_cmd(cmd: &DrawCmd, buf: &mut Vec<u8>) -> Result<(), HwError> {
    cmd.validate()?;
    match cmd {
        DrawCmd::Clear { color_rgb565 } => {
            buf.push(OP_CLEAR);
            buf.extend_from_slice(&color_rgb565.to_le_bytes());
        }
        DrawCmd::FillRect {
            x,
            y,
            width,
            height,
            color_rgb565,
        } => {
            buf.push(OP_FILL_RECT);
            buf.extend_from_slice(&x.to_le_bytes());
            buf.extend_from_slice(&y.to_le_bytes());
            buf.extend_from_slice(&width.to_le_bytes());
            buf.extend_from_slice(&height.to_le_bytes());
            buf.extend_from_slice(&color_rgb565.to_le_bytes());
        }
        DrawCmd::DrawRect {
            x,
            y,
            width,
            height,
            color_rgb565,
            stroke_px,
        } => {
            buf.push(OP_DRAW_RECT);
            buf.extend_from_slice(&x.to_le_bytes());
            buf.extend_from_slice(&y.to_le_bytes());
            buf.extend_from_slice(&width.to_le_bytes());
            buf.extend_from_slice(&height.to_le_bytes());
            buf.extend_from_slice(&color_rgb565.to_le_bytes());
            buf.push(*stroke_px);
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
            let digest = parse_blake3_hex(asset_blake3)?;
            buf.push(OP_BLIT_ASSET);
            buf.extend_from_slice(&digest);
            buf.extend_from_slice(&x.to_le_bytes());
            buf.extend_from_slice(&y.to_le_bytes());
            let mut flags = 0u8;
            if src_x.is_some() {
                flags |= BLIT_FLAG_SRC_X;
            }
            if src_y.is_some() {
                flags |= BLIT_FLAG_SRC_Y;
            }
            if width.is_some() {
                flags |= BLIT_FLAG_WIDTH;
            }
            if height.is_some() {
                flags |= BLIT_FLAG_HEIGHT;
            }
            buf.push(flags);
            if let Some(v) = src_x {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            if let Some(v) = src_y {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            if let Some(v) = width {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            if let Some(v) = height {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        DrawCmd::DrawText {
            x,
            y,
            text,
            color_rgb565,
            scale,
        } => {
            let text_bytes = text.as_bytes();
            let text_len = u16::try_from(text_bytes.len())
                .map_err(|_| HwError::InvalidParams("draw_text length exceeds u16".into()))?;
            buf.push(OP_DRAW_TEXT);
            buf.extend_from_slice(&x.to_le_bytes());
            buf.extend_from_slice(&y.to_le_bytes());
            buf.extend_from_slice(&color_rgb565.to_le_bytes());
            buf.push(scale.unwrap_or(1));
            buf.extend_from_slice(&text_len.to_le_bytes());
            buf.extend_from_slice(text_bytes);
        }
        DrawCmd::SetBrightness { level } => {
            buf.push(OP_SET_BRIGHTNESS);
            buf.push(*level);
        }
        DrawCmd::Present => {
            buf.push(OP_PRESENT);
        }
        other => {
            return Err(HwError::InvalidParams(format!(
                "unsupported DrawCmd variant: {other:?}"
            )));
        }
    }
    Ok(())
}

/// Encodes `cmds` into one or more `< 2 KB` (`< 2048` bytes) COBS-framed USB packets in O(N)
/// time with zero intermediate COBS buffers.
pub fn encode_draw_batch_cobs(cmds: &[DrawCmd]) -> Result<Vec<Vec<u8>>, HwError> {
    if cmds.is_empty() {
        return Err(HwError::InvalidParams(
            "draw batch must contain at least one DrawCmd".into(),
        ));
    }

    let mut packets = Vec::new();
    let mut current_raw = Vec::with_capacity(MAX_COBS_PACKET_BYTES);
    current_raw.push(DRAW_WIRE_VERSION);
    current_raw.push(0u8);
    let mut current_count = 0u8;

    let mut cmd_scratch = Vec::with_capacity(64);
    for cmd in cmds {
        cmd_scratch.clear();
        encode_single_draw_cmd(cmd, &mut cmd_scratch)?;

        let prev_len = current_raw.len();
        current_raw.extend_from_slice(&cmd_scratch);
        current_raw[1] = current_count.saturating_add(1);

        let fits_current =
            current_count < u8::MAX && cobs_encoded_len(&current_raw) < MAX_COBS_PACKET_BYTES;
        if fits_current {
            current_count += 1;
            continue;
        }

        // Flush previous packet if it already held commands, then start a fresh packet.
        if current_count > 0 {
            current_raw.truncate(prev_len);
            current_raw[1] = current_count;
            packets.push(cobs_encode(&current_raw));

            current_raw.clear();
            current_raw.push(DRAW_WIRE_VERSION);
            current_raw.push(1);
            current_raw.extend_from_slice(&cmd_scratch);
            current_count = 1;
        }

        let solo_len = cobs_encoded_len(&current_raw);
        if solo_len >= MAX_COBS_PACKET_BYTES {
            return Err(HwError::PacketTooLarge {
                actual: solo_len,
                limit: MAX_COBS_PACKET_BYTES - 1,
            });
        }
    }

    if current_count > 0 {
        current_raw[1] = current_count;
        packets.push(cobs_encode(&current_raw));
    }

    Ok(packets)
}

/// Decodes one `< 2 KB` COBS-framed `DrawCmd` packet back into validated [`DrawCmd`]s.
pub fn decode_draw_packet_cobs(packet: &[u8]) -> Result<Vec<DrawCmd>, HwError> {
    if packet.len() >= MAX_COBS_PACKET_BYTES {
        return Err(HwError::PacketTooLarge {
            actual: packet.len(),
            limit: MAX_COBS_PACKET_BYTES - 1,
        });
    }
    let raw = cobs_decode(packet)?;
    if raw.len() < 2 {
        return Err(HwError::InvalidParams(
            "decoded DrawCmd packet shorter than 2-byte header".into(),
        ));
    }
    if raw[0] != DRAW_WIRE_VERSION {
        return Err(HwError::InvalidParams(format!(
            "unsupported DrawCmd wire version {}",
            raw[0]
        )));
    }
    let count = usize::from(raw[1]);
    if count == 0 {
        return Err(HwError::InvalidParams(
            "DrawCmd packet count must be >= 1".into(),
        ));
    }
    let mut cursor = 2usize;
    let mut cmds = Vec::with_capacity(count);

    for _ in 0..count {
        let op = read_u8(&raw, &mut cursor)?;
        let cmd = match op {
            OP_CLEAR => DrawCmd::Clear {
                color_rgb565: read_u16(&raw, &mut cursor)?,
            },
            OP_FILL_RECT => DrawCmd::FillRect {
                x: read_i16(&raw, &mut cursor)?,
                y: read_i16(&raw, &mut cursor)?,
                width: read_u16(&raw, &mut cursor)?,
                height: read_u16(&raw, &mut cursor)?,
                color_rgb565: read_u16(&raw, &mut cursor)?,
            },
            OP_DRAW_RECT => DrawCmd::DrawRect {
                x: read_i16(&raw, &mut cursor)?,
                y: read_i16(&raw, &mut cursor)?,
                width: read_u16(&raw, &mut cursor)?,
                height: read_u16(&raw, &mut cursor)?,
                color_rgb565: read_u16(&raw, &mut cursor)?,
                stroke_px: read_u8(&raw, &mut cursor)?,
            },
            OP_BLIT_ASSET => {
                let digest = read_slice(&raw, &mut cursor, 32)?;
                let asset_blake3 = bytes_to_lower_hex(digest);
                let x = read_i16(&raw, &mut cursor)?;
                let y = read_i16(&raw, &mut cursor)?;
                let flags = read_u8(&raw, &mut cursor)?;
                if (flags & !BLIT_FLAG_KNOWN_MASK) != 0 {
                    return Err(HwError::InvalidParams(format!(
                        "BlitAsset packet has unknown flag bits 0x{flags:02X}"
                    )));
                }
                let src_x = if (flags & BLIT_FLAG_SRC_X) != 0 {
                    Some(read_u16(&raw, &mut cursor)?)
                } else {
                    None
                };
                let src_y = if (flags & BLIT_FLAG_SRC_Y) != 0 {
                    Some(read_u16(&raw, &mut cursor)?)
                } else {
                    None
                };
                let width = if (flags & BLIT_FLAG_WIDTH) != 0 {
                    Some(read_u16(&raw, &mut cursor)?)
                } else {
                    None
                };
                let height = if (flags & BLIT_FLAG_HEIGHT) != 0 {
                    Some(read_u16(&raw, &mut cursor)?)
                } else {
                    None
                };
                DrawCmd::BlitAsset {
                    asset_blake3,
                    x,
                    y,
                    src_x,
                    src_y,
                    width,
                    height,
                }
            }
            OP_DRAW_TEXT => {
                let x = read_i16(&raw, &mut cursor)?;
                let y = read_i16(&raw, &mut cursor)?;
                let color_rgb565 = read_u16(&raw, &mut cursor)?;
                let scale = read_u8(&raw, &mut cursor)?;
                let text_len = usize::from(read_u16(&raw, &mut cursor)?);
                let bytes = read_slice(&raw, &mut cursor, text_len)?;
                let text = std::str::from_utf8(bytes)
                    .map_err(|err| HwError::InvalidParams(format!("invalid UTF-8 text: {err}")))?
                    .to_owned();
                DrawCmd::DrawText {
                    x,
                    y,
                    text,
                    color_rgb565,
                    scale: Some(scale),
                }
            }
            OP_SET_BRIGHTNESS => DrawCmd::SetBrightness {
                level: read_u8(&raw, &mut cursor)?,
            },
            OP_PRESENT => DrawCmd::Present,
            other => {
                return Err(HwError::InvalidParams(format!(
                    "unknown DrawCmd opcode 0x{other:02X}"
                )));
            }
        };
        cmd.validate()?;
        cmds.push(cmd);
    }

    if cursor != raw.len() {
        return Err(HwError::InvalidParams(format!(
            "trailing {} bytes in DrawCmd packet",
            raw.len() - cursor
        )));
    }
    Ok(cmds)
}

fn read_u8(buf: &[u8], cursor: &mut usize) -> Result<u8, HwError> {
    let &b = buf
        .get(*cursor)
        .ok_or_else(|| HwError::InvalidParams("truncated DrawCmd packet".into()))?;
    *cursor += 1;
    Ok(b)
}

fn read_u16(buf: &[u8], cursor: &mut usize) -> Result<u16, HwError> {
    let bytes = read_slice(buf, cursor, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_i16(buf: &[u8], cursor: &mut usize) -> Result<i16, HwError> {
    let bytes = read_slice(buf, cursor, 2)?;
    Ok(i16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_slice<'a>(buf: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], HwError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| HwError::InvalidParams("DrawCmd cursor overflow".into()))?;
    let slice = buf
        .get(*cursor..end)
        .ok_or_else(|| HwError::InvalidParams("truncated DrawCmd packet".into()))?;
    *cursor = end;
    Ok(slice)
}

/// Validated generic buzzer/tone payload encoded into an `OwO Terminal` COBS packet (`hw.tone`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TonePacket {
    pub freq_hz: u16,
    pub duration_ms: u16,
    pub duty: u8,
    pub volume: u8,
}

impl TonePacket {
    /// Validates bounded tone parameters fail-closed before any encoding or I/O.
    pub fn validate(&self) -> Result<(), HwError> {
        if !(MIN_TONE_FREQ_HZ..=MAX_TONE_FREQ_HZ).contains(&self.freq_hz) {
            return Err(HwError::InvalidParams(format!(
                "hw.tone freq_hz {} outside {MIN_TONE_FREQ_HZ}..={MAX_TONE_FREQ_HZ}",
                self.freq_hz
            )));
        }
        if !(MIN_TONE_DURATION_MS..=MAX_TONE_DURATION_MS).contains(&self.duration_ms) {
            return Err(HwError::InvalidParams(format!(
                "hw.tone duration_ms {} outside {MIN_TONE_DURATION_MS}..={MAX_TONE_DURATION_MS}",
                self.duration_ms
            )));
        }
        if !(MIN_TONE_DUTY..=MAX_TONE_DUTY).contains(&self.duty) {
            return Err(HwError::InvalidParams(format!(
                "hw.tone duty {} outside {MIN_TONE_DUTY}..={MAX_TONE_DUTY}",
                self.duty
            )));
        }
        if self.volume > MAX_TONE_VOLUME {
            return Err(HwError::InvalidParams(format!(
                "hw.tone volume {} exceeds {MAX_TONE_VOLUME}",
                self.volume
            )));
        }
        Ok(())
    }
}

/// Encodes one validated [`TonePacket`] into a `< 2 KB` COBS-framed `OwO Terminal` packet.
pub fn encode_tone_packet_cobs(tone: &TonePacket) -> Result<Vec<u8>, HwError> {
    tone.validate()?;
    let mut raw = Vec::with_capacity(9);
    raw.push(DRAW_WIRE_VERSION);
    raw.push(1u8);
    raw.push(OP_TONE);
    raw.extend_from_slice(&tone.freq_hz.to_le_bytes());
    raw.extend_from_slice(&tone.duration_ms.to_le_bytes());
    raw.push(tone.duty);
    raw.push(tone.volume);
    let encoded = cobs_encode(&raw);
    if encoded.len() >= MAX_COBS_PACKET_BYTES {
        return Err(HwError::PacketTooLarge {
            actual: encoded.len(),
            limit: MAX_COBS_PACKET_BYTES - 1,
        });
    }
    Ok(encoded)
}

/// Decodes and validates one COBS-framed `OwO Terminal` [`TonePacket`].
pub fn decode_tone_packet_cobs(packet: &[u8]) -> Result<TonePacket, HwError> {
    if packet.len() >= MAX_COBS_PACKET_BYTES {
        return Err(HwError::PacketTooLarge {
            actual: packet.len(),
            limit: MAX_COBS_PACKET_BYTES - 1,
        });
    }
    let raw = cobs_decode(packet)?;
    if raw.len() != 9 {
        return Err(HwError::InvalidParams(format!(
            "decoded TonePacket length {} must be 9 bytes",
            raw.len()
        )));
    }
    if raw[0] != DRAW_WIRE_VERSION {
        return Err(HwError::InvalidParams(format!(
            "unsupported TonePacket wire version {}",
            raw[0]
        )));
    }
    if raw[1] != 1 {
        return Err(HwError::InvalidParams(format!(
            "TonePacket command count {} must be 1",
            raw[1]
        )));
    }
    if raw[2] != OP_TONE {
        return Err(HwError::InvalidParams(format!(
            "unexpected TonePacket opcode 0x{:02X}",
            raw[2]
        )));
    }
    let tone = TonePacket {
        freq_hz: u16::from_le_bytes([raw[3], raw[4]]),
        duration_ms: u16::from_le_bytes([raw[5], raw[6]]),
        duty: raw[7],
        volume: raw[8],
    };
    tone.validate()?;
    Ok(tone)
}

/// Validates any `< 2 KB` COBS-framed `OwO Terminal` packet (`DrawCmd` batch or `TonePacket`).
pub fn validate_terminal_packet_cobs(packet: &[u8]) -> Result<(), HwError> {
    if packet.len() >= MAX_COBS_PACKET_BYTES {
        return Err(HwError::PacketTooLarge {
            actual: packet.len(),
            limit: MAX_COBS_PACKET_BYTES - 1,
        });
    }
    let raw = cobs_decode(packet)?;
    if raw.get(2) == Some(&OP_TONE) {
        let _ = decode_tone_packet_cobs(packet)?;
    } else {
        let _ = decode_draw_packet_cobs(packet)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// BLAKE3 PSRAM Asset Cache (ESP32-S3)
// ---------------------------------------------------------------------------

/// Cached RGB565 sprite/tile asset addressed by its canonical BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsramAsset {
    pub width: u16,
    pub height: u16,
    pub pixels_rgb565: Vec<u16>,
}

impl PsramAsset {
    /// Returns the PSRAM byte footprint (`width * height * 2`).
    #[must_use]
    pub const fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(2)
    }
}

/// Outcome returned when uploading an asset into [`PsramAssetCache`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetUploadOutcome {
    pub asset_blake3: String,
    pub width: u16,
    pub height: u16,
    pub bytes: usize,
    pub cache_hit: bool,
    pub used_bytes: usize,
    pub capacity_bytes: usize,
    pub evicted_count: usize,
}

/// Computes the canonical BLAKE3 digest for an RGB565 asset (`width LE || height LE || pixels LE`).
#[must_use]
pub fn compute_asset_blake3(width: u16, height: u16, pixels_rgb565: &[u16]) -> String {
    let mut raw = Vec::with_capacity(4 + pixels_rgb565.len().saturating_mul(2));
    raw.extend_from_slice(&width.to_le_bytes());
    raw.extend_from_slice(&height.to_le_bytes());
    for &px in pixels_rgb565 {
        raw.extend_from_slice(&px.to_le_bytes());
    }
    blake3_hex(&raw)
}

/// Bounded LRU PSRAM asset cache keyed by canonical BLAKE3 hex digest.
#[derive(Debug)]
pub struct PsramAssetCache {
    capacity_bytes: usize,
    used_bytes: usize,
    entries: HashMap<String, PsramAsset>,
    lru_order: VecDeque<String>,
}

impl Default for PsramAssetCache {
    fn default() -> Self {
        Self::new(DEFAULT_PSRAM_BUDGET_BYTES)
    }
}

impl PsramAssetCache {
    /// Creates a new PSRAM cache bounded at `capacity_bytes`.
    #[must_use]
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity_bytes,
            used_bytes: 0,
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
        }
    }

    #[must_use]
    pub const fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    #[must_use]
    pub const fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Inserts or touches an RGB565 asset by its BLAKE3 content hash, evicting LRU entries
    /// if necessary to stay strictly within `capacity_bytes`.
    pub fn upload_rgb565(
        &mut self,
        width: u16,
        height: u16,
        pixels_rgb565: Vec<u16>,
    ) -> Result<AssetUploadOutcome, HwError> {
        if width == 0 || height == 0 {
            return Err(HwError::InvalidParams(
                "PSRAM asset dimensions must be >= 1x1".into(),
            ));
        }
        let expected_pixels = usize::from(width)
            .checked_mul(usize::from(height))
            .ok_or_else(|| HwError::InvalidParams("PSRAM asset dimension overflow".into()))?;
        if pixels_rgb565.len() != expected_pixels {
            return Err(HwError::InvalidParams(format!(
                "PSRAM asset pixel count {} does not match {}x{} ({expected_pixels})",
                pixels_rgb565.len(),
                width,
                height
            )));
        }
        let byte_len = expected_pixels
            .checked_mul(2)
            .ok_or_else(|| HwError::InvalidParams("PSRAM asset byte length overflow".into()))?;
        if byte_len > self.capacity_bytes {
            return Err(HwError::InvalidParams(format!(
                "PSRAM asset size {byte_len} exceeds total cache capacity {}",
                self.capacity_bytes
            )));
        }

        let digest = compute_asset_blake3(width, height, &pixels_rgb565);
        if self.entries.contains_key(&digest) {
            self.touch(&digest);
            return Ok(AssetUploadOutcome {
                asset_blake3: digest,
                width,
                height,
                bytes: byte_len,
                cache_hit: true,
                used_bytes: self.used_bytes,
                capacity_bytes: self.capacity_bytes,
                evicted_count: 0,
            });
        }

        let mut evicted_count = 0usize;
        while self.used_bytes.saturating_add(byte_len) > self.capacity_bytes {
            let Some(oldest) = self.lru_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.byte_len());
                evicted_count += 1;
            }
        }

        let asset = PsramAsset {
            width,
            height,
            pixels_rgb565,
        };
        self.used_bytes = self.used_bytes.saturating_add(byte_len);
        self.entries.insert(digest.clone(), asset);
        self.lru_order.push_back(digest.clone());

        Ok(AssetUploadOutcome {
            asset_blake3: digest,
            width,
            height,
            bytes: byte_len,
            cache_hit: false,
            used_bytes: self.used_bytes,
            capacity_bytes: self.capacity_bytes,
            evicted_count,
        })
    }

    #[must_use]
    pub fn contains(&self, blake3: &str) -> bool {
        self.entries.contains_key(blake3)
    }

    /// Looks up an asset by BLAKE3 digest without mutating LRU order.
    #[must_use]
    pub fn get(&self, blake3: &str) -> Option<&PsramAsset> {
        self.entries.get(blake3)
    }

    /// Looks up an asset by BLAKE3 digest and refreshes its LRU recency.
    pub fn get_touch(&mut self, blake3: &str) -> Option<&PsramAsset> {
        if self.entries.contains_key(blake3) {
            self.touch(blake3);
            self.entries.get(blake3)
        } else {
            None
        }
    }

    fn touch(&mut self, digest: &str) {
        if let Some(pos) = self.lru_order.iter().position(|k| k == digest) {
            let _ = self.lru_order.remove(pos);
        }
        self.lru_order.push_back(digest.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cobs_round_trips_zero_heavy_exact_254_and_long_payloads() -> Result<(), HwError> {
        let exact_254 = [0xABu8; 254];
        let cases: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0, 0],
            &[1, 2, 0, 3, 4],
            &exact_254,
            &[0xFF; 260],
        ];
        for &case in cases {
            let encoded = cobs_encode(case);
            assert_eq!(encoded.len(), cobs_encoded_len(case));
            assert_eq!(encoded.last(), Some(&0));
            assert!(!encoded[..encoded.len() - 1].contains(&0));
            let decoded = cobs_decode(&encoded)?;
            assert_eq!(decoded, case);
        }
        // Canonical COBS encodes exact 254 non-zero bytes in 256 bytes (code + 254 + 0x00).
        assert_eq!(cobs_encode(&exact_254).len(), 256);
        Ok(())
    }

    #[test]
    fn cobs_and_draw_decoders_reject_corrupt_packets_fail_closed() {
        assert!(cobs_decode(&[]).is_err());
        assert!(cobs_decode(&[0x00]).is_err());
        assert!(cobs_decode(&[0x02, 0x11]).is_err()); // missing delimiter
        assert!(cobs_decode(&[0x05, 0x11, 0x00]).is_err()); // truncated run
        assert!(cobs_decode(&[0x03, 0x00, 0x11, 0x00]).is_err()); // embedded NUL

        // Zero command count rejected.
        assert!(decode_draw_packet_cobs(&cobs_encode(&[DRAW_WIRE_VERSION, 0])).is_err());
        // Unsupported version rejected.
        assert!(decode_draw_packet_cobs(&cobs_encode(&[99, 1, OP_PRESENT])).is_err());
        // Unknown opcode rejected.
        assert!(decode_draw_packet_cobs(&cobs_encode(&[DRAW_WIRE_VERSION, 1, 0xEE])).is_err());
        // Trailing bytes rejected.
        assert!(
            decode_draw_packet_cobs(&cobs_encode(&[DRAW_WIRE_VERSION, 1, OP_PRESENT, 0x42]))
                .is_err()
        );
        // Oversized packet >= 2048 bytes rejected.
        let mut oversized = vec![0x01u8; MAX_COBS_PACKET_BYTES];
        oversized[MAX_COBS_PACKET_BYTES - 1] = 0x00;
        assert!(matches!(
            decode_draw_packet_cobs(&oversized),
            Err(HwError::PacketTooLarge { .. })
        ));
        // Unknown BlitAsset upper flag bits rejected.
        let mut bad_blit = vec![DRAW_WIRE_VERSION, 1, OP_BLIT_ASSET];
        bad_blit.extend_from_slice(&[0x11u8; 32]);
        bad_blit.extend_from_slice(&0i16.to_le_bytes());
        bad_blit.extend_from_slice(&0i16.to_le_bytes());
        bad_blit.push(0x80); // unknown bit
        assert!(decode_draw_packet_cobs(&cobs_encode(&bad_blit)).is_err());
    }

    #[test]
    fn draw_batch_cobs_splits_strictly_under_2kb() -> Result<(), HwError> {
        let mut cmds = Vec::new();
        for i in 0..120i16 {
            cmds.push(DrawCmd::DrawText {
                x: i,
                y: 20,
                text: "0123456789abcdef0123456789abcdef".to_owned(),
                color_rgb565: 0xFFFF,
                scale: Some(1),
            });
        }
        cmds.push(DrawCmd::Present);

        let packets = encode_draw_batch_cobs(&cmds)?;
        assert!(
            packets.len() >= 2,
            "large batch must split into < 2 KB packets"
        );
        let mut decoded_all = Vec::new();
        for pkt in &packets {
            assert!(
                pkt.len() < MAX_COBS_PACKET_BYTES,
                "packet size {} must be strictly < {MAX_COBS_PACKET_BYTES}",
                pkt.len()
            );
            decoded_all.extend(decode_draw_packet_cobs(pkt)?);
        }
        assert_eq!(decoded_all, cmds);
        Ok(())
    }

    #[test]
    fn psram_cache_deduplicates_by_blake3_and_evicts_lru() -> Result<(), HwError> {
        let mut cache = PsramAssetCache::new(16); // holds two 2x2 RGB565 assets (8 B each)
        let first = cache.upload_rgb565(2, 2, vec![0xF800; 4])?;
        assert!(!first.cache_hit);
        assert_eq!(first.used_bytes, 8);

        let repeat = cache.upload_rgb565(2, 2, vec![0xF800; 4])?;
        assert!(repeat.cache_hit);
        assert_eq!(repeat.asset_blake3, first.asset_blake3);

        let second = cache.upload_rgb565(2, 2, vec![0x07E0; 4])?;
        assert!(!second.cache_hit);
        assert_eq!(second.used_bytes, 16);

        // Touch `first` so `second` becomes LRU.
        assert!(cache.get_touch(&first.asset_blake3).is_some());
        let third = cache.upload_rgb565(2, 2, vec![0x001F; 4])?;
        assert_eq!(third.evicted_count, 1);
        assert!(cache.get(&first.asset_blake3).is_some());
        assert!(cache.get(&second.asset_blake3).is_none());
        assert!(cache.get(&third.asset_blake3).is_some());
        Ok(())
    }

    #[test]
    fn tone_packet_cobs_round_trips_and_rejects_out_of_range_values() -> Result<(), HwError> {
        let tone = TonePacket {
            freq_hz: 880,
            duration_ms: 250,
            duty: DEFAULT_TONE_DUTY,
            volume: 75,
        };
        let encoded = encode_tone_packet_cobs(&tone)?;
        assert!(encoded.len() < MAX_COBS_PACKET_BYTES);
        assert_eq!(decode_tone_packet_cobs(&encoded)?, tone);
        validate_terminal_packet_cobs(&encoded)?;

        // Out-of-range frequency/duration/duty/volume rejected fail-closed.
        for bad in [
            TonePacket {
                freq_hz: 0,
                duration_ms: 100,
                duty: 50,
                volume: 100,
            },
            TonePacket {
                freq_hz: MAX_TONE_FREQ_HZ + 1,
                duration_ms: 100,
                duty: 50,
                volume: 100,
            },
            TonePacket {
                freq_hz: 440,
                duration_ms: 0,
                duty: 50,
                volume: 100,
            },
            TonePacket {
                freq_hz: 440,
                duration_ms: MAX_TONE_DURATION_MS + 1,
                duty: 50,
                volume: 100,
            },
            TonePacket {
                freq_hz: 440,
                duration_ms: 100,
                duty: 0,
                volume: 100,
            },
            TonePacket {
                freq_hz: 440,
                duration_ms: 100,
                duty: 101,
                volume: 100,
            },
            TonePacket {
                freq_hz: 440,
                duration_ms: 100,
                duty: 50,
                volume: 101,
            },
        ] {
            assert!(matches!(
                encode_tone_packet_cobs(&bad),
                Err(HwError::InvalidParams(_))
            ));
        }
        Ok(())
    }
}
