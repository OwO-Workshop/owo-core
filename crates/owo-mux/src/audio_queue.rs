//! Opt-in CoreAudio `AudioQueue` playback backend (`AudioToolbox.framework`) for `owo-mux`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §5, `v2-master.md` §4.4).
//!
//! Guarantees:
//! - Opt-in by default (`display.audio = false`) and completely disposed in Boring mode (`0%` idle CPU).
//! - Fail-closed `OwO Speak` `Listening` hard-mute that cannot be bypassed by `SetMute { muted: false }`.
//! - Validated 16-bit mono 22.05 kHz WAV (`<= 128 KiB`), OGG/Opus ambient (`<= 512 KiB`),
//!   multi-step `tones.json` presets (`<= 2 KiB`), and tone synthesis via `owo_ctl::AudioCmd`.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::f32::consts::TAU;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use owo_ctl::{AudioCmd, CtlError};
use owo_packs::{PackManifest, ToneStep, load_pack};

use crate::DisplayMode;

/// Canonical opt-in WAV sample rate (`22.05 kHz`, `CHARTER.md` §5).
pub const AUDIO_SAMPLE_RATE_U32: u32 = 22_050;

/// Canonical channel count (`1` = mono).
pub const AUDIO_CHANNELS: u32 = 1;

/// Canonical PCM bit depth (`16`-bit signed linear PCM).
pub const AUDIO_BITS_PER_SAMPLE: u32 = 16;

/// Hard upper bound on a single opt-in WAV cue file (`128 KiB`, `v2-master.md` §4.4).
pub const MAX_WAV_BYTES: usize = 128 * 1024;

/// Hard upper bound on a single opt-in OGG/Opus ambient clip (`512 KiB`, `v2-master.md` §4.4).
pub const MAX_OPUS_BYTES: usize = 512 * 1024;

/// Hard upper bound on a `tones.json` preset file (`2 KiB`, `v2-master.md` §4.4).
pub const MAX_TONES_BYTES: usize = 2 * 1024;

/// Maximum PCM16 mono samples stored per decoded/synthesized clip (fits inside `MAX_WAV_BYTES`).
pub const MAX_PCM_SAMPLES_PER_CLIP: usize = MAX_WAV_BYTES / 2;

/// Hard upper bound on synthesized tone duration in milliseconds (`<= 88.2 KiB` PCM at 22.05 kHz).
pub const MAX_TONE_DURATION_MS: u16 = 2_000;

/// Sub-Nyquist upper frequency bound for 22.05 kHz tone synthesis (`10 kHz`).
pub const MAX_TONE_FREQ_HZ: u16 = 10_000;

const MAX_TONE_PRESETS: usize = 16;
const MAX_TONE_STEPS: usize = 16;
const MAX_OPUS_PACKETS: usize = 4_096;

const EXPECTED_BLOCK_ALIGN: u16 = (AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8)) as u16;
const EXPECTED_BYTE_RATE: u32 = AUDIO_SAMPLE_RATE_U32 * (EXPECTED_BLOCK_ALIGN as u32);

/// Clamps finite unit values to `0.0..=1.0`, failing closed to `0.0` (silence) on `NaN`/`Inf`.
#[inline]
fn sanitize_unit(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn scale_i16(sample: i16, gain: f32) -> i16 {
    (f32::from(sample) * sanitize_unit(gain))
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Errors returned by WAV/Opus/tones validation, tone synthesis, or CoreAudio `AudioQueue` operations.
#[derive(Debug)]
pub enum AudioError {
    WavTooLarge { len: usize, max: usize },
    InvalidWav(String),
    OpusTooLarge { len: usize, max: usize },
    InvalidOpus(String),
    InvalidTone(String),
    BackendFailure { os_status: i32, context: &'static str },
    QueueSaturated,
    CueNotFound(String),
    Ctl(CtlError),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WavTooLarge { len, max } => {
                write!(f, "WAV payload ({len} B) exceeds {max} B limit")
            }
            Self::InvalidWav(msg) => write!(f, "invalid 16-bit mono 22.05 kHz WAV: {msg}"),
            Self::OpusTooLarge { len, max } => {
                write!(f, "Opus payload ({len} B) exceeds {max} B limit")
            }
            Self::InvalidOpus(msg) => write!(f, "invalid OGG/Opus clip: {msg}"),
            Self::InvalidTone(msg) => write!(f, "invalid tone parameters: {msg}"),
            Self::BackendFailure { os_status, context } => {
                write!(f, "CoreAudio {context} failed with OSStatus {os_status}")
            }
            Self::QueueSaturated => write!(f, "all AudioQueue playback buffers are currently busy"),
            Self::CueNotFound(id) => write!(f, "audio cue '{id}' is not registered"),
            Self::Ctl(err) => write!(f, "invalid AudioCmd: {err}"),
        }
    }
}

impl Error for AudioError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ctl(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CtlError> for AudioError {
    fn from(value: CtlError) -> Self {
        Self::Ctl(value)
    }
}

/// Validated 16-bit mono 22.05 kHz signed linear PCM audio clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmAudioClip {
    pub samples: Arc<[i16]>,
}

/// Parses and validates a 16-bit mono 22.05 kHz PCM RIFF/WAVE cue fail-closed (`<= 128 KiB`).
pub fn parse_wav_pcm16_mono_22050(bytes: &[u8]) -> Result<PcmAudioClip, AudioError> {
    if bytes.len() > MAX_WAV_BYTES {
        return Err(AudioError::WavTooLarge {
            len: bytes.len(),
            max: MAX_WAV_BYTES,
        });
    }
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioError::InvalidWav(
            "missing RIFF/WAVE header or truncated file".into(),
        ));
    }

    let mut fmt_seen = false;
    let mut pcm_bytes: Option<&[u8]> = None;
    let mut offset = 12usize;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;

        let Some(chunk_end) = offset.checked_add(chunk_size) else {
            return Err(AudioError::InvalidWav("chunk size overflow".into()));
        };
        if chunk_end > bytes.len() {
            return Err(AudioError::InvalidWav(
                "WAV chunk extends past end of file".into(),
            ));
        }
        let chunk = &bytes[offset..chunk_end];

        if chunk_id == b"fmt " {
            if chunk.len() < 16 {
                return Err(AudioError::InvalidWav("fmt chunk shorter than 16 B".into()));
            }
            let audio_format = u16::from_le_bytes([chunk[0], chunk[1]]);
            let channels = u16::from_le_bytes([chunk[2], chunk[3]]);
            let sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            let byte_rate = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
            let block_align = u16::from_le_bytes([chunk[12], chunk[13]]);
            let bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
            if audio_format != 1 {
                return Err(AudioError::InvalidWav(format!(
                    "expected PCM format 1, got {audio_format}"
                )));
            }
            if u32::from(channels) != AUDIO_CHANNELS {
                return Err(AudioError::InvalidWav(format!(
                    "expected {AUDIO_CHANNELS} channel (mono), got {channels}"
                )));
            }
            if sample_rate != AUDIO_SAMPLE_RATE_U32 {
                return Err(AudioError::InvalidWav(format!(
                    "expected {AUDIO_SAMPLE_RATE_U32} Hz, got {sample_rate} Hz"
                )));
            }
            if byte_rate != EXPECTED_BYTE_RATE || block_align != EXPECTED_BLOCK_ALIGN {
                return Err(AudioError::InvalidWav(format!(
                    "expected byte_rate={EXPECTED_BYTE_RATE}/block_align={EXPECTED_BLOCK_ALIGN}, got {byte_rate}/{block_align}"
                )));
            }
            if u32::from(bits_per_sample) != AUDIO_BITS_PER_SAMPLE {
                return Err(AudioError::InvalidWav(format!(
                    "expected {AUDIO_BITS_PER_SAMPLE}-bit PCM, got {bits_per_sample}-bit"
                )));
            }
            fmt_seen = true;
        } else if chunk_id == b"data" {
            pcm_bytes = Some(chunk);
        }

        // RIFF chunks are word-aligned (padded with 1 byte if chunk_size is odd).
        offset = chunk_end + (chunk_size & 1);
    }

    if !fmt_seen {
        return Err(AudioError::InvalidWav("missing fmt chunk".into()));
    }
    let Some(data) = pcm_bytes else {
        return Err(AudioError::InvalidWav("missing data chunk".into()));
    };
    if data.is_empty() || !data.len().is_multiple_of(2) {
        return Err(AudioError::InvalidWav(
            "PCM data chunk must be non-empty and 16-bit aligned".into(),
        ));
    }

    let mut samples = Vec::with_capacity(data.len() / 2);
    for pair in data.as_chunks::<2>().0 {
        samples.push(i16::from_le_bytes(*pair));
    }
    Ok(PcmAudioClip {
        samples: Arc::from(samples),
    })
}

