// SPDX-License-Identifier: Apache-2.0

//! Pure pre-flight `.gcode.3mf` ZIP structural validation, FTP remote path sanitization,
//! and `UploadTarget` -> Bambu MQTT `project_file` URI mapping.

use std::fs::File;
use std::io::{Cursor, Seek, SeekFrom};
use std::path::Path;

use crate::core::{PrintError, UploadTarget};
use crate::slicer::{archive_has_plate_gcode, open_regular_nofollow, InspectLimits};

pub const MAX_REMOTE_SEGMENT_LEN: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUploadTarget {
    pub remote_dir: Option<String>,
    pub remote_filename: String,
    pub remote_path: String,
    pub project_url: String,
}

impl ResolvedUploadTarget {
    #[must_use]
    pub fn sd_card_file_url(&self) -> String {
        let rel = self
            .remote_path
            .strip_prefix('/')
            .unwrap_or(&self.remote_path);
        format!("file:///mnt/sdcard/{rel}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated3mfMeta {
    pub file_size: u64,
    pub plate_entry: String,
}

pub fn sanitize_remote_filename(filename: &str) -> Result<&str, PrintError> {
    if filename.is_empty() || filename.trim() != filename {
        return Err(PrintError::ProtocolError(
            "remote filename must not be empty or contain surrounding whitespace".to_owned(),
        ));
    }
    if filename.len() > MAX_REMOTE_SEGMENT_LEN {
        return Err(PrintError::ProtocolError(format!(
            "remote filename exceeds maximum length of {MAX_REMOTE_SEGMENT_LEN} bytes"
        )));
    }
    if filename.bytes().any(|b| b.is_ascii_control()) {
        return Err(PrintError::ProtocolError(
            "remote filename must not contain NUL, CR, LF, or control characters".to_owned(),
        ));
    }
    if filename.contains('/') || filename.contains('\\') {
        return Err(PrintError::ProtocolError(
            "remote filename must not contain path separators ('/' or '\\')".to_owned(),
        ));
    }
    if filename == "." || filename.contains("..") {
        return Err(PrintError::ProtocolError(
            "remote filename must not contain parent directory traversal ('..')".to_owned(),
        ));
    }
    Ok(filename)
}

pub fn sanitize_remote_dir(dir: Option<&str>) -> Result<Option<String>, PrintError> {
    let Some(raw) = dir else {
        return Ok(None);
    };
    if raw.is_empty() || raw.trim() != raw {
        return Err(PrintError::ProtocolError(
            "remote directory must not be empty or contain surrounding whitespace".to_owned(),
        ));
    }
    if raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(PrintError::ProtocolError(
            "remote directory must not contain NUL, CR, LF, or control characters".to_owned(),
        ));
    }
    if raw.contains('\\') {
        return Err(PrintError::ProtocolError(
            "remote directory must not contain backslashes".to_owned(),
        ));
    }

    let stripped = raw.strip_prefix('/').unwrap_or(raw);
    if stripped.is_empty() {
        return Err(PrintError::ProtocolError(
            "remote directory must name a directory or be omitted (None for root)".to_owned(),
        ));
    }

    let mut normalized_segments = Vec::new();
    for segment in stripped.split('/') {
        if segment.is_empty()
            || segment.trim() != segment
            || segment == "."
            || segment.contains("..")
            || segment.len() > MAX_REMOTE_SEGMENT_LEN
        {
            return Err(PrintError::ProtocolError(format!(
                "remote directory contains invalid path segment: '{segment}'"
            )));
        }
        normalized_segments.push(segment);
    }

    Ok(Some(normalized_segments.join("/")))
}

pub fn resolve_upload_paths(target: &UploadTarget) -> Result<ResolvedUploadTarget, PrintError> {
    let filename = sanitize_remote_filename(&target.remote_filename)?.to_owned();
    let dir = sanitize_remote_dir(target.remote_dir.as_deref())?;

    let (remote_path, project_url) = match &dir {
        Some(clean_dir) => (
            format!("/{clean_dir}/{filename}"),
            format!("ftp:///{clean_dir}/{filename}"),
        ),
        None => (format!("/{filename}"), format!("ftp:///{filename}")),
    };

    Ok(ResolvedUploadTarget {
        remote_dir: dir,
        remote_filename: filename,
        remote_path,
        project_url,
    })
}

fn map_inspect_error(err: crate::slicer::InspectError) -> PrintError {
    PrintError::ProtocolError(err.to_string())
}

pub fn validate_3mf_bytes(data: &[u8], plate_index: u32) -> Result<Validated3mfMeta, PrintError> {
    let file_size = u64::try_from(data.len())
        .map_err(|_| PrintError::ProtocolError("3MF archive size overflows u64".to_owned()))?;
    let cursor = Cursor::new(data);
    validate_3mf_reader(cursor, file_size, plate_index)
}

pub fn validate_3mf_file(path: &Path, plate_index: u32) -> Result<Validated3mfMeta, PrintError> {
    validate_open_3mf_file(open_3mf_file(path)?, plate_index).map(|(_file, meta)| meta)
}

pub(crate) fn open_3mf_file(path: &Path) -> Result<File, PrintError> {
    open_regular_nofollow(path, InspectLimits::default().max_archive_file_bytes)
        .map(|(file, _size)| file)
        .map_err(map_inspect_error)
}

pub(crate) fn validate_open_3mf_file(
    mut file: File,
    plate_index: u32,
) -> Result<(File, Validated3mfMeta), PrintError> {
    let opened_meta = file.metadata()?;
    if !opened_meta.is_file() {
        return Err(PrintError::ProtocolError(
            "local 3MF must be a regular file".to_owned(),
        ));
    }
    let meta = validate_3mf_reader(&file, opened_meta.len(), plate_index)?;
    file.seek(SeekFrom::Start(0))?;
    Ok((file, meta))
}

/// Streams an already-verified open archive without re-parsing ZIP structure.
pub(crate) fn rewind_open_3mf_file(mut file: File) -> Result<(File, u64), PrintError> {
    let opened_meta = file.metadata()?;
    if !opened_meta.is_file() {
        return Err(PrintError::ProtocolError(
            "local 3MF must be a regular file".to_owned(),
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((file, opened_meta.len()))
}

fn validate_3mf_reader<R: std::io::Read + Seek>(
    reader: R,
    file_size: u64,
    plate_index: u32,
) -> Result<Validated3mfMeta, PrintError> {
    if plate_index == 0 {
        return Err(PrintError::ProtocolError(
            "3MF plate_index must be 1-based (>= 1)".to_owned(),
        ));
    }
    let target_entry = format!("Metadata/plate_{plate_index}.gcode");
    let present =
        archive_has_plate_gcode(reader, file_size, plate_index).map_err(map_inspect_error)?;
    if !present {
        return Err(PrintError::ProtocolError(format!(
            "3MF archive is missing required sliced plate entry '{target_entry}'"
        )));
    }
    Ok(Validated3mfMeta {
        file_size,
        plate_entry: target_entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn sliced_bytes() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut buf = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("Metadata/plate_1.gcode", opts)?;
        writer.write_all(b"G1 X1\n")?;
        writer.finish()?;
        Ok(buf.into_inner())
    }

    #[test]
    fn zip_archive_plate_check_accepts_sliced_archive_and_rejects_missing_plate(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = sliced_bytes()?;
        let meta = validate_3mf_bytes(&bytes, 1)?;
        assert_eq!(meta.plate_entry, "Metadata/plate_1.gcode");
        assert!(validate_3mf_bytes(&bytes, 2).is_err());
        assert!(validate_3mf_bytes(b"not-a-zip", 1).is_err());
        assert!(validate_3mf_bytes(&bytes, 0).is_err());
        Ok(())
    }

    #[test]
    fn remote_sanitizers_still_reject_traversal() -> Result<(), Box<dyn std::error::Error>> {
        assert!(sanitize_remote_filename("../x.3mf").is_err());
        assert!(sanitize_remote_dir(Some("cache/../x")).is_err());
        let resolved = resolve_upload_paths(&UploadTarget {
            remote_filename: "job.gcode.3mf".to_owned(),
            remote_dir: Some("cache".to_owned()),
        })?;
        assert_eq!(resolved.remote_path, "/cache/job.gcode.3mf");
        Ok(())
    }
}
