//! Error types for `omasium-routing` (`BWB-1680`–`BWB-1684`).

use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by the external link pipeline and `routing.toml` persistence.
#[derive(Debug, Error)]
pub enum RoutingError {
    #[error("invalid URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("blocked dangerous URL scheme in `{url}`")]
    BlockedUrlScheme { url: String },

    #[error("invalid routing rule: {reason}")]
    InvalidRule { reason: String },

    #[error("filesystem error at `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse routing.toml at `{path}`: {source}")]
    TomlParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("failed to serialize routing.toml: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
}