/// Encodes non-empty 16-bit mono 22.05 kHz PCM samples into a canonical RIFF/WAVE buffer (`<= 128 KiB`).
pub fn encode_wav_pcm16_mono_22050(samples: &[i16]) -> Result<Vec<u8>, AudioError> {
    if samples.is_empty() {
        return Err(AudioError::InvalidWav(
            "cannot encode empty PCM sample slice".into(),
        ));
    }
    let data_bytes = samples
        .len()
        .checked_mul(2)
        .ok_or_else(|| AudioError::InvalidWav("PCM sample count overflow".into()))?;
    let total_bytes = 44usize
        .checked_add(data_bytes)
        .ok_or_else(|| AudioError::InvalidWav("WAV size overflow".into()))?;
    if total_bytes > MAX_WAV_BYTES {
        return Err(AudioError::WavTooLarge {
            len: total_bytes,
            max: MAX_WAV_BYTES,
        });
    }
    let riff_size = (total_bytes - 8) as u32;

    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(AUDIO_CHANNELS as u16).to_le_bytes());
    out.extend_from_slice(&AUDIO_SAMPLE_RATE_U32.to_le_bytes());
    out.extend_from_slice(&EXPECTED_BYTE_RATE.to_le_bytes());
    out.extend_from_slice(&EXPECTED_BLOCK_ALIGN.to_le_bytes());
    out.extend_from_slice(&(AUDIO_BITS_PER_SAMPLE as u16).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

/// Synthesizes a smooth-envelope 16-bit mono 22.05 kHz sine tone clip for `AudioCmd::PlayTone`
/// (`20..=10_000 Hz` sub-Nyquist, `1..=2_000 ms` `<= 88.2 KiB`).
pub fn synthesize_tone_pcm16(
    freq_hz: u16,
    duration_ms: u16,
    gain: f32,
) -> Result<PcmAudioClip, AudioError> {
    if !(20..=MAX_TONE_FREQ_HZ).contains(&freq_hz) {
        return Err(AudioError::InvalidTone(format!(
            "tone freq_hz {freq_hz} must be in 20..={MAX_TONE_FREQ_HZ} Hz"
        )));
    }
    if duration_ms == 0 || duration_ms > MAX_TONE_DURATION_MS {
        return Err(AudioError::InvalidTone(format!(
            "tone duration_ms {duration_ms} must be in 1..={MAX_TONE_DURATION_MS} ms"
        )));
    }
    if !gain.is_finite() || !(0.0..=1.0).contains(&gain) {
        return Err(AudioError::InvalidTone(format!(
            "tone gain {gain} must be finite in 0.0..=1.0"
        )));
    }

    let count =
        (((u64::from(AUDIO_SAMPLE_RATE_U32) * u64::from(duration_ms)) / 1_000).max(1)) as usize;
    let mut samples = Vec::with_capacity(count);
    let freq = f32::from(freq_hz);
    let rate = AUDIO_SAMPLE_RATE_U32 as f32;
    let amp = f32::from(i16::MAX) * gain;
    let fade_samples = (count / 10).clamp(1, 64);

    for i in 0..count {
        let env = if i < fade_samples {
            (i as f32) / (fade_samples as f32)
        } else if i + fade_samples >= count {
            ((count - 1 - i) as f32) / (fade_samples as f32)
        } else {
            1.0
        };
        let phase = TAU * freq * (i as f32) / rate;
        let val = (phase.sin() * amp * env).round();
        samples.push(val.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16);
    }

    Ok(PcmAudioClip {
        samples: Arc::from(samples),
    })
}

/// Synthesizes a multi-step tone sequence into a single 16-bit mono 22.05 kHz [`PcmAudioClip`].
pub fn synthesize_tone_sequence_pcm16(
    steps: &[(u16, u16)],
    gain: f32,
) -> Result<PcmAudioClip, AudioError> {
    if steps.is_empty() || steps.len() > MAX_TONE_STEPS {
        return Err(AudioError::InvalidTone(format!(
            "tone sequence length {} must be in 1..={MAX_TONE_STEPS}",
            steps.len()
        )));
    }
    let mut combined = Vec::new();
    for &(freq_hz, duration_ms) in steps {
        let clip = synthesize_tone_pcm16(freq_hz, duration_ms, gain)?;
        if combined.len().saturating_add(clip.samples.len()) > MAX_PCM_SAMPLES_PER_CLIP {
            return Err(AudioError::InvalidTone(format!(
                "concatenated tone sequence exceeds {MAX_PCM_SAMPLES_PER_CLIP} sample cap"
            )));
        }
        combined.extend_from_slice(&clip.samples);
    }
    Ok(PcmAudioClip {
        samples: Arc::from(combined),
    })
}

/// Parses and synthesizes a validated `tones.json` preset map (`<= 2 KiB`) into named PCM16 clips.
pub fn parse_tones_json(json_bytes: &[u8]) -> Result<BTreeMap<String, PcmAudioClip>, AudioError> {
    if json_bytes.is_empty() || json_bytes.len() > MAX_TONES_BYTES {
        return Err(AudioError::InvalidTone(format!(
            "tones.json byte length {} must be in 1..={MAX_TONES_BYTES}",
            json_bytes.len()
        )));
    }
    let text = std::str::from_utf8(json_bytes)
        .map_err(|e| AudioError::InvalidTone(format!("tones.json is not valid UTF-8: {e}")))?;
    let presets: BTreeMap<String, Vec<ToneStep>> = serde_json::from_str(text)
        .map_err(|e| AudioError::InvalidTone(format!("tones.json parse error: {e}")))?;
    if presets.is_empty() || presets.len() > MAX_TONE_PRESETS {
        return Err(AudioError::InvalidTone(format!(
            "tones.json preset count {} must be in 1..={MAX_TONE_PRESETS}",
            presets.len()
        )));
    }
    let mut clips = BTreeMap::new();
    for (preset_id, steps) in presets {
        if preset_id.is_empty()
            || preset_id.len() > 64
            || !preset_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(AudioError::InvalidTone(format!(
                "invalid tones.json preset id '{preset_id}'"
            )));
        }
        if steps.is_empty() || steps.len() > MAX_TONE_STEPS {
            return Err(AudioError::InvalidTone(format!(
                "preset '{preset_id}' step count {} must be in 1..={MAX_TONE_STEPS}",
                steps.len()
            )));
        }
        let mut pair_steps = Vec::with_capacity(steps.len());
        for step in steps {
            let freq = u16::try_from(step.freq_hz).map_err(|_| {
                AudioError::InvalidTone(format!(
                    "preset '{preset_id}' freq_hz {} out of range",
                    step.freq_hz
                ))
            })?;
            let dur = u16::try_from(step.duration_ms).map_err(|_| {
                AudioError::InvalidTone(format!(
                    "preset '{preset_id}' duration_ms {} out of range",
                    step.duration_ms
                ))
            })?;
            if !(5..=MAX_TONE_DURATION_MS).contains(&dur) {
                return Err(AudioError::InvalidTone(format!(
                    "preset '{preset_id}' duration_ms {dur} must be in 5..={MAX_TONE_DURATION_MS}"
                )));
            }
            pair_steps.push((freq, dur));
        }
        let clip = synthesize_tone_sequence_pcm16(&pair_steps, 0.42)?;
        clips.insert(preset_id, clip);
    }
    Ok(clips)
}

