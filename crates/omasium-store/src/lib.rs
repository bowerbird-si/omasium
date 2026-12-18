//! Sync-ready SQLite persistence (`WAL` mode, foreign keys, transactional
//! versioned migrations, ULID primary keys, Hybrid Logical Clock timestamps,
//! soft-delete tombstones, FTS5 search indexes, and ordered session snapshot
//! save/restore excluding Private windows, loans, and active grants).
//!
//! Implements `docs/implementation.md` Phase 4.4 and `docs/sync.md` §3.

pub mod error;
pub mod hlc;
pub mod migrations;
pub mod records;
pub mod snapshot;
pub mod store;

pub use error::StoreError;
pub use hlc::{HlcClock, HlcError, HlcTimestamp};
pub use migrations::{LATEST_SCHEMA_VERSION, Migration, MigrationRecord, STANDARD_MIGRATIONS};
pub use records::{
    BookmarkRecord, DownloadRecord, DownloadState, NoteMetaRecord, NoteScopeKind,
    ReadingItemRecord, ReadingStatus, SearchHit, ShieldMode, ShieldOverrideRecord,
    SitePermissionDecision, SitePermissionRecord, VisitedHistoryRecord,
};
pub use snapshot::{
    RestoredSession, RestoredSplitPair, SavedFolder, SavedGlobalPin, SavedPin, SavedProfile,
    SavedSplitPair, SavedTab, SavedWindow, SavedWorkspace, SessionSnapshot, SnapshotSummary,
};
pub use store::Store;
