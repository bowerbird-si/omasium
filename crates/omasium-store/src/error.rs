//! Typed errors for `omasium-store` SQLite persistence, migrations, and restore.

use crate::hlc::HlcError;
use omasium_core::CoreError;
use omasium_engine::UlidError;
use thiserror::Error;

/// Errors returned by [`crate::Store`] operations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid ULID in store: {0}")]
    Ulid(#[from] UlidError),
    #[error("invalid HLC timestamp in store: {0}")]
    Hlc(#[from] HlcError),
    #[error("core state error during restore: {0}")]
    Core(#[from] CoreError),
    #[error("migration v{version} ('{name}') failed: {reason}")]
    MigrationFailed {
        version: u32,
        name: String,
        reason: String,
    },
    #[error(
        "migration checksum mismatch at version {version}: stored '{stored}', expected '{expected}'"
    )]
    MigrationChecksumMismatch {
        version: u32,
        stored: String,
        expected: String,
    },
    #[error("database integrity check failed: {0}")]
    IntegrityFailed(String),
    #[error("invalid persisted data: {0}")]
    InvalidData(String),
}