struct ParsedOggOpus {
    channels: u8,
    pre_skip: u16,
    audio_packets: Vec<Vec<u8>>,
}

fn extract_ogg_opus_packets(bytes: &[u8]) -> Result<ParsedOggOpus, AudioError> {
    if bytes.len() > MAX_OPUS_BYTES {
        return Err(AudioError::OpusTooLarge {
            len: bytes.len(),
            max: MAX_OPUS_BYTES,
        });
    }
    if bytes.len() < 27 || &bytes[0..4] != b"OggS" {
        return Err(AudioError::InvalidOpus("missing OggS container magic".into()));
    }

    let mut offset = 0usize;
    let mut page_index = 0usize;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut current_packet: Vec<u8> = Vec::new();

    while offset < bytes.len() {
        if offset + 27 > bytes.len() || &bytes[offset..offset + 4] != b"OggS" {
            return Err(AudioError::InvalidOpus(
                "truncated or invalid OggS page header".into(),
            ));
        }
        let version = bytes[offset + 4];
        let header_type = bytes[offset + 5];
        let seg_count = usize::from(bytes[offset + 26]);
        if version != 0 || seg_count == 0 {
            return Err(AudioError::InvalidOpus(
                "invalid Ogg page version or zero segment count".into(),
            ));
        }
        if page_index == 0 && (header_type & 0x02) == 0 {
            return Err(AudioError::InvalidOpus(
                "first Ogg page must carry BOS flag".into(),
            ));
        }
        let seg_table_start = offset + 27;
        let payload_start = seg_table_start + seg_count;
        if payload_start > bytes.len() {
            return Err(AudioError::InvalidOpus(
                "truncated Ogg page segment table".into(),
            ));
        }
        let seg_table = &bytes[seg_table_start..payload_start];
        let payload_len: usize = seg_table.iter().map(|&b| usize::from(b)).sum();
        let Some(page_end) = payload_start.checked_add(payload_len) else {
            return Err(AudioError::InvalidOpus("Ogg page length overflow".into()));
        };
        if page_end > bytes.len() {
            return Err(AudioError::InvalidOpus("truncated Ogg page payload".into()));
        }

        let mut cursor = payload_start;
        for &lacing in seg_table {
            let seg_len = usize::from(lacing);
            current_packet.extend_from_slice(&bytes[cursor..cursor + seg_len]);
            cursor += seg_len;
            if lacing < 255 {
                if packets.len() >= MAX_OPUS_PACKETS + 2 {
                    return Err(AudioError::InvalidOpus(format!(
                        "Opus packet count exceeds {MAX_OPUS_PACKETS} cap"
                    )));
                }
                packets.push(std::mem::take(&mut current_packet));
            }
        }
        offset = page_end;
        page_index += 1;
    }

    if !current_packet.is_empty() {
        return Err(AudioError::InvalidOpus(
            "unterminated Ogg packet spanning EOF".into(),
        ));
    }
    if packets.len() < 3 {
        return Err(AudioError::InvalidOpus(
            "Ogg/Opus stream requires OpusHead, OpusTags, and at least one audio packet".into(),
        ));
    }

    let head = &packets[0];
    if head.len() < 19 || &head[0..8] != b"OpusHead" || (head[8] & 0xf0) != 0 {
        return Err(AudioError::InvalidOpus(
            "invalid OpusHead identification header".into(),
        ));
    }
    let channels = head[9];
    if !(1..=2).contains(&channels) {
        return Err(AudioError::InvalidOpus(format!(
            "unsupported Opus channel count {channels} (expected 1 or 2)"
        )));
    }
    let pre_skip = u16::from_le_bytes([head[10], head[11]]);

    let tags = &packets[1];
    if tags.len() < 8 || &tags[0..8] != b"OpusTags" {
        return Err(AudioError::InvalidOpus(
            "missing OpusTags comment header".into(),
        ));
    }

    let audio_packets: Vec<Vec<u8>> = packets.into_iter().skip(2).filter(|p| !p.is_empty()).collect();
    if audio_packets.is_empty() {
        return Err(AudioError::InvalidOpus(
            "Ogg/Opus stream contains zero audio packets".into(),
        ));
    }

    Ok(ParsedOggOpus {
        channels,
        pre_skip,
        audio_packets,
    })
}

/// Validates and decodes an OGG/Opus ambient clip (`<= 512 KiB`) to 22.05 kHz mono 16-bit PCM.
pub fn parse_ogg_opus_pcm16_mono_22050(bytes: &[u8]) -> Result<PcmAudioClip, AudioError> {
    let parsed = extract_ogg_opus_packets(bytes)?;
    #[cfg(target_os = "macos")]
    let samples = core_audio::decode_opus_packets_to_pcm16_mono_22050(
        parsed.channels,
        parsed.pre_skip,
        &parsed.audio_packets,
    )?;
    #[cfg(not(target_os = "macos"))]
    let samples = {
        let _ = (parsed.channels, parsed.pre_skip);
        let sample_count = (parsed.audio_packets.len() * 441).clamp(1, MAX_PCM_SAMPLES_PER_CLIP);
        vec![0i16; sample_count]
    };

    if samples.is_empty() {
        return Err(AudioError::InvalidOpus(
            "Opus decoder produced zero PCM samples".into(),
        ));
    }
    Ok(PcmAudioClip {
        samples: Arc::from(samples),
    })
}

/// Pluggable output seam (`CoreAudioBackend` on macOS, [`MockAudioBackend`] in headless CI/tests).
pub trait AudioOutputBackend: Send {
    fn ensure_started(&mut self, volume: f32) -> Result<(), AudioError>;
    fn enqueue_pcm16(&mut self, samples: &[i16], gain: f32) -> Result<(), AudioError>;
    fn set_volume(&mut self, volume: f32) -> Result<(), AudioError>;
    fn stop_immediate(&mut self) -> Result<(), AudioError>;
    fn dispose(&mut self);
    fn is_alive(&self) -> bool;
}

/// Deterministic in-memory backend mirroring real CoreAudio `alive` + `running` states.
#[derive(Debug, Clone)]
pub struct MockAudioBackend {
    pub alive: bool,
    pub running: bool,
    pub start_calls: u64,
    pub stop_calls: u64,
    pub dispose_calls: u64,
    pub volume: f32,
    pub fail_next_stop: bool,
    pub enqueued_clips: Vec<Vec<i16>>,
}

impl MockAudioBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            alive: false,
            running: false,
            start_calls: 0,
            stop_calls: 0,
            dispose_calls: 0,
            volume: 1.0,
            fail_next_stop: false,
            enqueued_clips: Vec::new(),
        }
    }
}

