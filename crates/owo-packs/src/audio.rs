use crate::error::PackError;
use crate::model::AudioPack;
use crate::{MAX_OPUS_BYTES, MAX_TONES_BYTES, MAX_WAV_BYTES};

/// Required WAV sample rate (22.05 kHz).
pub const WAV_SAMPLE_RATE_HZ: u32 = 22_050;
/// Required WAV channel count (mono).
pub const WAV_CHANNELS: u16 = 1;
/// Required WAV bit depth (16-bit PCM).
pub const WAV_BIT_DEPTH: u16 = 16;
/// Maximum number of SFX cues per audio pack.
pub const MAX_SFX_CUES: usize = 32;
/// Maximum number of ambient tracks per audio pack.
pub const MAX_AMBIENT_TRACKS: usize = 8;
/// Maximum number of tone presets per audio pack.
pub const MAX_TONE_PRESETS: usize = 16;
/// Maximum number of steps per tone preset.
pub const MAX_TONE_STEPS: usize = 16;

/// Validates `owo.audio-pack.v1` manifest caps and field constraints.
pub fn validate_audio_manifest(
    audio: &AudioPack,
    strict: bool,
    check_path: impl Fn(&str, &str) -> Result<(), PackError>,
) -> Result<(), PackError> {
    if audio.schema != crate::model::SCHEMA_AUDIO {
        return Err(PackError::UnsupportedSchema {
            schema: audio.schema.clone(),
        });
    }
    if strict && !audio.extra.is_empty() {
        if let Some(k) = audio.extra.keys().next() {
            return Err(PackError::UnknownField {
                path: "audio".to_owned(),
                field: k.clone(),
            });
        }
    }
    if !is_pack_id(&audio.id) {
        return Err(PackError::SchemaViolation {
            field: "audio.id".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
        });
    }
    let name_len = audio.name.chars().count();
    if name_len == 0 || name_len > 48 {
        return Err(PackError::SchemaViolation {
            field: "audio.name".to_owned(),
            reason: "length must be 1..=48".to_owned(),
        });
    }
    if audio.default_enabled == Some(true) {
        return Err(PackError::AudioCapViolation {
            field: "audio.default_enabled".to_owned(),
            reason: "audio packs must default to disabled (false)".to_owned(),
        });
    }
    if audio.respect_speak_mute == Some(false) {
        return Err(PackError::AudioCapViolation {
            field: "audio.respect_speak_mute".to_owned(),
            reason: "audio packs must respect OwO Speak Listening hard-mute (true)".to_owned(),
        });
    }
    if audio.sfx.is_none() && audio.ambient.is_none() && audio.tones.is_none() {
        return Err(PackError::SchemaViolation {
            field: "audio".to_owned(),
            reason: "at least one of sfx, ambient, or tones is required".to_owned(),
        });
    }

    if let Some(sfx) = &audio.sfx {
        if sfx.len() > MAX_SFX_CUES {
            return Err(PackError::AudioCapViolation {
                field: "audio.sfx".to_owned(),
                reason: format!("sfx cue count {} exceeds cap {MAX_SFX_CUES}", sfx.len()),
            });
        }
        for (cue_id, cue) in sfx {
            if !is_cue_key(cue_id) {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.sfx.{cue_id}"),
                    reason: "invalid sfx key".to_owned(),
                });
            }
            if strict && !cue.extra.is_empty() {
                if let Some(k) = cue.extra.keys().next() {
                    return Err(PackError::UnknownField {
                        path: format!("audio.sfx.{cue_id}"),
                        field: k.clone(),
                    });
                }
            }
            check_path(&format!("audio.sfx.{cue_id}.path"), &cue.path)?;
            if !cue.path.ends_with(".wav") {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.sfx.{cue_id}.path"),
                    reason: "sfx path must end with .wav".to_owned(),
                });
            }
            if cue.byte_len == 0 || cue.byte_len > MAX_WAV_BYTES {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.sfx.{cue_id}.byte_len"),
                    reason: format!("WAV byte_len {} must be 1..={MAX_WAV_BYTES}", cue.byte_len),
                });
            }
            if cue.sample_rate_hz != WAV_SAMPLE_RATE_HZ {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.sfx.{cue_id}.sample_rate_hz"),
                    reason: format!("must be {WAV_SAMPLE_RATE_HZ} Hz"),
                });
            }
            if cue.channels != WAV_CHANNELS {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.sfx.{cue_id}.channels"),
                    reason: format!("must be {WAV_CHANNELS} (mono)"),
                });
            }
            if cue.bit_depth != WAV_BIT_DEPTH {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.sfx.{cue_id}.bit_depth"),
                    reason: format!("must be {WAV_BIT_DEPTH}-bit"),
                });
            }
            if let Some(gain) = cue.gain {
                if !gain.is_finite() || !(0.0..=1.0).contains(&gain) {
                    return Err(PackError::AudioCapViolation {
                        field: format!("audio.sfx.{cue_id}.gain"),
                        reason: "gain must be in 0.0..=1.0".to_owned(),
                    });
                }
            }
        }
    }

    if let Some(ambient) = &audio.ambient {
        if ambient.len() > MAX_AMBIENT_TRACKS {
            return Err(PackError::AudioCapViolation {
                field: "audio.ambient".to_owned(),
                reason: format!(
                    "ambient track count {} exceeds cap {MAX_AMBIENT_TRACKS}",
                    ambient.len()
                ),
            });
        }
        for (track_id, track) in ambient {
            if !is_cue_key(track_id) {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.ambient.{track_id}"),
                    reason: "invalid ambient key".to_owned(),
                });
            }
            if strict && !track.extra.is_empty() {
                if let Some(k) = track.extra.keys().next() {
                    return Err(PackError::UnknownField {
                        path: format!("audio.ambient.{track_id}"),
                        field: k.clone(),
                    });
                }
            }
            check_path(&format!("audio.ambient.{track_id}.path"), &track.path)?;
            if !(track.path.ends_with(".ogg") || track.path.ends_with(".opus")) {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.ambient.{track_id}.path"),
                    reason: "ambient path must end with .ogg or .opus".to_owned(),
                });
            }
            if track.codec != "opus" {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.ambient.{track_id}.codec"),
                    reason: "codec must be 'opus'".to_owned(),
                });
            }
            if track.byte_len == 0 || track.byte_len > MAX_OPUS_BYTES {
                return Err(PackError::AudioCapViolation {
                    field: format!("audio.ambient.{track_id}.byte_len"),
                    reason: format!(
                        "Opus byte_len {} must be 1..={MAX_OPUS_BYTES}",
                        track.byte_len
                    ),
                });
            }
            if let Some(gain) = track.gain {
                if !gain.is_finite() || !(0.0..=1.0).contains(&gain) {
                    return Err(PackError::AudioCapViolation {
                        field: format!("audio.ambient.{track_id}.gain"),
                        reason: "gain must be in 0.0..=1.0".to_owned(),
                    });
                }
            }
        }
    }

    if let Some(tones) = &audio.tones {
        if strict && !tones.extra.is_empty() {
            if let Some(k) = tones.extra.keys().next() {
                return Err(PackError::UnknownField {
                    path: "audio.tones".to_owned(),
                    field: k.clone(),
                });
            }
        }
        check_path("audio.tones.path", &tones.path)?;
        if !(tones.path == "tones.json" || tones.path.ends_with("/tones.json")) {
            return Err(PackError::SchemaViolation {
                field: "audio.tones.path".to_owned(),
                reason: "tones path must target tones.json".to_owned(),
            });
        }
        if tones.byte_len == 0 || tones.byte_len > MAX_TONES_BYTES {
            return Err(PackError::AudioCapViolation {
                field: "audio.tones.byte_len".to_owned(),
                reason: format!(
                    "tones.json byte_len {} must be 1..={MAX_TONES_BYTES}",
                    tones.byte_len
                ),
            });
        }
        if let Some(presets) = &tones.presets {
            if presets.len() > MAX_TONE_PRESETS {
                return Err(PackError::AudioCapViolation {
                    field: "audio.tones.presets".to_owned(),
                    reason: format!(
                        "preset count {} exceeds cap {MAX_TONE_PRESETS}",
                        presets.len()
                    ),
                });
            }
            for (preset_id, steps) in presets {
                if !is_preset_key(preset_id) {
                    return Err(PackError::SchemaViolation {
                        field: format!("audio.tones.presets.{preset_id}"),
                        reason: "invalid preset key".to_owned(),
                    });
                }
                if steps.is_empty() || steps.len() > MAX_TONE_STEPS {
                    return Err(PackError::AudioCapViolation {
                        field: format!("audio.tones.presets.{preset_id}"),
                        reason: format!("tone step count {} must be 1..={MAX_TONE_STEPS}", steps.len()),
                    });
                }
                for (idx, step) in steps.iter().enumerate() {
                    if strict && !step.extra.is_empty() {
                        if let Some(k) = step.extra.keys().next() {
                            return Err(PackError::UnknownField {
                                path: format!("audio.tones.presets.{preset_id}[{idx}]"),
                                field: k.clone(),
                            });
                        }
                    }
                    if !(20..=20_000).contains(&step.freq_hz) {
                        return Err(PackError::AudioCapViolation {
                            field: format!("audio.tones.presets.{preset_id}[{idx}].freq_hz"),
                            reason: "freq_hz must be 20..=20000".to_owned(),
                        });
                    }
                    if !(5..=2_000).contains(&step.duration_ms) {
                        return Err(PackError::AudioCapViolation {
                            field: format!("audio.tones.presets.{preset_id}[{idx}].duration_ms"),
                            reason: "duration_ms must be 5..=2000".to_owned(),
                        });
                    }
                }
            }
        }
    }

    Ok(())
}

