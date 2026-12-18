//! Versioned, transactional SQLite schema migrations (`schema_migrations`)
//! implementing the sync-ready Phase 4 schema (`docs/sync.md` §3).

use crate::error::StoreError;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// Latest shipped schema version.
pub const LATEST_SCHEMA_VERSION: u32 = 3;

/// Single immutable SQL migration step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

impl Migration {
    /// Deterministic hex checksum (FNV-1a 64-bit) of the migration SQL for drift detection.
    #[must_use]
    pub fn checksum(&self) -> String {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in self.sql.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{hash:016x}")
    }
}

/// Recorded applied migration row from `schema_migrations`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationRecord {
    pub version: u32,
    pub name: String,
    pub applied_at_ms: i64,
    pub checksum: String,
}

/// Migration v1: Complete sync-ready Phase 4 schema with ULID primary keys,
/// `hlc_ts` HLC timestamps, `deleted_at` soft-delete tombstones, and FTS5 indexes.
const MIGRATION_V1_SQL: &str = r"
CREATE TABLE profiles (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind = 'human'),
    storage_key TEXT,
    is_default INTEGER NOT NULL CHECK(is_default IN (0, 1)),
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE workspaces (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    name TEXT NOT NULL,
    assigned_profile_id TEXT REFERENCES profiles(id),
    project_git_repo TEXT,
    project_t3_project TEXT,
    project_dev_machine TEXT,
    desktop_display TEXT,
    desktop_slot INTEGER,
    cleanup_policy_json TEXT,
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE windows (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    kind TEXT NOT NULL CHECK(kind IN ('normal', 'detached')),
    source_window_id TEXT,
    workspace_id TEXT REFERENCES workspaces(id),
    rail_folded INTEGER NOT NULL DEFAULT 0 CHECK(rail_folded IN (0, 1)),
    is_focused INTEGER NOT NULL DEFAULT 0 CHECK(is_focused IN (0, 1)),
    active_slot_kind TEXT NOT NULL DEFAULT 'none' CHECK(active_slot_kind IN ('none', 'single', 'split')),
    active_tab_id TEXT,
    active_split_pair_id TEXT,
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE folders (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('workspace', 'window')),
    scope_id TEXT NOT NULL CHECK(length(scope_id) = 26),
    parent_folder_id TEXT REFERENCES folders(id),
    title TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('pinned', 'stashed', 'dynamic')),
    collapsed INTEGER NOT NULL DEFAULT 0 CHECK(collapsed IN (0, 1)),
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE tabs (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    window_id TEXT NOT NULL REFERENCES windows(id),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    opener_tab_id TEXT,
    pin_id TEXT,
    global_pin_id TEXT,
    split_pair_id TEXT,
    folder_id TEXT REFERENCES folders(id),
    url TEXT NOT NULL,
    home_url TEXT,
    title TEXT NOT NULL,
    zoom REAL NOT NULL DEFAULT 1.0,
    scroll_y REAL NOT NULL DEFAULT 0.0,
    sort_key TEXT NOT NULL,
    mru_rank INTEGER NOT NULL DEFAULT 0,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE pins (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('workspace', 'window')),
    scope_id TEXT NOT NULL CHECK(length(scope_id) = 26),
    folder_id TEXT REFERENCES folders(id),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    title TEXT NOT NULL,
    home_url TEXT NOT NULL,
    current_url TEXT NOT NULL,
    tab_id TEXT REFERENCES tabs(id),
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE global_pins (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    title TEXT NOT NULL,
    home_url TEXT NOT NULL,
    current_url TEXT NOT NULL,
    tab_id TEXT REFERENCES tabs(id),
    sort_key TEXT NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE split_pairs (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    window_id TEXT NOT NULL REFERENCES windows(id),
    axis TEXT NOT NULL CHECK(axis IN ('horizontal', 'vertical')),
    ratio REAL NOT NULL CHECK(ratio >= 0.25 AND ratio <= 0.75),
    primary_tab_id TEXT NOT NULL REFERENCES tabs(id),
    secondary_tab_id TEXT NOT NULL REFERENCES tabs(id),
    last_focused TEXT NOT NULL CHECK(last_focused IN ('primary', 'secondary')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0, 1)),
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE bookmarks (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    url TEXT NOT NULL,
    canonical_url TEXT NOT NULL,
    title TEXT NOT NULL,
    path_tags TEXT NOT NULL DEFAULT '',
    sort_key TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE reading_list (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    url TEXT NOT NULL,
    canonical_url TEXT NOT NULL,
    title TEXT NOT NULL,
    site TEXT NOT NULL DEFAULT '',
    author TEXT,
    file_path TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('unread', 'reading', 'archived')),
    scroll_pct REAL NOT NULL DEFAULT 0.0,
    word_count INTEGER NOT NULL DEFAULT 0,
    tags_json TEXT NOT NULL DEFAULT '[]',
    saved_at_ms INTEGER NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE notes_meta (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('page', 'workspace')),
    canonical_url TEXT,
    pin_id TEXT,
    workspace_id TEXT REFERENCES workspaces(id),
    file_path TEXT NOT NULL,
    title TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE shield_overrides (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    host TEXT NOT NULL UNIQUE,
    mode TEXT NOT NULL CHECK(mode IN ('off', 'standard', 'strict')),
    allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE downloads (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    url TEXT NOT NULL,
    target_path TEXT NOT NULL,
    filename TEXT NOT NULL,
    mime_type TEXT,
    total_bytes INTEGER,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL CHECK(state IN ('in_progress', 'paused', 'completed', 'cancelled', 'failed')),
    started_at_ms INTEGER NOT NULL,
    completed_at_ms INTEGER,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE visited_history (
    id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 26),
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    workspace_id TEXT REFERENCES workspaces(id),
    url TEXT NOT NULL,
    host TEXT NOT NULL,
    title TEXT NOT NULL,
    excerpt TEXT NOT NULL DEFAULT '',
    visited_at_ms INTEGER NOT NULL,
    hlc_ts TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE org_batches (
    batch_id TEXT PRIMARY KEY NOT NULL CHECK(length(batch_id) = 26),
    actor TEXT NOT NULL,
    workspace_id TEXT,
    inverse_ops_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX idx_tabs_window_sort ON tabs(window_id, sort_key) WHERE deleted_at IS NULL;
CREATE INDEX idx_folders_scope_sort ON folders(scope_kind, scope_id, sort_key) WHERE deleted_at IS NULL;
CREATE INDEX idx_pins_scope_sort ON pins(scope_kind, scope_id, sort_key) WHERE deleted_at IS NULL;
CREATE INDEX idx_bookmarks_profile ON bookmarks(profile_id, sort_key) WHERE deleted_at IS NULL;
CREATE INDEX idx_reading_status ON reading_list(status, saved_at_ms) WHERE deleted_at IS NULL;
CREATE INDEX idx_notes_canonical ON notes_meta(canonical_url) WHERE deleted_at IS NULL;
CREATE INDEX idx_downloads_started ON downloads(started_at_ms DESC) WHERE deleted_at IS NULL;
CREATE INDEX idx_visited_time ON visited_history(visited_at_ms DESC) WHERE deleted_at IS NULL;

CREATE VIRTUAL TABLE visited_fts USING fts5(
    visit_id UNINDEXED,
    profile_id UNINDEXED,
    workspace_id UNINDEXED,
    url,
    host,
    title,
    excerpt,
    tokenize = 'unicode61'
);

CREATE VIRTUAL TABLE reading_fts USING fts5(
    item_id UNINDEXED,
    url,
    title,
    site,
    tags,
    body,
    tokenize = 'unicode61'
);

CREATE VIRTUAL TABLE notes_fts USING fts5(
    note_id UNINDEXED,
    scope_kind UNINDEXED,
    canonical_url,
    title,
    body,
    tokenize = 'unicode61'
);
";

/// Migration v2: add optional workspace icon slug, app preferences KV table
/// (persisting default Main workspace icon & shell UI preferences), and
/// persistent bookmark folders table (preserving user-created empty folders).
pub const MIGRATION_V2_SQL: &str = r#"
ALTER TABLE workspaces ADD COLUMN icon TEXT;

CREATE TABLE IF NOT EXISTS app_preferences (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bookmark_folders (
    path TEXT PRIMARY KEY NOT NULL,
    created_at_ms INTEGER NOT NULL
);
"#;

/// Migration v3: add per-profile site permission grants (`site_permissions`)
/// and per-profile per-host zoom levels (`site_zoom_levels`).
pub const MIGRATION_V3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS site_permissions (
    profile_id TEXT NOT NULL,
    origin TEXT NOT NULL,
    permission TEXT NOT NULL,
    decision TEXT NOT NULL CHECK(decision IN ('allow', 'deny')),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (profile_id, origin, permission)
);

CREATE INDEX IF NOT EXISTS idx_site_permissions_origin
    ON site_permissions(profile_id, origin);

CREATE TABLE IF NOT EXISTS site_zoom_levels (
    profile_id TEXT NOT NULL,
    host TEXT NOT NULL,
    zoom_level REAL NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (profile_id, host)
);
"#;

/// All standard ordered schema migrations.
pub const STANDARD_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_sync_ready_schema",
        sql: MIGRATION_V1_SQL,
    },
    Migration {
        version: 2,
        name: "workspace_icons_preferences_and_bookmark_folders",
        sql: MIGRATION_V2_SQL,
    },
    Migration {
        version: 3,
        name: "site_permissions_and_zoom_levels",
        sql: MIGRATION_V3_SQL,
    },
];

/// Ensure `schema_migrations` exists and apply all pending migrations inside
/// individual `IMMEDIATE` transactions.
pub fn run_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
    now_ms: i64,
) -> Result<Vec<MigrationRecord>, StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL,
            checksum TEXT NOT NULL
        );",
    )?;

    let mut applied: Vec<MigrationRecord> = list_applied_migrations(conn)?;

    for migration in migrations {
        let expected_checksum = migration.checksum();
        if let Some(existing) = applied.iter().find(|r| r.version == migration.version) {
            if existing.checksum != expected_checksum {
                return Err(StoreError::MigrationChecksumMismatch {
                    version: migration.version,
                    stored: existing.checksum.clone(),
                    expected: expected_checksum,
                });
            }
            continue;
        }

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Err(err) = tx.execute_batch(migration.sql) {
            // Explicit rollback keeps existing schema & data untouched on interruption/failure.
            let _ = tx.rollback();
            return Err(StoreError::MigrationFailed {
                version: migration.version,
                name: migration.name.to_owned(),
                reason: err.to_string(),
            });
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms, checksum) VALUES (?1, ?2, ?3, ?4)",
            params![migration.version, migration.name, now_ms, expected_checksum],
        )
        .map_err(|err| StoreError::MigrationFailed {
            version: migration.version,
            name: migration.name.to_owned(),
            reason: err.to_string(),
        })?;
        tx.commit()?;

        applied.push(MigrationRecord {
            version: migration.version,
            name: migration.name.to_owned(),
            applied_at_ms: now_ms,
            checksum: expected_checksum,
        });
    }

    Ok(applied)
}

/// List all applied migrations in ascending version order.
pub fn list_applied_migrations(conn: &Connection) -> Result<Vec<MigrationRecord>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT version, name, applied_at_ms, checksum FROM schema_migrations ORDER BY version ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(MigrationRecord {
            version: row.get(0)?,
            name: row.get(1)?,
            applied_at_ms: row.get(2)?,
            checksum: row.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}