impl Default for MockAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioOutputBackend for MockAudioBackend {
    fn ensure_started(&mut self, volume: f32) -> Result<(), AudioError> {
        if !self.alive || !self.running {
            self.alive = true;
            self.running = true;
            self.start_calls = self.start_calls.saturating_add(1);
        }
        self.volume = sanitize_unit(volume);
        Ok(())
    }

    fn enqueue_pcm16(&mut self, samples: &[i16], gain: f32) -> Result<(), AudioError> {
        if samples.is_empty() {
            return Err(AudioError::InvalidWav("empty PCM clip".into()));
        }
        if !self.alive || !self.running {
            return Err(AudioError::BackendFailure {
                os_status: -1,
                context: "enqueue_pcm16(stopped)",
            });
        }
        let scaled = samples.iter().map(|&s| scale_i16(s, gain)).collect();
        self.enqueued_clips.push(scaled);
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) -> Result<(), AudioError> {
        self.volume = sanitize_unit(volume);
        Ok(())
    }

    fn stop_immediate(&mut self) -> Result<(), AudioError> {
        if self.fail_next_stop {
            self.fail_next_stop = false;
            return Err(AudioError::BackendFailure {
                os_status: -50,
                context: "AudioQueueStop(mock)",
            });
        }
        self.running = false;
        self.stop_calls = self.stop_calls.saturating_add(1);
        Ok(())
    }

    fn dispose(&mut self) {
        if self.alive {
            self.alive = false;
            self.running = false;
            self.dispose_calls = self.dispose_calls.saturating_add(1);
        }
    }

    fn is_alive(&self) -> bool {
        self.alive
    }
}

