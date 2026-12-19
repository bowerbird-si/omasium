//! Wayland Outbound Download Drag-Out & `text/uri-list` Handoff (`BWB-1687`, `docs/downloads-media.md`).
//!
//! Formats completed download file paths as RFC 2483 `text/uri-list` (`file:///...\r\n`)
//! with strict percent-encoding so Linux desktop apps (Nautilus, Dolphin, Slack,
//! Discord, Obsidian, Hyprland terminals) accept dropped or pasted files directly.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gpui::{
    Context, ExternalDragPayload, FileDragPaths, FontWeight, Window, div, prelude::*, px, rgb,
};

use crate::Theme;

/// GPUI drag payload carried while dragging a completed download row out of Omasium.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadDragPayload {
    pub filename: String,
    pub path: String,
    pub uri_list: String,
}

impl DownloadDragPayload {
    #[must_use]
    pub fn from_path(filename: impl Into<String>, path: impl Into<String>) -> Self {
        let filename = filename.into();
        let path = path.into();
        let uri_list = encode_file_uri_list(std::slice::from_ref(&path));
        Self {
            filename,
            path,
            uri_list,
        }
    }

    /// Resolve a native GPUI [`ExternalDragPayload::Files`] for Wayland
    /// `wl_data_device.start_drag` (`text/uri-list`) when the dragged file exists on disk.
    #[must_use]
    pub fn to_external_drag_payload(&self) -> Option<ExternalDragPayload> {
        let path = PathBuf::from(self.path.trim());
        if !path.is_absolute() || !path.exists() {
            return None;
        }
        let is_dir = path.is_dir();
        Some(ExternalDragPayload::Files(FileDragPaths::new([(
            path, is_dir,
        )])))
    }
}

/// Compact floating drag preview pill rendered under the cursor while dragging a download.
pub struct DownloadDragGhost {
    pub filename: String,
}

impl gpui::Render for DownloadDragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        div()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.accent))
            .text_size(px(theme.text_meta()))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme.foreground))
            .child(format!("Drop file: {}", self.filename))
    }
}

/// Percent-encode an absolute filesystem path into a canonical `file:///...` URI (RFC 8089).
#[must_use]
pub fn path_to_file_uri(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return None;
    }
    let mut out = String::from("file://");
    for byte in trimmed.as_bytes() {
        let keep = matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/'
        );
        if keep {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(out)
}

/// Encode one or more filesystem paths into an RFC 2483 `text/uri-list` payload (`\r\n` terminated).
#[must_use]
pub fn encode_file_uri_list(paths: &[String]) -> String {
    let mut out = String::new();
    for p in paths {
        if let Some(uri) = path_to_file_uri(p) {
            out.push_str(&uri);
            out.push_str("\r\n");
        }
    }
    out
}

/// Export a completed download file onto Wayland's `wl_data_device` clipboard as
/// `text/uri-list` via `wl-copy` (when installed) so users can drag or paste files
/// straight into file managers, chat apps, and editors on Hyprland/Sway.
pub fn export_download_uri_to_wayland(path: &str) -> Result<String, String> {
    let file_path = Path::new(path);
    if !file_path.is_absolute() {
        return Err("download path is not absolute".to_owned());
    }
    if !file_path.exists() {
        return Err(format!("file no longer exists at {path}"));
    }
    let uri_list = encode_file_uri_list(&[path.to_owned()]);
    if uri_list.is_empty() {
        return Err("could not encode file URI".to_owned());
    }

    if let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", "text/uri-list"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(uri_list.as_bytes());
        }
        let _ = child.wait();
    }
    Ok(uri_list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_rfc2483_file_uri_list_with_percent_encoding() {
        let uri = path_to_file_uri("/home/rutty/Downloads/My Report #1 (final).pdf").unwrap();
        assert_eq!(
            uri,
            "file:///home/rutty/Downloads/My%20Report%20%231%20%28final%29.pdf"
        );
        let list = encode_file_uri_list(&[
            "/tmp/a.png".to_owned(),
            "relative/ignored.txt".to_owned(),
            "/tmp/b c.tar.gz".to_owned(),
        ]);
        assert_eq!(list, "file:///tmp/a.png\r\nfile:///tmp/b%20c.tar.gz\r\n");
    }

    #[test]
    fn rejects_empty_and_relative_paths() {
        assert!(path_to_file_uri("").is_none());
        assert!(path_to_file_uri("Downloads/foo.pdf").is_none());
    }

    #[test]
    fn external_drag_payload_resolves_real_absolute_files_only() {
        let missing = DownloadDragPayload::from_path("ghost.bin", "/nonexistent/ghost.bin");
        assert!(missing.to_external_drag_payload().is_none());

        let relative = DownloadDragPayload::from_path("rel.txt", "rel.txt");
        assert!(relative.to_external_drag_payload().is_none());

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("report.pdf");
        std::fs::write(&file_path, b"%PDF-1.7").unwrap();
        let real = DownloadDragPayload::from_path("report.pdf", file_path.display().to_string());
        let Some(ExternalDragPayload::Files(paths)) = real.to_external_drag_payload() else {
            panic!("expected ExternalDragPayload::Files for existing download");
        };
        assert_eq!(paths.entries(), &[(file_path, false)]);
    }
}
