use crate::error::PackError;
use crate::fs_safe::validate_safe_rel_path;
use crate::model::{AudioPack, ToneStep, SCHEMA_AUDIO};
use crate::validate::{check_no_extra, has_nonempty_stem_with_ext, is_ascii_slug};
use crate::{MAX_OPUS_BYTES, MAX_TONES_BYTES, MAX_WAV_BYTES};
use std::collections::BTreeMap;

/// Required WAV sample rate (22.05 kHz).
pub const WAV_SAMPLE_RATE_HZ: u32 = 22_050;
/// Required WAV channel count (mono).
pub const WAV_CHANNELS: u16 = 1;
/// Required WAV bit depth (16-bit PCM).
pub const WAV_BIT_DEPTH: u16 = 16;
/// Required WAV byte rate (`22050 * 1 * 2 = 44100`).
pub const WAV_BYTE_RATE: u32 = WAV_SAMPLE_RATE_HZ * (WAV_CHANNELS as u32) * (WAV_BIT_DEPTH as u32 / 8);
/// Required WAV block alignment (`1 * 2 = 2`).
pub const WAV_BLOCK_ALIGN: u16 = WAV_CHANNELS * (WAV_BIT_DEPTH / 8);
/// Maximum number of SFX cues per audio pack.
pub const MAX_SFX_CUES: usize = 32;
/// Maximum number of ambient tracks per audio pack.
pub const MAX_AMBIENT_TRACKS: usize = 8;
/// Maximum number of tone presets per audio pack.
pub const MAX_TONE_PRESETS: usize = 16;
/// Maximum number of steps per tone preset.
pub const MAX_TONE_STEPS: usize = 16;

/// Validates `owo.audio-pack.v1` manifest caps and field constraints.
pub fn validate_audio_manifest(audio: &AudioPack, strict: bool) -> Result<(), PackError> {
    if audio.schema != SCHEMA_AUDIO {
        return Err(PackError::UnsupportedSchema {
            schema: audio.schema.clone(),
        });
    }
    check_no_extra("audio", &audio.extra, strict)?;
    if !is_ascii_slug(&audio.id, 2, 32, true, b"_-") {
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
            if !is_ascii_slug(cue_id, 1, 32, true, b"_.-") {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.sfx.{cue_id}"),
                    reason: "invalid sfx key".to_owned(),
                });
            }
            check_no_extra(&format!("audio.sfx.{cue_id}"), &cue.extra, strict)?;
            validate_safe_rel_path(&format!("audio.sfx.{cue_id}.path"), &cue.path)?;
            if !has_nonempty_stem_with_ext(&cue.path, ".wav") {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.sfx.{cue_id}.path"),
                    reason: "sfx path must have a non-empty stem ending in .wav".to_owned(),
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
            if !is_ascii_slug(track_id, 1, 32, true, b"_.-") {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.ambient.{track_id}"),
                    reason: "invalid ambient key".to_owned(),
                });
            }
            check_no_extra(&format!("audio.ambient.{track_id}"), &track.extra, strict)?;
            validate_safe_rel_path(&format!("audio.ambient.{track_id}.path"), &track.path)?;
            if !(has_nonempty_stem_with_ext(&track.path, ".ogg")
                || has_nonempty_stem_with_ext(&track.path, ".opus"))
            {
                return Err(PackError::SchemaViolation {
                    field: format!("audio.ambient.{track_id}.path"),
                    reason: "ambient path must have a non-empty stem ending in .ogg or .opus"
                        .to_owned(),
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
        check_no_extra("audio.tones", &tones.extra, strict)?;
        validate_safe_rel_path("audio.tones.path", &tones.path)?;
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
            validate_tone_presets("audio.tones.presets", presets, strict)?;
        }
    }

    Ok(())
}