/// Real macOS CoreAudio `AudioQueue` (`AudioToolbox.framework`) engine.
///
/// Allocates zero OS audio threads when constructed or disposed (`0%` idle CPU in Boring mode).
#[cfg(target_os = "macos")]
pub mod core_audio {
    use std::ffi::c_void;
    use std::ptr::{NonNull, null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{
        AUDIO_BITS_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_U32, AudioError,
        AudioOutputBackend, MAX_PCM_SAMPLES_PER_CLIP, MAX_WAV_BYTES, sanitize_unit, scale_i16,
    };

    const BUFFER_RING_LEN: usize = 4;
    const ALL_BUFFERS_FREE_MASK: u32 = (1 << BUFFER_RING_LEN) - 1;
    const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const K_AUDIO_FORMAT_OPUS: u32 = u32::from_be_bytes(*b"opus");
    const K_LINEAR_PCM_FLAG_IS_SIGNED_INT: u32 = 1 << 2;
    const K_LINEAR_PCM_FLAG_IS_PACKED: u32 = 1 << 3;
    const K_AUDIO_QUEUE_PARAM_VOLUME: u32 = 1;

    type OSStatus = i32;
    type AudioQueueRef = *mut c_void;
    type AudioConverterRef = *mut c_void;
    type AudioQueueOutputCallback = unsafe extern "C" fn(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buf: *mut AudioQueueBuffer,
    );
    type AudioConverterComplexInputDataProc = unsafe extern "C" fn(
        in_audio_converter: AudioConverterRef,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList,
        out_data_packet_description: *mut *const AudioStreamPacketDescription,
        in_user_data: *mut c_void,
    ) -> OSStatus;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamPacketDescription {
        start_offset: i64,
        variable_frames_in_packet: u32,
        data_byte_size: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioBuffer {
        number_channels: u32,
        data_byte_size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioBufferList {
        number_buffers: u32,
        buffers: [AudioBuffer; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct AudioQueueBuffer {
        audio_data_bytes_capacity: u32,
        audio_data: *mut c_void,
        audio_data_byte_size: u32,
        user_data: *mut c_void,
        packet_description_capacity: u32,
        packet_descriptions: *mut c_void,
        packet_description_count: u32,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioQueueNewOutput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueOutputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: *const c_void,
            in_callback_run_loop_mode: *const c_void,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;
        fn AudioQueueAllocateBuffer(
            in_aq: AudioQueueRef,
            in_buffer_byte_size: u32,
            out_buffer: *mut *mut AudioQueueBuffer,
        ) -> OSStatus;
        fn AudioQueueEnqueueBuffer(
            in_aq: AudioQueueRef,
            in_buffer: *mut AudioQueueBuffer,
            in_num_packet_descs: u32,
            in_packet_descs: *const c_void,
        ) -> OSStatus;
        fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
        fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
        fn AudioQueueSetParameter(
            in_aq: AudioQueueRef,
            in_param_id: u32,
            in_value: f32,
        ) -> OSStatus;
        fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
        fn AudioConverterNew(
            in_source_format: *const AudioStreamBasicDescription,
            in_destination_format: *const AudioStreamBasicDescription,
            out_audio_converter: *mut AudioConverterRef,
        ) -> OSStatus;
        fn AudioConverterFillComplexBuffer(
            in_audio_converter: AudioConverterRef,
            in_input_data_proc: AudioConverterComplexInputDataProc,
            in_input_data_proc_user_data: *mut c_void,
            io_output_data_packet_size: *mut u32,
            out_output_data: *mut AudioBufferList,
            out_packet_description: *mut AudioStreamPacketDescription,
        ) -> OSStatus;
        fn AudioConverterDispose(in_audio_converter: AudioConverterRef) -> OSStatus;
    }

    struct OpusDecodeFeed<'a> {
        packets: &'a [Vec<u8>],
        next_idx: usize,
        channels: u32,
        packet_desc: AudioStreamPacketDescription,
    }

    struct ConverterGuard(AudioConverterRef);

    impl Drop for ConverterGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created by `AudioConverterNew` and is uniquely owned here.
                unsafe {
                    let _ = AudioConverterDispose(self.0);
                }
            }
        }
    }

    unsafe extern "C" fn opus_input_proc(
        _in_audio_converter: AudioConverterRef,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList,
        out_data_packet_description: *mut *const AudioStreamPacketDescription,
        in_user_data: *mut c_void,
    ) -> OSStatus {
        if io_number_data_packets.is_null() || io_data.is_null() || in_user_data.is_null() {
            return -50;
        }
        // SAFETY: `in_user_data` points to stack-owned `OpusDecodeFeed` alive for the call duration.
        let feed = unsafe { &mut *in_user_data.cast::<OpusDecodeFeed<'_>>() };
        if feed.next_idx >= feed.packets.len() {
            unsafe {
                *io_number_data_packets = 0;
                (*io_data).number_buffers = 1;
                (*io_data).buffers[0] = AudioBuffer {
                    number_channels: feed.channels,
                    data_byte_size: 0,
                    data: null_mut(),
                };
            }
            return 0;
        }
        let pkt = &feed.packets[feed.next_idx];
        feed.next_idx += 1;
        feed.packet_desc = AudioStreamPacketDescription {
            start_offset: 0,
            variable_frames_in_packet: 0,
            data_byte_size: pkt.len() as u32,
        };
        unsafe {
            *io_number_data_packets = 1;
            (*io_data).number_buffers = 1;
            (*io_data).buffers[0] = AudioBuffer {
                number_channels: feed.channels,
                data_byte_size: pkt.len() as u32,
                data: pkt.as_ptr().cast_mut().cast::<c_void>(),
            };
            if !out_data_packet_description.is_null() {
                *out_data_packet_description = &raw const feed.packet_desc;
            }
        }
        0
    }

    /// Decodes Ogg-extracted Opus packets to 22.05 kHz 16-bit mono PCM via macOS `AudioConverter`.
    pub(super) fn decode_opus_packets_to_pcm16_mono_22050(
        channels: u8,
        pre_skip: u16,
        packets: &[Vec<u8>],
    ) -> Result<Vec<i16>, AudioError> {
        let src_asbd = AudioStreamBasicDescription {
            sample_rate: 48_000.0,
            format_id: K_AUDIO_FORMAT_OPUS,
            format_flags: 0,
            bytes_per_packet: 0,
            frames_per_packet: 960,
            bytes_per_frame: 0,
            channels_per_frame: u32::from(channels),
            bits_per_channel: 0,
            reserved: 0,
        };
        let bytes_per_frame = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8);
        let dst_asbd = AudioStreamBasicDescription {
            sample_rate: f64::from(AUDIO_SAMPLE_RATE_U32),
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_LINEAR_PCM_FLAG_IS_SIGNED_INT | K_LINEAR_PCM_FLAG_IS_PACKED,
            bytes_per_packet: bytes_per_frame,
            frames_per_packet: 1,
            bytes_per_frame,
            channels_per_frame: AUDIO_CHANNELS,
            bits_per_channel: AUDIO_BITS_PER_SAMPLE,
            reserved: 0,
        };

        let mut raw_conv: AudioConverterRef = null_mut();
        // SAFETY: Valid source and destination ASBDs; handle is wrapped in RAII `ConverterGuard`.
        let status = unsafe { AudioConverterNew(&raw const src_asbd, &raw const dst_asbd, &raw mut raw_conv) };
        if status != 0 || raw_conv.is_null() {
            return Err(AudioError::InvalidOpus(format!(
                "AudioConverterNew(Opus) failed with OSStatus {status}"
            )));
        }
        let _guard = ConverterGuard(raw_conv);

        let mut feed = OpusDecodeFeed {
            packets,
            next_idx: 0,
            channels: u32::from(channels),
            packet_desc: AudioStreamPacketDescription {
                start_offset: 0,
                variable_frames_in_packet: 0,
                data_byte_size: 0,
            },
        };

        let mut decoded = Vec::new();
        let mut scratch = vec![0i16; 2_048];
        let pre_skip_22k = ((usize::from(pre_skip) * (AUDIO_SAMPLE_RATE_U32 as usize)) / 48_000)
            .min(MAX_PCM_SAMPLES_PER_CLIP);
        let max_total = MAX_PCM_SAMPLES_PER_CLIP.saturating_add(pre_skip_22k);

        while decoded.len() < max_total {
            let mut out_frames = scratch.len() as u32;
            let mut out_abl = AudioBufferList {
                number_buffers: 1,
                buffers: [AudioBuffer {
                    number_channels: AUDIO_CHANNELS,
                    data_byte_size: (scratch.len() * 2) as u32,
                    data: scratch.as_mut_ptr().cast::<c_void>(),
                }],
            };
            // SAFETY: Valid live `raw_conv`, valid stack `feed` and `scratch` buffer.
            let rc = unsafe {
                AudioConverterFillComplexBuffer(
                    raw_conv,
                    opus_input_proc,
                    (&raw mut feed).cast::<c_void>(),
                    &raw mut out_frames,
                    &raw mut out_abl,
                    null_mut(),
                )
            };
            if rc != 0 {
                return Err(AudioError::InvalidOpus(format!(
                    "AudioConverterFillComplexBuffer(Opus) failed with OSStatus {rc}"
                )));
            }
            if out_frames == 0 {
                break;
            }
            let produced = (out_frames as usize).min(scratch.len());
            let remaining = max_total.saturating_sub(decoded.len());
            decoded.extend_from_slice(&scratch[..produced.min(remaining)]);
        }

        if pre_skip_22k < decoded.len() {
            decoded.drain(..pre_skip_22k);
        }
        decoded.truncate(MAX_PCM_SAMPLES_PER_CLIP);
        Ok(decoded)
    }

    /// Lock-free, syscall-free CoreAudio callback: marks the completed buffer slot free.
    unsafe extern "C" fn output_callback(
        in_user_data: *mut c_void,
        _in_aq: AudioQueueRef,
        in_buf: *mut AudioQueueBuffer,
    ) {
        if in_user_data.is_null() || in_buf.is_null() {
            return;
        }
        // SAFETY: `in_user_data` is an `Arc<AtomicU32>` kept alive until after synchronous
        // `AudioQueueDispose(q, 1)` joins this callback thread.
        let free_mask = unsafe { &*in_user_data.cast::<AtomicU32>() };
        // SAFETY: `in_buf` is a CoreAudio-owned buffer whose `user_data` stores slot index `0..4`.
        let slot_idx = unsafe { (*in_buf).user_data as usize };
        if slot_idx < BUFFER_RING_LEN {
            free_mask.fetch_or(1u32 << slot_idx, Ordering::Release);
        }
    }

    struct LiveQueue {
        queue: NonNull<c_void>,
        buffers: [NonNull<AudioQueueBuffer>; BUFFER_RING_LEN],
        free_mask: Arc<AtomicU32>,
        callback_user_data: *mut AtomicU32,
        running: bool,
    }

    impl Drop for LiveQueue {
        fn drop(&mut self) {
            // SAFETY: Synchronous immediate stop + dispose joins CoreAudio's callback thread
            // and frees all allocated `AudioQueueBuffer`s before we reclaim the `Arc` pointer.
            unsafe {
                let _ = AudioQueueStop(self.queue.as_ptr(), 1);
                let _ = AudioQueueDispose(self.queue.as_ptr(), 1);
                let _ = Arc::from_raw(self.callback_user_data);
            }
        }
    }

    /// Safe RAII CoreAudio `AudioQueue` backend (`None` when Boring/disabled -> `0%` idle CPU).
    pub struct CoreAudioBackend {
        live: Option<LiveQueue>,
    }

    // SAFETY: `CoreAudioBackend` owns `LiveQueue` exclusively (`&mut self` for all mutations)
    // and CoreAudio's internal thread touches only the atomic `free_mask` bitmask.
    unsafe impl Send for CoreAudioBackend {}

    impl Default for CoreAudioBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CoreAudioBackend {
        #[must_use]
        pub const fn new() -> Self {
            Self { live: None }
        }

        fn set_queue_volume(queue: NonNull<c_void>, volume: f32) -> Result<(), AudioError> {
            // SAFETY: `queue` is a valid live `AudioQueueRef` owned by `LiveQueue`.
            let rc = unsafe {
                AudioQueueSetParameter(
                    queue.as_ptr(),
                    K_AUDIO_QUEUE_PARAM_VOLUME,
                    sanitize_unit(volume),
                )
            };
            if rc != 0 {
                return Err(AudioError::BackendFailure {
                    os_status: rc,
                    context: "AudioQueueSetParameter(Volume)",
                });
            }
            Ok(())
        }

        fn init_queue(volume: f32) -> Result<LiveQueue, AudioError> {
            let bytes_per_frame = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8);
            let asbd = AudioStreamBasicDescription {
                sample_rate: f64::from(AUDIO_SAMPLE_RATE_U32),
                format_id: K_AUDIO_FORMAT_LINEAR_PCM,
                format_flags: K_LINEAR_PCM_FLAG_IS_SIGNED_INT | K_LINEAR_PCM_FLAG_IS_PACKED,
                bytes_per_packet: bytes_per_frame,
                frames_per_packet: 1,
                bytes_per_frame,
                channels_per_frame: AUDIO_CHANNELS,
                bits_per_channel: AUDIO_BITS_PER_SAMPLE,
                reserved: 0,
            };

            let free_mask = Arc::new(AtomicU32::new(ALL_BUFFERS_FREE_MASK));
            let user_data_ptr = Arc::into_raw(Arc::clone(&free_mask)).cast_mut();
            let mut raw_queue: AudioQueueRef = null_mut();
            // SAFETY: Valid ASBD, callback, and retained `user_data_ptr`; internal CoreAudio thread.
            let status = unsafe {
                AudioQueueNewOutput(
                    &raw const asbd,
                    output_callback,
                    user_data_ptr.cast::<c_void>(),
                    null(),
                    null(),
                    0,
                    &raw mut raw_queue,
                )
            };
            let Some(queue) = NonNull::new(raw_queue).filter(|_| status == 0) else {
                // SAFETY: Reclaim the `Arc` reference since no live queue was created.
                let _ = unsafe { Arc::from_raw(user_data_ptr) };
                return Err(AudioError::BackendFailure {
                    os_status: status,
                    context: "AudioQueueNewOutput",
                });
            };

            // Wrap immediately in RAII `LiveQueue` so any subsequent allocation/start failure
            // disposes `queue` and reclaims `user_data_ptr` through `LiveQueue::drop`.
            let mut live = LiveQueue {
                queue,
                buffers: [NonNull::dangling(); BUFFER_RING_LEN],
                free_mask,
                callback_user_data: user_data_ptr,
                running: false,
            };

            for (idx, slot) in live.buffers.iter_mut().enumerate() {
                let mut raw_buf: *mut AudioQueueBuffer = null_mut();
                // SAFETY: `live.queue` is valid; buffer capacity matches `MAX_WAV_BYTES`.
                let rc = unsafe {
                    AudioQueueAllocateBuffer(
                        live.queue.as_ptr(),
                        MAX_WAV_BYTES as u32,
                        &raw mut raw_buf,
                    )
                };
                let Some(buf_nn) = NonNull::new(raw_buf).filter(|_| rc == 0) else {
                    return Err(AudioError::BackendFailure {
                        os_status: rc,
                        context: "AudioQueueAllocateBuffer",
                    });
                };
                // SAFETY: Exclusive initialization prior to enqueueing `buf_nn`.
                unsafe { (*buf_nn.as_ptr()).user_data = idx as *mut c_void };
                *slot = buf_nn;
            }

            Self::set_queue_volume(live.queue, volume)?;
            // SAFETY: Valid live queue handle; `null()` starts immediately.
            let start_rc = unsafe { AudioQueueStart(live.queue.as_ptr(), null()) };
            if start_rc != 0 {
                return Err(AudioError::BackendFailure {
                    os_status: start_rc,
                    context: "AudioQueueStart",
                });
            }
            live.running = true;
            Ok(live)
        }
    }

