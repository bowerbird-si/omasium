//! Error types for `omasium-library` (Saved Bookmarks, Netscape HTML import/export,
//! and Plain-Text Reading List management).

use omasium_core::Ulid;
use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by bookmark and reading-list operations.
#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("persistence store error: {0}")]
    Store(#[from] omasium_store::StoreError),

    #[error("content extraction error: {0}")]
    Extract(#[from] omasium_extract::ExtractError),

    #[error("filesystem error at `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("blocked dangerous or unsupported URL scheme in `{url}`")]
    BlockedUrlScheme { url: String },

    #[error(
        "saving from a Private window to disk requires explicit user confirmation (explicit_private_consent = true)"
    )]
    PrivateWriteRequiresConsent,

    #[error("invalid Netscape Bookmark HTML: {reason}")]
    InvalidBookmarkHtml { reason: String },

    #[error("bookmark `{id}` not found")]
    BookmarkNotFound { id: Ulid },

    #[error("reading list item `{id}` not found")]
    ReadingItemNotFound { id: Ulid },

    #[error("invalid reading_list.filename template `{template}`: {reason}")]
    InvalidFilenameTemplate { template: String, reason: String },

    #[error("resolved path `{path}` escapes configured directory")]
    PathEscape { path: PathBuf },

    #[error("failed to parse reading list frontmatter in `{path}`: {reason}")]
    FrontmatterParse { path: PathBuf, reason: String },
}
