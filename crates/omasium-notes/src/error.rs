//! Typed errors for `omasium-notes` (`BWB-1518`–`BWB-1522`).

use omasium_protocol::ActionStatus;
use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by owner-only Markdown note operations.
#[derive(Debug, Error)]
pub enum NotesError {
    /// External clients, tab loans, and `OrganizeGrant` callers are strictly denied.
    #[error("notes are strictly owner-only; caller kind '{caller_kind}' is denied")]
    OwnerOnlyDenied { caller_kind: String },

    /// Attempting to write a note from a Private window without explicit user consent.
    #[error(
        "refusing silent disk write for a Private window note; explicit human confirmation is required"
    )]
    PrivateWriteRequiresConsent,

    /// Dangerous or disallowed URL scheme (e.g. `javascript:`, `data:`, `file:`).
    #[error("refused note key for disallowed URL scheme in '{url}'")]
    BlockedUrlScheme { url: String },

    /// Invalid or unparseable URL for a Page-scoped note.
    #[error("invalid page URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    /// Invalid or unsafe workspace slug.
    #[error(
        "invalid workspace slug '{raw}': must contain ASCII letters or digits without path separators"
    )]
    InvalidWorkspaceSlug { raw: String },

    /// Attempted to append an empty selection quote.
    #[error("cannot append an empty selection quote to a note")]
    EmptySelectionQuote,

    /// Attempted path escape outside configured `notes.dir`.
    #[error("resolved note path '{}' escapes configured notes directory", path.display())]
    PathEscape { path: PathBuf },

    /// Filesystem I/O failure.
    #[error("I/O error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl NotesError {
    /// Map a note error to its corresponding stable protocol [`ActionStatus`].
    #[must_use]
    pub const fn to_action_status(&self) -> ActionStatus {
        match self {
            Self::OwnerOnlyDenied { .. }
            | Self::BlockedUrlScheme { .. }
            | Self::PathEscape { .. } => ActionStatus::Denied,
            Self::PrivateWriteRequiresConsent => ActionStatus::PendingDecision,
            Self::InvalidUrl { .. }
            | Self::InvalidWorkspaceSlug { .. }
            | Self::EmptySelectionQuote => ActionStatus::Unsupported,
            Self::Io { .. } => ActionStatus::Disconnected,
        }
    }
}