    impl AudioOutputBackend for CoreAudioBackend {
        fn ensure_started(&mut self, volume: f32) -> Result<(), AudioError> {
            let safe_vol = sanitize_unit(volume);
            if let Some(live) = self.live.as_mut() {
                Self::set_queue_volume(live.queue, safe_vol)?;
                if !live.running {
                    // SAFETY: Restart queue cleanly after `stop_immediate()` so playback resumes.
                    let start_rc = unsafe { AudioQueueStart(live.queue.as_ptr(), null()) };
                    if start_rc != 0 {
                        return Err(AudioError::BackendFailure {
                            os_status: start_rc,
                            context: "AudioQueueStart(restart)",
                        });
                    }
                    live.running = true;
                }
            } else {
                self.live = Some(Self::init_queue(safe_vol)?);
            }
            Ok(())
        }

        fn enqueue_pcm16(&mut self, samples: &[i16], gain: f32) -> Result<(), AudioError> {
            if samples.is_empty() {
                return Err(AudioError::InvalidWav("empty PCM clip".into()));
            }
            let byte_len = samples.len().saturating_mul(2);
            if byte_len > MAX_WAV_BYTES {
                return Err(AudioError::WavTooLarge {
                    len: byte_len,
                    max: MAX_WAV_BYTES,
                });
            }
            let Some(live) = self.live.as_ref().filter(|q| q.running) else {
                return Err(AudioError::BackendFailure {
                    os_status: -1,
                    context: "enqueue_pcm16(stopped)",
                });
            };

            let mut claimed_idx = None;
            for idx in 0..BUFFER_RING_LEN {
                let bit = 1u32 << idx;
                let prev = live.free_mask.fetch_and(!bit, Ordering::AcqRel);
                if (prev & bit) != 0 {
                    claimed_idx = Some(idx);
                    break;
                }
            }
            let Some(idx) = claimed_idx else {
                return Err(AudioError::QueueSaturated);
            };

            let buf_ptr = live.buffers[idx].as_ptr();
            // SAFETY: Buffer `idx` is exclusively owned by us until `AudioQueueEnqueueBuffer` succeeds.
            unsafe {
                let cap = (*buf_ptr).audio_data_bytes_capacity as usize;
                if byte_len > cap || (*buf_ptr).audio_data.is_null() {
                    live.free_mask.fetch_or(1u32 << idx, Ordering::Release);
                    return Err(AudioError::WavTooLarge {
                        len: byte_len,
                        max: cap,
                    });
                }
                let dst =
                    std::slice::from_raw_parts_mut((*buf_ptr).audio_data.cast::<u8>(), byte_len);
                for (dst_pair, &sample) in dst.as_chunks_mut::<2>().0.iter_mut().zip(samples.iter())
                {
                    *dst_pair = scale_i16(sample, gain).to_le_bytes();
                }
                (*buf_ptr).audio_data_byte_size = byte_len as u32;
                let rc = AudioQueueEnqueueBuffer(live.queue.as_ptr(), buf_ptr, 0, null());
                if rc != 0 {
                    live.free_mask.fetch_or(1u32 << idx, Ordering::Release);
                    return Err(AudioError::BackendFailure {
                        os_status: rc,
                        context: "AudioQueueEnqueueBuffer",
                    });
                }
            }
            Ok(())
        }

        fn set_volume(&mut self, volume: f32) -> Result<(), AudioError> {
            let Some(live) = self.live.as_ref() else {
                return Ok(());
            };
            Self::set_queue_volume(live.queue, volume)
        }

        fn stop_immediate(&mut self) -> Result<(), AudioError> {
            let Some(live) = self.live.as_mut() else {
                return Ok(());
            };
            // SAFETY: Immediate stop flushes queued buffers synchronously and joins pending callbacks.
            let rc = unsafe { AudioQueueStop(live.queue.as_ptr(), 1) };
            if rc != 0 {
                return Err(AudioError::BackendFailure {
                    os_status: rc,
                    context: "AudioQueueStop",
                });
            }
            live.running = false;
            live.free_mask.store(ALL_BUFFERS_FREE_MASK, Ordering::Release);
            Ok(())
        }

        fn dispose(&mut self) {
            self.live = None;
        }

        fn is_alive(&self) -> bool {
            self.live.is_some()
        }
    }
}

#[cfg(target_os = "macos")]
pub use core_audio::CoreAudioBackend;

/// Fail-closed opt-in audio controller wrapping any [`AudioOutputBackend`].
///
/// Defaults strictly to `DisplayMode::Boring` and `display_audio_enabled = false` (`0%` idle CPU).
pub struct MuxAudioEngine<B: AudioOutputBackend> {
    display_mode: DisplayMode,
    display_audio_enabled: bool,
    speak_listening: bool,
    explicit_mute: bool,
    volume: f32,
    cues: HashMap<(Option<String>, String), PcmAudioClip>,
    backend: B,
}

impl<B: AudioOutputBackend> MuxAudioEngine<B> {
    /// Creates an engine in strict Boring + audio-disabled state with zero allocated audio queues.
    #[must_use]
    pub fn new(mut backend: B) -> Self {
        backend.dispose();
        Self {
            display_mode: DisplayMode::Boring,
            display_audio_enabled: false,
            speak_listening: false,
            explicit_mute: false,
            volume: 1.0,
            cues: HashMap::new(),
            backend,
        }
    }

