//! Shared shape and classification for session artifacts.
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArtifactEntry {
    pub title: String,
    pub kind: String,
    pub updated_label: String,
    pub preview: String,
    pub path: Option<PathBuf>,
    /// Populated for remote-host `ArtifactRef` entries that must be pulled via `ptyd.artifact_pull`.
    pub remote_ref: Option<crate::ArtifactRef>,
}

/// Formats an elapsed duration in seconds into a compact relative age (`just now`, `2m`, `1h`, `3d`).
#[must_use]
pub fn format_relative_age(elapsed_secs: u64) -> String {
    if elapsed_secs < 60 {
        "just now".to_owned()
    } else if elapsed_secs < 3_600 {
        format!("{}m", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h", elapsed_secs / 3_600)
    } else {
        format!("{}d", elapsed_secs / 86_400)
    }
}

/// Returns a display kind for supported OwO artifact files, or `None` for non-artifact files.
#[must_use]
pub fn artifact_kind_from_path(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => Some("HTML"),
        Some("md" | "markdown") => Some("Markdown"),
        Some("txt") => Some("Text"),
        Some("png") => Some("PNG"),
        Some("json") => Some("JSON"),
        Some("pdf") => Some("PDF"),
        _ => None,
    }
}

/// Returns `true` when clicking `path` should trigger an external open action (`.html`/`.png`/`.pdf`)
/// rather than an inline UTF-8 text preview (`.md`/`.txt`/`.json`).
#[must_use]
pub fn is_external_open_artifact(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm" | "png" | "pdf")
    )
}
