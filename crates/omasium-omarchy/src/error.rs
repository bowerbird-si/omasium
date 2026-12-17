//! Unified error types for `omasium-omarchy`.

use std::path::PathBuf;
use thiserror::Error;

/// Errors emitted by Omarchy desktop integration adapters.
#[derive(Debug, Error)]
pub enum OmarchyError {
    #[error("failed to read theme file `{path}`: {source}")]
    ThemeRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse theme file `{path}`: {message}")]
    ThemeParse { path: PathBuf, message: String },

    #[error("failed to watch Omarchy theme directory: {0}")]
    ThemeWatch(String),

    #[error("Hyprland compositor is unavailable: {0}")]
    HyprlandUnavailable(String),

    #[error("Hyprland IPC socket error: {0}")]
    HyprlandSocket(#[source] std::io::Error),

    #[error("Hyprland IPC protocol error: {0}")]
    HyprlandProtocol(String),

    #[error("Hyprland command rejected: {0}")]
    HyprlandCommandFailed(String),

    #[error("invalid Hyprland window rule: {0}")]
    InvalidWindowRule(String),

    #[error("invalid global shortcut configuration: {0}")]
    InvalidShortcut(String),

    #[error("MPRIS integration is disabled by configuration")]
    MprisDisabled,

    #[error("MPRIS D-Bus service error: {0}")]
    MprisDbus(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