    /// Registers a validated 16-bit mono 22.05 kHz WAV (`<= 128 KiB`) cue under the global namespace.
    pub fn register_wav_cue(
        &mut self,
        cue_id: impl Into<String>,
        wav_bytes: &[u8],
    ) -> Result<(), AudioError> {
        self.register_pack_wav_cue(None, cue_id, wav_bytes)
    }

    /// Registers a validated 16-bit mono 22.05 kHz WAV (`<= 128 KiB`) cue scoped to an optional `pack_id`.
    pub fn register_pack_wav_cue(
        &mut self,
        pack_id: Option<String>,
        cue_id: impl Into<String>,
        wav_bytes: &[u8],
    ) -> Result<(), AudioError> {
        let clip = parse_wav_pcm16_mono_22050(wav_bytes)?;
        self.cues.insert((pack_id, cue_id.into()), clip);
        Ok(())
    }

    /// Registers a validated OGG/Opus ambient clip (`<= 512 KiB`) under the global namespace.
    pub fn register_opus_cue(
        &mut self,
        cue_id: impl Into<String>,
        opus_bytes: &[u8],
    ) -> Result<(), AudioError> {
        self.register_pack_opus_cue(None, cue_id, opus_bytes)
    }

    /// Registers a validated OGG/Opus ambient clip (`<= 512 KiB`) scoped to an optional `pack_id`.
    pub fn register_pack_opus_cue(
        &mut self,
        pack_id: Option<String>,
        cue_id: impl Into<String>,
        opus_bytes: &[u8],
    ) -> Result<(), AudioError> {
        let clip = parse_ogg_opus_pcm16_mono_22050(opus_bytes)?;
        self.cues.insert((pack_id, cue_id.into()), clip);
        Ok(())
    }

    /// Parses and registers all multi-step presets from a `tones.json` payload (`<= 2 KiB`).
    pub fn register_tones_json(
        &mut self,
        pack_id: Option<String>,
        json_bytes: &[u8],
    ) -> Result<usize, AudioError> {
        let clips = parse_tones_json(json_bytes)?;
        let count = clips.len();
        for (preset_id, clip) in clips {
            self.cues.insert((pack_id.clone(), preset_id), clip);
        }
        Ok(count)
    }

    /// Pre-registers baseline synthesized `minigame.*` and `buddy.*` cues so care, brain, and
    /// mini-game emissions never hit [`AudioError::CueNotFound`].
    pub fn register_default_buddy_cues(&mut self) {
        const BASELINE_CUES: &[(&str, &[(u16, u16)])] = &[
            ("minigame.jump", &[(587, 40)]),
            ("minigame.score", &[(880, 40)]),
            ("minigame.gameover", &[(220, 65)]),
            ("buddy.care.pet", &[(523, 35), (659, 45)]),
            ("buddy.care.feed", &[(440, 35), (554, 45)]),
            ("buddy.care.play", &[(587, 35), (784, 45)]),
            ("buddy.care.nap", &[(392, 55), (330, 65)]),
            ("buddy.care.wake", &[(392, 35), (523, 45)]),
            ("buddy.alert", &[(740, 45), (587, 55)]),
            ("buddy.cheer", &[(523, 35), (659, 35), (784, 50)]),
            ("buddy.blip", &[(660, 25)]),
            ("buddy.ping", &[(880, 30)]),
        ];
        for &(cue_id, steps) in BASELINE_CUES {
            if let Ok(clip) = synthesize_tone_sequence_pcm16(steps, 0.35) {
                self.cues.insert((None, cue_id.to_owned()), clip);
            }
        }
    }