/// Validates a 16-bit mono 22.05 kHz PCM WAV file on disk (`<= 128 KiB`).
pub fn validate_wav_bytes(path: &str, bytes: &[u8], expected_len: u64) -> Result<(), PackError> {
    let actual_len = bytes.len() as u64;
    if actual_len == 0 || actual_len > MAX_WAV_BYTES {
        return Err(PackError::AudioCapViolation {
            field: path.to_owned(),
            reason: format!("WAV size {actual_len} exceeds cap {MAX_WAV_BYTES}"),
        });
    }
    if actual_len != expected_len {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: format!(
                "WAV actual byte length {actual_len} does not match manifest byte_len {expected_len}"
            ),
        });
    }
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "invalid RIFF/WAVE header".to_owned(),
        });
    }

    let mut offset = 12usize;
    let mut saw_fmt = false;
    let mut saw_data = false;

    while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(chunk_size)
            .ok_or_else(|| PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "WAV chunk length overflow".to_owned(),
            })?;
        if data_end > bytes.len() {
            return Err(PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "truncated WAV chunk".to_owned(),
            });
        }
        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: "WAV fmt chunk shorter than 16 bytes".to_owned(),
                });
            }
            let audio_format = u16::from_le_bytes([bytes[data_start], bytes[data_start + 1]]);
            let channels = u16::from_le_bytes([bytes[data_start + 2], bytes[data_start + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[data_start + 4],
                bytes[data_start + 5],
                bytes[data_start + 6],
                bytes[data_start + 7],
            ]);
            let bits_per_sample =
                u16::from_le_bytes([bytes[data_start + 14], bytes[data_start + 15]]);
            if audio_format != 1 {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: format!("WAV must be PCM format 1, got {audio_format}"),
                });
            }
            if channels != WAV_CHANNELS
                || sample_rate != WAV_SAMPLE_RATE_HZ
                || bits_per_sample != WAV_BIT_DEPTH
            {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: format!(
                        "WAV must be {WAV_BIT_DEPTH}-bit mono {WAV_SAMPLE_RATE_HZ} Hz, got {bits_per_sample}-bit {channels}ch {sample_rate} Hz"
                    ),
                });
            }
            saw_fmt = true;
        } else if chunk_id == b"data" {
            saw_data = true;
        }
        // RIFF chunks are word-aligned (padded by 1 byte when odd-sized).
        let padded = chunk_size.checked_add(chunk_size & 1).unwrap_or(chunk_size);
        offset = data_start.saturating_add(padded);
    }

    if !saw_fmt || !saw_data {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "WAV missing required 'fmt ' or 'data' chunk".to_owned(),
        });
    }
    Ok(())
}

/// Validates an Opus OGG ambient asset (`<= 512 KiB`, `OggS` magic + `OpusHead` packet).
pub fn validate_opus_bytes(path: &str, bytes: &[u8], expected_len: u64) -> Result<(), PackError> {
    let actual_len = bytes.len() as u64;
    if actual_len == 0 || actual_len > MAX_OPUS_BYTES {
        return Err(PackError::AudioCapViolation {
            field: path.to_owned(),
            reason: format!("Opus size {actual_len} exceeds cap {MAX_OPUS_BYTES}"),
        });
    }
    if actual_len != expected_len {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: format!(
                "Opus actual byte length {actual_len} does not match manifest byte_len {expected_len}"
            ),
        });
    }
    if bytes.len() < 36 || &bytes[0..4] != b"OggS" {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "missing OggS container magic".to_owned(),
        });
    }
    let header_window = &bytes[..bytes.len().min(512)];
    if !header_window.windows(8).any(|w| w == b"OpusHead") {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "missing OpusHead identification header".to_owned(),
        });
    }
    Ok(())
}

fn is_pack_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn is_cue_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..].iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'.' || *b == b'-'
        })
}

fn is_preset_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}