/// Validates a map of tone presets (shared by inline `tones.presets` and on-disk `tones.json`).
pub fn validate_tone_presets(
    prefix: &str,
    presets: &BTreeMap<String, Vec<ToneStep>>,
    strict: bool,
) -> Result<(), PackError> {
    if presets.len() > MAX_TONE_PRESETS {
        return Err(PackError::AudioCapViolation {
            field: prefix.to_owned(),
            reason: format!(
                "preset count {} exceeds cap {MAX_TONE_PRESETS}",
                presets.len()
            ),
        });
    }
    for (preset_id, steps) in presets {
        if !is_ascii_slug(preset_id, 1, 32, true, b"_-") {
            return Err(PackError::SchemaViolation {
                field: format!("{prefix}.{preset_id}"),
                reason: "invalid preset key".to_owned(),
            });
        }
        if steps.is_empty() || steps.len() > MAX_TONE_STEPS {
            return Err(PackError::AudioCapViolation {
                field: format!("{prefix}.{preset_id}"),
                reason: format!(
                    "tone step count {} must be 1..={MAX_TONE_STEPS}",
                    steps.len()
                ),
            });
        }
        for (idx, step) in steps.iter().enumerate() {
            check_no_extra(&format!("{prefix}.{preset_id}[{idx}]"), &step.extra, strict)?;
            if !(20..=20_000).contains(&step.freq_hz) {
                return Err(PackError::AudioCapViolation {
                    field: format!("{prefix}.{preset_id}[{idx}].freq_hz"),
                    reason: "freq_hz must be 20..=20000".to_owned(),
                });
            }
            if !(5..=2_000).contains(&step.duration_ms) {
                return Err(PackError::AudioCapViolation {
                    field: format!("{prefix}.{preset_id}[{idx}].duration_ms"),
                    reason: "duration_ms must be 5..=2000".to_owned(),
                });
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
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if riff_size.checked_add(8) != Some(bytes.len()) {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "RIFF declared size does not match WAV file length".to_owned(),
        });
    }

    let mut offset = 12usize;
    let mut saw_fmt = false;
    let mut saw_data = false;

    while offset < bytes.len() {
        let header_end = offset
            .checked_add(8)
            .ok_or_else(|| PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "WAV chunk offset overflow".to_owned(),
            })?;
        if header_end > bytes.len() {
            return Err(PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "unexpected trailing bytes at end of WAV".to_owned(),
            });
        }
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let data_start = header_end;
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
            let byte_rate = u32::from_le_bytes([
                bytes[data_start + 8],
                bytes[data_start + 9],
                bytes[data_start + 10],
                bytes[data_start + 11],
            ]);
            let block_align = u16::from_le_bytes([bytes[data_start + 12], bytes[data_start + 13]]);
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
                || byte_rate != WAV_BYTE_RATE
                || block_align != WAV_BLOCK_ALIGN
            {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: format!(
                        "WAV must be {WAV_BIT_DEPTH}-bit mono {WAV_SAMPLE_RATE_HZ} Hz PCM (byte_rate={WAV_BYTE_RATE}, block_align={WAV_BLOCK_ALIGN})"
                    ),
                });
            }
            saw_fmt = true;
        } else if chunk_id == b"data" {
            if !saw_fmt {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: "WAV 'data' chunk appeared before 'fmt ' chunk".to_owned(),
                });
            }
            if chunk_size == 0 || !chunk_size.is_multiple_of(usize::from(WAV_BLOCK_ALIGN)) {
                return Err(PackError::AudioAssetInvalid {
                    path: path.to_owned(),
                    reason: "WAV 16-bit PCM 'data' chunk must be non-empty and 2-byte aligned"
                        .to_owned(),
                });
            }
            saw_data = true;
        }
        let padded = chunk_size
            .checked_add(chunk_size & 1)
            .ok_or_else(|| PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "WAV padded chunk length overflow".to_owned(),
            })?;
        offset = data_start
            .checked_add(padded)
            .ok_or_else(|| PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "WAV next chunk offset overflow".to_owned(),
            })?;
        if offset > bytes.len() {
            return Err(PackError::AudioAssetInvalid {
                path: path.to_owned(),
                reason: "WAV chunk padding extends past EOF".to_owned(),
            });
        }
    }

    if !saw_fmt || !saw_data {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "WAV missing required 'fmt ' or 'data' chunk".to_owned(),
        });
    }
    Ok(())
}

/// Validates an Opus OGG ambient asset (`<= 512 KiB`, Ogg BOS page framing + 19-byte `OpusHead`).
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
    // Ogg page header is 27 bytes + `page_segments` lacing bytes + payload.
    if bytes.len() < 27 || &bytes[0..4] != b"OggS" {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "missing OggS container magic".to_owned(),
        });
    }
    let ogg_version = bytes[4];
    let header_type = bytes[5];
    let page_segments = usize::from(bytes[26]);
    if ogg_version != 0 || (header_type & 0x02) == 0 || page_segments == 0 {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "invalid Ogg BOS page header (version/flags/segments)".to_owned(),
        });
    }
    let payload_start = 27 + page_segments;
    if bytes.len() < payload_start + 19 {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "truncated Ogg/OpusHead identification page".to_owned(),
        });
    }
    let lacing_sum: usize = bytes[27..payload_start]
        .iter()
        .map(|&b| usize::from(b))
        .sum();
    if lacing_sum < 19 || payload_start + lacing_sum > bytes.len() {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "invalid Ogg segment table length for OpusHead".to_owned(),
        });
    }
    let opus_head = &bytes[payload_start..payload_start + 19];
    if &opus_head[0..8] != b"OpusHead" || (opus_head[8] & 0xf0) != 0 || opus_head[9] == 0 {
        return Err(PackError::AudioAssetInvalid {
            path: path.to_owned(),
            reason: "invalid OpusHead identification header".to_owned(),
        });
    }
    Ok(())
}