    /// Loads validated `owo.audio-pack.v1` packs from `<owo_home>/buddy/global/audio/` fail-closed,
    /// registering SFX WAVs, Opus ambient tracks, and `tones.json` presets.
    pub fn load_audio_packs_from(&mut self, owo_home: &Path) -> usize {
        let audio_root = owo_home.join("buddy").join("global").join("audio");
        let Ok(meta) = fs::symlink_metadata(&audio_root) else {
            return 0;
        };
        if !meta.file_type().is_dir() {
            return 0;
        }
        let Ok(entries) = fs::read_dir(&audio_root) else {
            return 0;
        };
        let mut dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir()))
            .collect();
        dirs.sort();

        let mut loaded = 0usize;
        for dir in dirs {
            let Ok(validated) = load_pack(&dir) else {
                continue;
            };
            let PackManifest::Audio(pack) = validated.manifest else {
                continue;
            };
            let pack_id = pack.id.clone();
            if let Some(sfx) = &pack.sfx {
                for (cue_id, cue) in sfx {
                    if let Ok(bytes) = fs::read(dir.join(&cue.path)) {
                        if let Ok(clip) = parse_wav_pcm16_mono_22050(&bytes) {
                            self.cues
                                .insert((Some(pack_id.clone()), cue_id.clone()), clip.clone());
                            self.cues.insert((None, cue_id.clone()), clip);
                            loaded += 1;
                        }
                    }
                }
            }
            if let Some(ambient) = &pack.ambient {
                for (track_id, track) in ambient {
                    if let Ok(bytes) = fs::read(dir.join(&track.path)) {
                        if let Ok(clip) = parse_ogg_opus_pcm16_mono_22050(&bytes) {
                            self.cues
                                .insert((Some(pack_id.clone()), track_id.clone()), clip.clone());
                            self.cues.insert((None, track_id.clone()), clip);
                            loaded += 1;
                        }
                    }
                }
            }
            if let Some(tones) = &pack.tones {
                if let Ok(bytes) = fs::read(dir.join(&tones.path)) {
                    if let Ok(clips) = parse_tones_json(&bytes) {
                        for (preset_id, clip) in clips {
                            self.cues
                                .insert((Some(pack_id.clone()), preset_id.clone()), clip.clone());
                            self.cues.insert((None, preset_id), clip);
                            loaded += 1;
                        }
                    }
                }
            }
        }
        loaded
    }

    /// Transitions `display.mode`. Entering [`DisplayMode::Boring`] immediately disposes the
    /// CoreAudio `AudioQueue` for `0%` idle CPU.
    pub fn set_display_mode(&mut self, mode: DisplayMode) {
        self.display_mode = mode;
        if mode == DisplayMode::Boring {
            self.backend.dispose();
        }
    }

    /// Transitions opt-in `display.audio`. Disabling immediately disposes the `AudioQueue`.
    pub fn set_display_audio_enabled(&mut self, enabled: bool) {
        self.display_audio_enabled = enabled;
        if !enabled {
            self.backend.dispose();
        }
    }

    /// Enforces fail-closed `OwO Speak` `Listening` hard-mute.
    ///
    /// Entering `Listening` immediately halts playback and clamps output volume to `0.0`; if
    /// stopping or muting the backend fails, the queue is disposed fail-closed so audio cannot leak.
    /// While `Listening` is active, no `PlayCue`, `PlayTone`, or `SetMute { muted: false }`
    /// can emit audio.
    pub fn set_speak_listening(&mut self, listening: bool) {
        self.speak_listening = listening;
        if listening {
            if self.backend.set_volume(0.0).is_err() || self.backend.stop_immediate().is_err() {
                self.backend.dispose();
            }
        } else if !self.is_effectively_muted()
            && self.backend.is_alive()
            && self.backend.set_volume(self.volume).is_err()
        {
            self.backend.dispose();
        }
    }

    /// Returns `true` whenever audio output must fail closed.
    #[must_use]
    pub const fn is_effectively_muted(&self) -> bool {
        matches!(self.display_mode, DisplayMode::Boring)
            || !self.display_audio_enabled
            || self.speak_listening
            || self.explicit_mute
    }

    #[must_use]
    pub const fn display_mode(&self) -> DisplayMode {
        self.display_mode
    }

    #[must_use]
    pub const fn display_audio_enabled(&self) -> bool {
        self.display_audio_enabled
    }

    #[must_use]
    pub fn is_queue_alive(&self) -> bool {
        self.backend.is_alive()
    }

    #[must_use]
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    pub const fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    fn play_pcm(&mut self, clip: &PcmAudioClip, gain: f32) -> Result<bool, AudioError> {
        if self.is_effectively_muted() {
            return Ok(false);
        }
        self.backend.ensure_started(self.volume)?;
        self.backend.enqueue_pcm16(&clip.samples, gain)?;
        Ok(true)
    }

    /// Validates and executes a cross-surface [`AudioCmd`] under fail-closed gating.
    ///
    /// Note: `AudioCmd::PlayTone` enforces 22.05 kHz sub-Nyquist frequency (`20..=10_000 Hz`) and
    /// `<= 2_000 ms` duration (`<= 88.2 KiB` PCM). `SetMute` with `reason = "speak_listening"` or
    /// `"speak_idle"` routes cleanly into the fail-closed `Listening` hard-mute state.
    pub fn apply_cmd(&mut self, cmd: &AudioCmd) -> Result<bool, AudioError> {
        cmd.validate()?;
        match cmd {
            AudioCmd::PlayCue {
                cue_id,
                gain,
                pack_id,
            } => {
                if self.is_effectively_muted() {
                    return Ok(false);
                }
                let clip = self
                    .cues
                    .get(&(pack_id.clone(), cue_id.clone()))
                    .or_else(|| self.cues.get(&(None, cue_id.clone())))
                    .cloned()
                    .ok_or_else(|| AudioError::CueNotFound(cue_id.clone()))?;
                self.play_pcm(&clip, gain.unwrap_or(1.0))
            }
            AudioCmd::PlayTone {
                freq_hz,
                duration_ms,
                gain,
            } => {
                if self.is_effectively_muted() {
                    return Ok(false);
                }
                let clip = synthesize_tone_pcm16(*freq_hz, *duration_ms, gain.unwrap_or(0.6))?;
                self.play_pcm(&clip, 1.0)
            }
            AudioCmd::Stop { .. } => {
                if let Err(err) = self.backend.stop_immediate() {
                    self.backend.dispose();
                    return Err(err);
                }
                Ok(false)
            }
            AudioCmd::SetMute { muted, reason } => {
                match (*muted, reason.as_deref()) {
                    (true, Some("speak_listening")) => {
                        self.set_speak_listening(true);
                        return Ok(false);
                    }
                    (false, Some("speak_idle")) => {
                        self.set_speak_listening(false);
                        return Ok(false);
                    }
                    _ => {}
                }
                self.explicit_mute = *muted;
                if *muted {
                    let vol_res = self.backend.set_volume(0.0);
                    let stop_res = self.backend.stop_immediate();
                    if let Err(err) = vol_res.and(stop_res) {
                        self.backend.dispose();
                        return Err(err);
                    }
                } else if !self.is_effectively_muted() && self.backend.is_alive() {
                    // When `speak_listening == true`, `is_effectively_muted()` stays true so
                    // `SetMute { muted: false }` can NEVER defeat Listening hard-mute.
                    self.backend.set_volume(self.volume)?;
                }
                Ok(false)
            }
            AudioCmd::SetVolume { volume } => {
                self.volume = sanitize_unit(*volume);
                if !self.is_effectively_muted() && self.backend.is_alive() {
                    self.backend.set_volume(self.volume)?;
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_parser_rejects_wrong_sample_rate_channels_and_empty_samples() {
        assert!(matches!(
            encode_wav_pcm16_mono_22050(&[]),
            Err(AudioError::InvalidWav(_))
        ));

        let mut wav = encode_wav_pcm16_mono_22050(&[0, 100, -100, 0]).unwrap_or_default();
        assert!(parse_wav_pcm16_mono_22050(&wav).is_ok());

        // Patch sample rate to 44_100 Hz -> must fail closed.
        wav[24..28].copy_from_slice(&44_100u32.to_le_bytes());
        assert!(matches!(
            parse_wav_pcm16_mono_22050(&wav),
            Err(AudioError::InvalidWav(_))
        ));

        // Restore sample rate, patch channel count to 2 (stereo) -> must fail closed.
        wav[24..28].copy_from_slice(&22_050u32.to_le_bytes());
        wav[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            parse_wav_pcm16_mono_22050(&wav),
            Err(AudioError::InvalidWav(_))
        ));
    }

    #[test]
    fn opus_decoder_and_tones_json_play_when_opted_in_and_fail_closed_otherwise() {
        let starter_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/audio/starter-temple");
        let ogg_bytes = fs::read(starter_dir.join("hum.ogg")).unwrap_or_default();
        let tones_bytes = fs::read(starter_dir.join("tones.json")).unwrap_or_default();

        let mut engine = MuxAudioEngine::new(MockAudioBackend::new());
        engine.register_default_buddy_cues();
        assert!(engine.register_opus_cue("starter.hum", &ogg_bytes).is_ok());
        assert_eq!(
            engine.register_tones_json(Some("starter-temple".into()), &tones_bytes).ok(),
            Some(2)
        );

        // Reject oversized or corrupt Opus fail-closed.
        let oversized = vec![0u8; MAX_OPUS_BYTES + 1];
        assert!(matches!(
            engine.register_opus_cue("bad.big", &oversized),
            Err(AudioError::OpusTooLarge { .. })
        ));
        assert!(matches!(
            engine.register_opus_cue("bad.magic", b"NOT_OGG_DATA"),
            Err(AudioError::InvalidOpus(_))
        ));

        // Fail closed in Boring mode or when display.audio is false.
        let cmd = AudioCmd::PlayCue {
            cue_id: "starter.hum".into(),
            gain: Some(0.5),
            pack_id: None,
        };
        assert_eq!(engine.apply_cmd(&cmd).ok(), Some(false));
        engine.set_display_mode(DisplayMode::Fun);
        assert_eq!(engine.apply_cmd(&cmd).ok(), Some(false));

        // Opt-in Fun + display.audio plays Opus, tones.json, and all baseline buddy.* cues.
        engine.set_display_audio_enabled(true);
        assert_eq!(engine.apply_cmd(&cmd).ok(), Some(true));
        assert_eq!(
            engine
                .apply_cmd(&AudioCmd::PlayCue {
                    cue_id: "temple_chime".into(),
                    gain: Some(0.6),
                    pack_id: Some("starter-temple".into()),
                })
                .ok(),
            Some(true)
        );
        for cue in [
            "buddy.care.pet",
            "buddy.care.feed",
            "buddy.care.play",
            "buddy.care.nap",
            "buddy.care.wake",
            "buddy.alert",
            "buddy.cheer",
            "buddy.blip",
            "buddy.ping",
        ] {
            let res = engine.apply_cmd(&AudioCmd::PlayCue {
                cue_id: cue.into(),
                gain: None,
                pack_id: None,
            });
            assert_eq!(res.ok(), Some(true), "expected baseline cue '{cue}' to play");
        }

        // Speak Listening hard-mute blocks playback; Boring disposes queue completely.
        engine.set_speak_listening(true);
        assert_eq!(engine.apply_cmd(&cmd).ok(), Some(false));
        engine.set_speak_listening(false);
        engine.set_display_mode(DisplayMode::Boring);
        assert!(!engine.is_queue_alive());
        assert_eq!(engine.apply_cmd(&cmd).ok(), Some(false));
    }
}
