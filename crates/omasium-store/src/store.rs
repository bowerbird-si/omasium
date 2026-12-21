//! Primary SQLite persistence handle ([`Store`]) with WAL durability,
//! foreign-key enforcement, versioned migrations, sync-ready ULID + HLC +
//! tombstone tables, FTS5 search, and ordered session snapshot save/restore.

use crate::error::StoreError;
use crate::hlc::{HlcClock, HlcTimestamp};
use crate::migrations::{
    Migration, MigrationRecord, STANDARD_MIGRATIONS, list_applied_migrations, run_migrations,
};
use crate::records::{
    BookmarkRecord, DownloadRecord, DownloadState, NoteMetaRecord, NoteScopeKind,
    ReadingItemRecord, ReadingStatus, SearchHit, ShieldMode, ShieldOverrideRecord,
    SitePermissionDecision, SitePermissionRecord, VisitedHistoryRecord,
};
use crate::snapshot::{
    RestoredSession, RestoredSplitPair, SavedFolder, SavedGlobalPin, SavedPin, SavedProfile,
    SavedScope, SavedSplitPair, SavedTab, SavedWindow, SavedWorkspace, SessionSnapshot,
    SnapshotSummary,
};
use omasium_core::{
    BrowserConfig, BrowserState, CleanupPolicy, Clock, ColdFolderRestoreSpec, ColdPinSpec,
    ContentSlot, DesktopMapping, FolderId, FolderKind, OrgScope, PinId, ProfileId, ProfileKind,
    ProjectLink, RailEntry, SplitAxis, SplitOptions, SplitPair, SplitPairId, SplitPane, TabId,
    Ulid, WindowId, WindowKind, WorkspaceId,
};
use omasium_engine::Engine;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Exact rows shown in Page details. No subsequent visit or changed decision
/// may get swept up by confirmation of an older preview.
#[derive(Clone, Debug)]
pub struct SiteRecords {
    profile: String,
    origin: String,
    visits: Vec<(String, String)>,
    permissions: Vec<SitePermissionRecord>,
}
impl SiteRecords {
    pub fn origin(&self) -> &str {
        &self.origin
    }
    pub fn profile(&self) -> &str {
        &self.profile
    }
    pub fn visit_count(&self) -> usize {
        self.visits.len()
    }
    pub fn permissions(&self) -> &[SitePermissionRecord] {
        &self.permissions
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SiteCategory {
    History,
    Permissions,
}

impl Store {
    pub fn preview_site_records(
        &self,
        profile: ProfileId,
        origin: &str,
    ) -> Result<SiteRecords, StoreError> {
        let profile = profile.as_ulid().to_string();
        let permissions = self.list_site_permissions(&profile, Some(origin))?;
        let mut stmt = self.conn.prepare(
            "SELECT id, url FROM visited_history WHERE profile_id=?1 AND deleted_at IS NULL
             AND (url=?2 OR instr(url,?2||'/')=1 OR instr(url,?2||'?')=1)
             ORDER BY visited_at_ms DESC, id LIMIT 500",
        )?;
        let visits = stmt
            .query_map(params![profile, origin], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SiteRecords {
            profile,
            origin: origin.to_owned(),
            visits,
            permissions,
        })
    }

    pub fn clear_reviewed_site_records(
        &mut self,
        preview: &SiteRecords,
        category: SiteCategory,
        now_ms: u64,
    ) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0;
        match category {
            SiteCategory::History => {
                for (id, url) in &preview.visits {
                    let ts = self.hlc.tick(now_ms).to_canonical_string();
                    let changed=tx.execute("UPDATE visited_history SET title='',url='',host='',excerpt='',deleted_at=?4,hlc_ts=?4
                    WHERE id=?1 AND profile_id=?2 AND url=?3 AND deleted_at IS NULL",params![id,preview.profile,url,ts])?;
                    if changed != 0 {
                        tx.execute("DELETE FROM visited_fts WHERE visit_id=?1", [id])?;
                        removed += changed;
                    }
                }
            }
            SiteCategory::Permissions => {
                for permission in &preview.permissions {
                    removed+=tx.execute("DELETE FROM site_permissions
                    WHERE profile_id=?1 AND origin=?2 AND permission=?3 AND decision=?4 AND updated_at_ms=?5",
                    params![preview.profile,preview.origin,permission.permission,permission.decision.as_str(),permission.updated_at_ms])?;
                }
            }
        }
        tx.commit()?;
        Ok(removed)
    }
}

/// A GPUI window owns one ordinary window per workspace. Keep that grouping
/// alongside the rows, in the same commit, so workspace tabs stay together.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SessionGroup {
    profiles: BTreeSet<String>,
    workspaces: BTreeSet<String>,
    windows: BTreeSet<String>,
    folders: BTreeSet<String>,
    tabs: BTreeSet<String>,
    pins: BTreeSet<String>,
    global_pins: BTreeSet<String>,
    splits: BTreeSet<String>,
}

/// Sync-ready SQLite persistence store for Omasium.
pub struct Store {
    conn: Connection,
    hlc: HlcClock,
    is_in_memory: bool,
}

impl Store {
    /// Open (or create) a durable file-backed SQLite store in WAL mode with
    /// foreign keys enabled and apply all standard transactional migrations.
    pub fn open(path: impl AsRef<Path>, node_id: impl Into<String>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let hlc = HlcClock::new(node_id)?;
        let mut store = Self {
            conn,
            hlc,
            is_in_memory: false,
        };
        store.configure_pragmas()?;
        store.migrate_standard(current_wall_ms_i64())?;
        Ok(store)
    }

    /// Open an isolated in-memory SQLite store (for fast deterministic tests).
    pub fn open_in_memory(node_id: impl Into<String>) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        let hlc = HlcClock::new(node_id)?;
        let mut store = Self {
            conn,
            hlc,
            is_in_memory: true,
        };
        store.configure_pragmas()?;
        store.migrate_standard(current_wall_ms_i64())?;
        Ok(store)
    }

    fn configure_pragmas(&mut self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = FULL;",
        )?;
        if !self.is_in_memory {
            let mode: String = self
                .conn
                .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(StoreError::IntegrityFailed(format!(
                    "expected WAL journal mode, got '{mode}'"
                )));
            }
        }
        Ok(())
    }

    /// Run all standard migrations (`STANDARD_MIGRATIONS`).
    pub fn migrate_standard(&mut self, now_ms: i64) -> Result<Vec<MigrationRecord>, StoreError> {
        run_migrations(&mut self.conn, STANDARD_MIGRATIONS, now_ms)
    }

    /// Run a caller-supplied ordered list of migrations inside per-version `IMMEDIATE`
    /// transactions (used for forward upgrades and migration-failure recovery tests).
    pub fn apply_migrations(
        &mut self,
        migrations: &[Migration],
        now_ms: i64,
    ) -> Result<Vec<MigrationRecord>, StoreError> {
        run_migrations(&mut self.conn, migrations, now_ms)
    }

    /// Return all applied migration records in ascending version order.
    pub fn applied_migrations(&self) -> Result<Vec<MigrationRecord>, StoreError> {
        list_applied_migrations(&self.conn)
    }

    /// Query the active SQLite journal mode (e.g. `"wal"` for file-backed stores).
    pub fn journal_mode(&self) -> Result<String, StoreError> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// Verify whether SQLite foreign key enforcement is active.
    pub fn foreign_keys_enabled(&self) -> Result<bool, StoreError> {
        let enabled: i64 = self
            .conn
            .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))?;
        Ok(enabled == 1)
    }

    /// Run SQLite `PRAGMA integrity_check;` and fail if any corruption is reported.
    pub fn check_integrity(&self) -> Result<(), StoreError> {
        let result: String = self
            .conn
            .query_row("PRAGMA integrity_check;", [], |row| row.get(0))?;
        if result.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(StoreError::IntegrityFailed(result))
        }
    }

    /// Force a WAL checkpoint (TRUNCATE) for file-backed stores.
    pub fn checkpoint_wal(&self) -> Result<(), StoreError> {
        if !self.is_in_memory {
            let _: (i64, i64, i64) =
                self.conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?;
        }
        Ok(())
    }

    /// Advance and return a fresh monotonic [`HlcTimestamp`] for this store node.
    pub fn next_hlc(&mut self, now_wall_ms: u64) -> HlcTimestamp {
        self.hlc.tick(now_wall_ms)
    }

    /// Merge a remote [`HlcTimestamp`] into this store's HLC clock.
    pub fn observe_remote_hlc(&mut self, remote: &HlcTimestamp, now_wall_ms: u64) -> HlcTimestamp {
        self.hlc.receive(remote, now_wall_ms)
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Count soft-deleted tombstone rows (`deleted_at IS NOT NULL`) in a known syncable table.
    pub fn count_tombstones(&self, table: &str) -> Result<usize, StoreError> {
        if !is_known_syncable_table(table) {
            return Err(StoreError::InvalidData(format!(
                "unknown syncable table '{table}'"
            )));
        }
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE deleted_at IS NOT NULL");
        let count: i64 = self.conn.query_row(&sql, [], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    // -------------------------------------------------------------------------
    // Ordered Session Snapshot Save & Restore (Non-Private Only)
    // -------------------------------------------------------------------------

    /// Atomically persist an ordered snapshot of `state`'s ordinary browsing state.
    ///
    /// Strictly excludes:
    /// - Private windows, Private profiles, and Private tabs
    /// - Active tab loans and active automation grants
    /// - Ephemeral engine handles (`ViewId`, `DocumentId`)
    ///
    /// Removed entities are soft-deleted via HLC tombstones (`deleted_at`), never hard-deleted.
    pub fn save_session_snapshot(
        &mut self,
        state: &BrowserState,
    ) -> Result<SnapshotSummary, StoreError> {
        self.write_session_groups(&[state], true, None)
    }

    /// Atomically replace the complete application checkpoint. Never reconcile
    /// missing rows until every ordinary window has contributed its state.
    pub fn save_session_groups(
        &mut self,
        states: &[&BrowserState],
    ) -> Result<SnapshotSummary, StoreError> {
        self.write_session_groups(states, false, None)
    }

    /// Validate a staged, offline backup without applying newer schema migrations.
    /// A profile rollback must never reinstate a withdrawn agent approval.
    pub fn prepare_profile_restore(path: &Path, approval_key: &str) -> Result<(), StoreError> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.query_row("PRAGMA quick_check", [], |row| {
            if row.get::<_, String>(0)? == "ok" {
                Ok(())
            } else {
                Err(rusqlite::Error::InvalidQuery)
            }
        })?;
        conn.execute(
            "DELETE FROM app_preferences WHERE key = ?1",
            params![approval_key],
        )?;
        Ok(())
    }

    /// Inspect the last saved windows without running migrations or writing a checkpoint.
    pub fn read_latest_windows(path: &Path) -> Result<Vec<SessionSnapshot>, StoreError> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let store = Self {
            conn,
            hlc: HlcClock::new("recovery")?,
            is_in_memory: false,
        };
        store.load_session_groups()
    }

    /// Look up the recovery checkpoint without creating a database, performing
    /// migrations or taking ownership of the session.
    pub fn read_recovery(path: &Path) -> Result<Option<Vec<SessionSnapshot>>, StoreError> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let saved: Option<String> = conn
            .query_row(
                "SELECT value FROM app_preferences WHERE key='session.recovery.v1'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(saved.map(|raw| serde_json::from_str(&raw)).transpose()?)
    }

    /// The previous checkpoint must rotate in the very same transaction as the
    /// first durable session of the new process. A failed save keeps both intact.
    pub fn save_session_with_recovery(
        &mut self,
        states: &[&BrowserState],
        previous: &str,
    ) -> Result<SnapshotSummary, StoreError> {
        self.write_session_groups(states, false, Some(previous))
    }

    fn write_session_groups(
        &mut self,
        states: &[&BrowserState],
        reconcile_profiles: bool,
        recovery: Option<&str>,
    ) -> Result<SnapshotSummary, StoreError> {
        let wall_ms = states
            .iter()
            .map(|state| state.now_wall_ms())
            .max()
            .unwrap_or(0);
        let mut summary = SnapshotSummary::default();
        let mut hlc_clock = self.hlc.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(raw) = recovery {
            tx.execute(
                "INSERT OR REPLACE INTO app_preferences(key,value,updated_at_ms)
                 VALUES ('session.recovery.v1', ?1, ?2)",
                params![raw, i64::try_from(wall_ms).unwrap_or(i64::MAX)],
            )?;
        }
        let mut groups = Vec::new();
        let mut active = SessionGroup::default();
        for state in states {
            let group = Self::write_group(&tx, state, &mut hlc_clock, &mut summary)?;
            if !active.windows.is_disjoint(&group.windows) || !active.tabs.is_disjoint(&group.tabs)
            {
                return Err(StoreError::IntegrityFailed(
                    "duplicate window or tab in session".into(),
                ));
            }
            active.profiles.extend(group.profiles.iter().cloned());
            active.workspaces.extend(group.workspaces.iter().cloned());
            active.windows.extend(group.windows.iter().cloned());
            active.folders.extend(group.folders.iter().cloned());
            active.tabs.extend(group.tabs.iter().cloned());
            active.pins.extend(group.pins.iter().cloned());
            active.global_pins.extend(group.global_pins.iter().cloned());
            active.splits.extend(group.splits.iter().cloned());

            groups.push(group);
        }
        tx.execute("INSERT OR REPLACE INTO app_preferences(key,value,updated_at_ms) VALUES ('session.groups.v1',?1,?2)", params![serde_json::to_string(&groups)?,i64::try_from(wall_ms).unwrap_or(i64::MAX)])?;
        // 9. Soft-delete tombstones for any previously saved rows absent from this snapshot.
        tombstone_missing_rows(&tx, "split_pairs", &active.splits, &mut hlc_clock, wall_ms)?;
        tombstone_missing_rows(
            &tx,
            "global_pins",
            &active.global_pins,
            &mut hlc_clock,
            wall_ms,
        )?;
        tombstone_missing_rows(&tx, "pins", &active.pins, &mut hlc_clock, wall_ms)?;
        tombstone_missing_rows(&tx, "tabs", &active.tabs, &mut hlc_clock, wall_ms)?;
        tombstone_missing_rows(&tx, "folders", &active.folders, &mut hlc_clock, wall_ms)?;
        tombstone_missing_rows(&tx, "windows", &active.windows, &mut hlc_clock, wall_ms)?;
        tombstone_missing_rows(
            &tx,
            "workspaces",
            &active.workspaces,
            &mut hlc_clock,
            wall_ms,
        )?;
        if reconcile_profiles {
            tombstone_missing_rows(&tx, "profiles", &active.profiles, &mut hlc_clock, wall_ms)?;
        }
        tx.execute(
            "INSERT INTO app_preferences(key, value, updated_at_ms) VALUES ('session.revision', '1', ?1)
             ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1, updated_at_ms=excluded.updated_at_ms",
            [i64::try_from(wall_ms).unwrap_or(i64::MAX)],
        )?;

        tx.commit()?;
        self.hlc = hlc_clock;
        Ok(summary)
    }

    fn write_group(
        tx: &Transaction<'_>,
        state: &BrowserState,
        hlc_clock: &mut HlcClock,
        summary: &mut SnapshotSummary,
    ) -> Result<SessionGroup, StoreError> {
        let wall_ms = state.now_wall_ms();

        // Collect all non-private profiles, workspaces, windows, tabs, folders, pins, global_pins, splits.
        let human_profiles: Vec<_> = state
            .profiles()
            .into_iter()
            .filter(|p| p.kind == ProfileKind::Human)
            .collect();
        let workspaces = state.workspaces();
        let mut group = SessionGroup::default();

        let mut ordinary_windows = Vec::new();
        for win in state.windows() {
            if win.is_private() {
                summary.excluded_private_windows += 1;
                summary.excluded_private_tabs += win.tabs.len();
            } else {
                ordinary_windows.push(win);
            }
        }

        // Collect folders and pins in exact order across all non-private scopes.
        let mut scopes_seen = BTreeSet::<OrgScope>::new();
        let mut ordered_folders_d1 = Vec::<(omasium_core::Folder, String)>::new();
        let mut ordered_folders_d2 = Vec::<(omasium_core::Folder, String)>::new();
        let mut ordered_pins = Vec::<(omasium_core::Pin, String)>::new();

        for win in &ordinary_windows {
            let scope = match win.workspace_id {
                Some(ws_id) => OrgScope::Workspace(ws_id),
                None => OrgScope::Window(win.id),
            };
            if scopes_seen.insert(scope) {
                collect_scope_org_entries(
                    state,
                    win.id,
                    &mut ordered_folders_d1,
                    &mut ordered_folders_d2,
                    &mut ordered_pins,
                )?;
            }
        }

        // Also capture pins/folders belonging to workspaces that currently have no open window.
        let orphan_workspaces: Vec<WorkspaceId> = workspaces
            .iter()
            .map(|ws| ws.id)
            .filter(|ws_id| !scopes_seen.contains(&OrgScope::Workspace(*ws_id)))
            .collect();
        if !orphan_workspaces.is_empty() {
            let mut scratch = state.clone();
            for ws_id in orphan_workspaces {
                if let Ok(tmp_win) = scratch.create_window(Some(ws_id)) {
                    scopes_seen.insert(OrgScope::Workspace(ws_id));
                    collect_scope_org_entries(
                        &scratch,
                        tmp_win,
                        &mut ordered_folders_d1,
                        &mut ordered_folders_d2,
                        &mut ordered_pins,
                    )?;
                }
            }
        }

        // Collect ordinary tabs in exact per-window order and all referenced split pairs.
        let mut ordered_tabs = Vec::new();
        let mut split_pairs = BTreeMap::<SplitPairId, SplitPair>::new();
        let mut tab_folder_map = BTreeMap::<TabId, FolderId>::new();
        for (pin, _) in &ordered_pins {
            if let (Some(tid), Some(fid)) = (pin.tab_id, pin.folder_id) {
                tab_folder_map.insert(tid, fid);
            }
        }

        for win in &ordinary_windows {
            for (idx, &tab_id) in win.tabs.iter().enumerate() {
                let Some(tab) = state.tab(tab_id) else {
                    continue;
                };
                if tab.is_private {
                    summary.excluded_private_tabs += 1;
                    continue;
                }
                // Explicitly count and discard active loans and grants so they never reach disk.
                summary.excluded_loans_and_grants +=
                    tab.lifecycle.active_loans.len() + tab.lifecycle.active_grants.len();

                let mru_rank = win
                    .mru_tabs
                    .iter()
                    .position(|&id| id == tab_id)
                    .unwrap_or(idx);
                let home_url = tab
                    .pin_id
                    .and_then(|pid| state.pin(pid))
                    .map(|p| p.home_url.clone())
                    .or_else(|| {
                        tab.global_pin_id
                            .and_then(|gpid| state.global_pins().iter().find(|g| g.id == gpid))
                            .map(|g| g.home_url.clone())
                    });
                let folder_id = tab
                    .folder_id
                    .or_else(|| tab_folder_map.get(&tab_id).copied());
                ordered_tabs.push((tab, sort_key_for_index(idx), mru_rank, home_url, folder_id));

                if let Some(pair_id) = tab.split_pair_id
                    && let Some(pair) = state.split_pair(pair_id)
                {
                    split_pairs.entry(pair_id).or_insert(*pair);
                }
            }
        }

        let live_tab_ids: BTreeSet<String> = ordered_tabs
            .iter()
            .map(|(t, ..)| t.id.as_ulid().to_string())
            .collect();

        // 1. Profiles
        for (idx, prof) in human_profiles.iter().enumerate() {
            let id_str = prof.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            tx.execute(
                "INSERT INTO profiles (id, name, kind, storage_key, is_default, sort_key, hlc_ts, deleted_at)
                 VALUES (?1, ?2, 'human', ?3, ?4, ?5, ?6, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    storage_key = excluded.storage_key,
                    is_default = excluded.is_default,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    prof.name,
                    prof.storage_key,
                    i64::from(prof.is_default),
                    sort_key_for_index(idx),
                    hlc
                ],
            )?;
            group.profiles.insert(id_str);
            summary.profiles_saved += 1;
        }

        // 2. Workspaces
        for (idx, ws) in workspaces.iter().enumerate() {
            let id_str = ws.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            let cleanup_json = ws
                .cleanup_override
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                "INSERT INTO workspaces (
                    id, name, icon, assigned_profile_id,
                    project_git_repo, project_t3_project, project_dev_machine,
                    desktop_display, desktop_slot, cleanup_policy_json,
                    sort_key, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    icon = excluded.icon,
                    assigned_profile_id = excluded.assigned_profile_id,
                    project_git_repo = excluded.project_git_repo,
                    project_t3_project = excluded.project_t3_project,
                    project_dev_machine = excluded.project_dev_machine,
                    desktop_display = excluded.desktop_display,
                    desktop_slot = excluded.desktop_slot,
                    cleanup_policy_json = excluded.cleanup_policy_json,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    ws.name,
                    ws.icon,
                    ws.assigned_profile_id.map(|p| p.as_ulid().to_string()),
                    ws.project_link.as_ref().and_then(|l| l.git_repo.clone()),
                    ws.project_link.as_ref().and_then(|l| l.t3_project.clone()),
                    ws.project_link.as_ref().and_then(|l| l.dev_machine.clone()),
                    ws.desktop_mapping.as_ref().and_then(|d| d.display.clone()),
                    ws.desktop_mapping
                        .as_ref()
                        .and_then(|d| d.slot.map(i64::from)),
                    cleanup_json,
                    sort_key_for_index(idx),
                    hlc
                ],
            )?;
            group.workspaces.insert(id_str);
            summary.workspaces_saved += 1;
        }

        // 3. Ordinary & Detached Windows (never Private)
        for (idx, win) in ordinary_windows.iter().enumerate() {
            let id_str = win.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            let (kind_str, source_win) = match win.kind {
                WindowKind::Normal => ("normal", None),
                WindowKind::Detached { source_window } => {
                    ("detached", source_window.map(|s| s.as_ulid().to_string()))
                }
                WindowKind::Private => unreachable!("private windows filtered above"),
            };
            let (slot_kind, active_tab, active_pair) = match win.slot {
                None => ("none", None, None),
                Some(ContentSlot::Single(tid)) => ("single", Some(tid.as_ulid().to_string()), None),
                Some(ContentSlot::Split { pair_id, .. }) => (
                    "split",
                    Some(win.slot.unwrap().focused_tab().as_ulid().to_string()),
                    Some(pair_id.as_ulid().to_string()),
                ),
            };
            let is_focused = state.focused_window_id() == Some(win.id);
            tx.execute(
                "INSERT INTO windows (
                    id, kind, source_window_id, workspace_id, rail_folded, is_focused,
                    active_slot_kind, active_tab_id, active_split_pair_id,
                    sort_key, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    kind = excluded.kind,
                    source_window_id = excluded.source_window_id,
                    workspace_id = excluded.workspace_id,
                    rail_folded = excluded.rail_folded,
                    is_focused = excluded.is_focused,
                    active_slot_kind = excluded.active_slot_kind,
                    active_tab_id = excluded.active_tab_id,
                    active_split_pair_id = excluded.active_split_pair_id,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    kind_str,
                    source_win,
                    win.workspace_id.map(|w| w.as_ulid().to_string()),
                    i64::from(win.rail_folded),
                    i64::from(is_focused),
                    slot_kind,
                    active_tab,
                    active_pair,
                    sort_key_for_index(idx),
                    hlc
                ],
            )?;
            group.windows.insert(id_str);
            summary.windows_saved += 1;
        }

        // 4. Folders (depth 1 first, then depth 2 so parent FK always resolves)
        for (folder, sort_key) in ordered_folders_d1.iter().chain(ordered_folders_d2.iter()) {
            let id_str = folder.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            let (scope_kind, scope_id) = encode_org_scope(folder.scope);
            tx.execute(
                "INSERT INTO folders (
                    id, scope_kind, scope_id, parent_folder_id, title, kind, collapsed,
                    sort_key, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    scope_kind = excluded.scope_kind,
                    scope_id = excluded.scope_id,
                    parent_folder_id = excluded.parent_folder_id,
                    title = excluded.title,
                    kind = excluded.kind,
                    collapsed = excluded.collapsed,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    scope_kind,
                    scope_id,
                    folder.parent_folder_id.map(|p| p.as_ulid().to_string()),
                    folder.title,
                    encode_folder_kind(folder.kind),
                    i64::from(folder.collapsed),
                    sort_key,
                    hlc
                ],
            )?;
            group.folders.insert(id_str);
            summary.folders_saved += 1;
        }

        // 5. Ordinary Tabs (strictly excluding private tabs, loans, and grants)
        for (tab, sort_key, mru_rank, home_url, folder_id) in &ordered_tabs {
            let id_str = tab.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            tx.execute(
                "INSERT INTO tabs (
                    id, window_id, profile_id, opener_tab_id, pin_id, global_pin_id,
                    split_pair_id, folder_id, url, home_url, title, zoom, scroll_y,
                    sort_key, mru_rank, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    window_id = excluded.window_id,
                    profile_id = excluded.profile_id,
                    opener_tab_id = excluded.opener_tab_id,
                    pin_id = excluded.pin_id,
                    global_pin_id = excluded.global_pin_id,
                    split_pair_id = excluded.split_pair_id,
                    folder_id = excluded.folder_id,
                    url = excluded.url,
                    home_url = excluded.home_url,
                    title = excluded.title,
                    zoom = excluded.zoom,
                    scroll_y = excluded.scroll_y,
                    sort_key = excluded.sort_key,
                    mru_rank = excluded.mru_rank,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    tab.window_id.as_ulid().to_string(),
                    tab.profile_id.as_ulid().to_string(),
                    tab.opener_tab_id.map(|o| o.as_ulid().to_string()),
                    tab.pin_id.map(|p| p.as_ulid().to_string()),
                    tab.global_pin_id.map(|g| g.as_ulid().to_string()),
                    tab.split_pair_id.map(|s| s.as_ulid().to_string()),
                    folder_id.map(|f| f.as_ulid().to_string()),
                    tab.current_url,
                    home_url,
                    tab.title,
                    f64::from(tab.lifecycle.zoom),
                    f64::from(tab.lifecycle.scroll_y),
                    sort_key,
                    i64::try_from(*mru_rank).unwrap_or(0),
                    hlc
                ],
            )?;
            group.tabs.insert(id_str);
            summary.tabs_saved += 1;
        }

        // 6. Pins (top-level & folder pins)
        for (pin, sort_key) in &ordered_pins {
            let id_str = pin.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            let (scope_kind, scope_id) = encode_org_scope(pin.scope);
            let linked_tab = pin
                .tab_id
                .map(|t| t.as_ulid().to_string())
                .filter(|t| live_tab_ids.contains(t));
            tx.execute(
                "INSERT INTO pins (
                    id, scope_kind, scope_id, folder_id, profile_id, title,
                    home_url, current_url, tab_id, sort_key, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    scope_kind = excluded.scope_kind,
                    scope_id = excluded.scope_id,
                    folder_id = excluded.folder_id,
                    profile_id = excluded.profile_id,
                    title = excluded.title,
                    home_url = excluded.home_url,
                    current_url = excluded.current_url,
                    tab_id = excluded.tab_id,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    scope_kind,
                    scope_id,
                    pin.folder_id.map(|f| f.as_ulid().to_string()),
                    pin.profile_id.as_ulid().to_string(),
                    pin.title,
                    pin.home_url,
                    pin.current_url,
                    linked_tab,
                    sort_key,
                    hlc
                ],
            )?;
            group.pins.insert(id_str);
            summary.pins_saved += 1;
        }

        // 7. Global Pins
        for (idx, gpin) in state.global_pins().iter().enumerate() {
            let id_str = gpin.id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            let linked_tab = gpin
                .tab_id
                .map(|t| t.as_ulid().to_string())
                .filter(|t| live_tab_ids.contains(t));
            tx.execute(
                "INSERT INTO global_pins (
                    id, profile_id, title, home_url, current_url, tab_id, sort_key, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    profile_id = excluded.profile_id,
                    title = excluded.title,
                    home_url = excluded.home_url,
                    current_url = excluded.current_url,
                    tab_id = excluded.tab_id,
                    sort_key = excluded.sort_key,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    gpin.profile_id.as_ulid().to_string(),
                    gpin.title,
                    gpin.home_url,
                    gpin.current_url,
                    linked_tab,
                    sort_key_for_index(idx),
                    hlc
                ],
            )?;
            group.global_pins.insert(id_str);
            summary.global_pins_saved += 1;
        }

        // 8. Split Pairs
        for pair in split_pairs.values() {
            let id_str = pair.pair_id.as_ulid().to_string();
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            tx.execute(
                "INSERT INTO split_pairs (
                    id, window_id, axis, ratio, primary_tab_id, secondary_tab_id,
                    last_focused, pinned, hlc_ts, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    window_id = excluded.window_id,
                    axis = excluded.axis,
                    ratio = excluded.ratio,
                    primary_tab_id = excluded.primary_tab_id,
                    secondary_tab_id = excluded.secondary_tab_id,
                    last_focused = excluded.last_focused,
                    pinned = excluded.pinned,
                    hlc_ts = excluded.hlc_ts,
                    deleted_at = NULL",
                params![
                    id_str,
                    pair.window_id.as_ulid().to_string(),
                    encode_split_axis(pair.axis),
                    f64::from(pair.ratio),
                    pair.primary.as_ulid().to_string(),
                    pair.secondary.as_ulid().to_string(),
                    encode_split_pane(pair.last_focused),
                    i64::from(pair.pinned),
                    hlc
                ],
            )?;
            group.splits.insert(id_str);
            summary.split_pairs_saved += 1;
        }

        Ok(group)
    }

    /// Older releases stored a single set of workspaces without a manifest.
    pub fn load_session_groups(&self) -> Result<Vec<SessionSnapshot>, StoreError> {
        let snapshot = self.load_session_snapshot()?;
        if snapshot.windows.is_empty() {
            return Ok(Vec::new());
        }
        let Some(raw) = self.get_preference("session.groups.v1")? else {
            return Ok(vec![snapshot]);
        };
        let groups: Vec<SessionGroup> = serde_json::from_str(&raw)?;
        let mut result = Vec::new();
        let mut windows = BTreeSet::new();
        let mut tabs = BTreeSet::new();
        for group in groups {
            let mut s = snapshot.clone();
            s.profiles.retain(|row| {
                !row.is_default || group.profiles.contains(&row.id.as_ulid().to_string())
            });
            s.workspaces
                .retain(|row| group.workspaces.contains(&row.id.as_ulid().to_string()));
            s.windows
                .retain(|row| group.windows.contains(&row.id.as_ulid().to_string()));
            s.folders
                .retain(|row| group.folders.contains(&row.id.as_ulid().to_string()));
            s.tabs
                .retain(|row| group.tabs.contains(&row.id.as_ulid().to_string()));
            s.pins
                .retain(|row| group.pins.contains(&row.id.as_ulid().to_string()));
            s.global_pins
                .retain(|row| group.global_pins.contains(&row.id.as_ulid().to_string()));
            s.split_pairs
                .retain(|row| group.splits.contains(&row.id.as_ulid().to_string()));

            if !s.windows.iter().all(|w| windows.insert(w.id))
                || !s
                    .tabs
                    .iter()
                    .all(|t| tabs.insert(t.id) && s.windows.iter().any(|w| w.id == t.window_id))
            {
                return Err(StoreError::IntegrityFailed(
                    "ambiguous session groups".into(),
                ));
            }
            if !s.windows.is_empty() {
                result.push(s);
            }
        }
        if windows.len() != snapshot.windows.len() || tabs.len() != snapshot.tabs.len() {
            return Err(StoreError::IntegrityFailed(
                "incomplete session groups".into(),
            ));
        }
        Ok(result)
    }

    /// Profiles belong to the browser. Closing the window that created a
    /// profile must not invalidate an app or another window using it.
    pub fn load_profiles(&self) -> Result<Vec<SavedProfile>, StoreError> {
        let mut profiles = Vec::new();
        // Profiles
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, name, storage_key, is_default, sort_key, hlc_ts
                 FROM profiles WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?;
            for r in rows {
                let (id, name, storage_key, is_def, sort_key, hlc) = r?;
                profiles.push(SavedProfile {
                    id: ProfileId::from_ulid(Ulid::from_str_checked(&id)?),
                    name,
                    storage_key,
                    is_default: is_def != 0,
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        Ok(profiles)
    }

    /// Load the latest ordered non-tombstoned [`SessionSnapshot`] from SQLite.
    pub fn load_session_snapshot(&self) -> Result<SessionSnapshot, StoreError> {
        let mut snap = SessionSnapshot {
            profiles: self.load_profiles()?,
            ..SessionSnapshot::default()
        };

        // Workspaces
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, name, icon, assigned_profile_id,
                        project_git_repo, project_t3_project, project_dev_machine,
                        desktop_display, desktop_slot, cleanup_policy_json,
                        sort_key, hlc_ts
                 FROM workspaces WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                ))
            })?;
            for r in rows {
                let (id, name, icon, prof_id, repo, t3, dev, disp, slot, cleanup, sort_key, hlc) =
                    r?;
                let project_link = if repo.is_some() || t3.is_some() || dev.is_some() {
                    Some(ProjectLink {
                        git_repo: repo,
                        t3_project: t3,
                        dev_machine: dev,
                    })
                } else {
                    None
                };
                let desktop_mapping = if disp.is_some() || slot.is_some() {
                    Some(DesktopMapping {
                        display: disp,
                        slot: slot.and_then(|v| u32::try_from(v).ok()),
                    })
                } else {
                    None
                };
                let cleanup_override: Option<CleanupPolicy> =
                    cleanup.as_deref().map(serde_json::from_str).transpose()?;
                snap.workspaces.push(SavedWorkspace {
                    id: WorkspaceId::from_ulid(Ulid::from_str_checked(&id)?),
                    name,
                    icon,
                    assigned_profile_id: prof_id
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(ProfileId::from_ulid),
                    project_link,
                    desktop_mapping,
                    cleanup_override,
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Windows
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, source_window_id, workspace_id, rail_folded, is_focused,
                        active_slot_kind, active_tab_id, active_split_pair_id, sort_key, hlc_ts
                 FROM windows WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                ))
            })?;
            for r in rows {
                let (id, kind, src, ws, folded, focused, slot_kind, atab, apair, sort_key, hlc) =
                    r?;
                snap.windows.push(SavedWindow {
                    id: WindowId::from_ulid(Ulid::from_str_checked(&id)?),
                    is_detached: kind == "detached",
                    source_window_id: src
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(WindowId::from_ulid),
                    workspace_id: ws
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(WorkspaceId::from_ulid),
                    rail_folded: folded != 0,
                    is_focused: focused != 0,
                    active_slot_kind: slot_kind,
                    active_tab_id: atab
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(TabId::from_ulid),
                    active_split_pair_id: apair
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(SplitPairId::from_ulid),
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Tabs
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, window_id, profile_id, opener_tab_id, pin_id, global_pin_id,
                        split_pair_id, folder_id, url, home_url, title, zoom, scroll_y,
                        sort_key, mru_rank, hlc_ts
                 FROM tabs WHERE deleted_at IS NULL ORDER BY window_id ASC, sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, f64>(11)?,
                    row.get::<_, f64>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, i64>(14)?,
                    row.get::<_, String>(15)?,
                ))
            })?;
            for r in rows {
                let (
                    id,
                    wid,
                    pid,
                    opener,
                    pin_id,
                    gpin_id,
                    spid,
                    fid,
                    url,
                    home_url,
                    title,
                    zoom,
                    scroll_y,
                    sort_key,
                    mru_rank,
                    hlc,
                ) = r?;
                snap.tabs.push(SavedTab {
                    id: TabId::from_ulid(Ulid::from_str_checked(&id)?),
                    window_id: WindowId::from_ulid(Ulid::from_str_checked(&wid)?),
                    profile_id: ProfileId::from_ulid(Ulid::from_str_checked(&pid)?),
                    opener_tab_id: opener
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(TabId::from_ulid),
                    pin_id: pin_id
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(PinId::from_ulid),
                    global_pin_id: gpin_id
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(PinId::from_ulid),
                    split_pair_id: spid
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(SplitPairId::from_ulid),
                    folder_id: fid
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(FolderId::from_ulid),
                    url,
                    home_url,
                    title,
                    zoom: zoom as f32,
                    scroll_y: scroll_y as f32,
                    sort_key,
                    mru_rank: usize::try_from(mru_rank).unwrap_or(0),
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Folders (depth 1 before depth 2, ordered by sort_key)
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, scope_kind, scope_id, parent_folder_id, title, kind, collapsed,
                        sort_key, hlc_ts
                 FROM folders WHERE deleted_at IS NULL
                 ORDER BY CASE WHEN parent_folder_id IS NULL THEN 0 ELSE 1 END, sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            })?;
            for r in rows {
                let (id, skind, sid, parent, title, kind, collapsed, sort_key, hlc) = r?;
                snap.folders.push(SavedFolder {
                    id: FolderId::from_ulid(Ulid::from_str_checked(&id)?),
                    scope: decode_saved_scope(&skind, &sid)?,
                    parent_folder_id: parent
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(FolderId::from_ulid),
                    title,
                    kind: decode_folder_kind(&kind)?,
                    collapsed: collapsed != 0,
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Pins
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, scope_kind, scope_id, folder_id, profile_id, title,
                        home_url, current_url, tab_id, sort_key, hlc_ts
                 FROM pins WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                ))
            })?;
            for r in rows {
                let (id, skind, sid, fid, pid, title, home, current, tid, sort_key, hlc) = r?;
                snap.pins.push(SavedPin {
                    id: PinId::from_ulid(Ulid::from_str_checked(&id)?),
                    scope: decode_saved_scope(&skind, &sid)?,
                    folder_id: fid
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(FolderId::from_ulid),
                    profile_id: ProfileId::from_ulid(Ulid::from_str_checked(&pid)?),
                    title,
                    home_url: home,
                    current_url: current,
                    tab_id: tid
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(TabId::from_ulid),
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Global Pins
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, profile_id, title, home_url, current_url, tab_id, sort_key, hlc_ts
                 FROM global_pins WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })?;
            for r in rows {
                let (id, pid, title, home, current, tid, sort_key, hlc) = r?;
                snap.global_pins.push(SavedGlobalPin {
                    id: PinId::from_ulid(Ulid::from_str_checked(&id)?),
                    profile_id: ProfileId::from_ulid(Ulid::from_str_checked(&pid)?),
                    title,
                    home_url: home,
                    current_url: current,
                    tab_id: tid
                        .as_deref()
                        .map(Ulid::from_str_checked)
                        .transpose()?
                        .map(TabId::from_ulid),
                    sort_key,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        // Split Pairs
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, window_id, axis, ratio, primary_tab_id, secondary_tab_id,
                        last_focused, pinned, hlc_ts
                 FROM split_pairs WHERE deleted_at IS NULL ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                ))
            })?;
            for r in rows {
                let (id, wid, axis, ratio, ptab, stab, focused, pinned, hlc) = r?;
                snap.split_pairs.push(SavedSplitPair {
                    id: SplitPairId::from_ulid(Ulid::from_str_checked(&id)?),
                    window_id: WindowId::from_ulid(Ulid::from_str_checked(&wid)?),
                    axis: decode_split_axis(&axis)?,
                    ratio: ratio as f32,
                    primary_tab_id: TabId::from_ulid(Ulid::from_str_checked(&ptab)?),
                    secondary_tab_id: TabId::from_ulid(Ulid::from_str_checked(&stab)?),
                    last_focused: decode_split_pane(&focused)?,
                    pinned: pinned != 0,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                });
            }
        }

        Ok(snap)
    }

    /// Reconstruct a fresh [`BrowserState`] from the persisted ordered session
    /// snapshot.
    ///
    /// - When `engine` is `None`, all tabs, pins, and folders restore as zero-RAM
    ///   `T5: Cold` metadata (zero live views) with split pairs returned in
    ///   [`RestoredSession::split_pairs`].
    /// - When `engine` is `Some(eng)`, split pairs are materialized via
    ///   `split_tabs` and active/focused slots are restored cleanly.
    pub fn restore_browser_state<'e>(
        &self,
        clock: Arc<dyn Clock>,
        config: BrowserConfig,
        engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<RestoredSession, StoreError> {
        Self::restore_snapshot(&self.load_session_snapshot()?, clock, config, engine)
    }

    pub fn restore_snapshot<'e>(
        snap: &SessionSnapshot,
        clock: Arc<dyn Clock>,
        config: BrowserConfig,
        engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<RestoredSession, StoreError> {
        let main = snap.profiles.iter().find(|p| p.is_default).map(|p| p.id);
        let mut state = BrowserState::with_main_profile(clock, config, main);

        let mut profile_id_map = BTreeMap::new();
        let mut workspace_id_map = BTreeMap::new();
        let mut window_id_map = BTreeMap::new();
        let mut tab_id_map = BTreeMap::new();
        let mut folder_id_map = BTreeMap::new();
        let mut pin_id_map = BTreeMap::new();

        // 1. Profiles (map Main -> default_profile_id; create named profiles in order).
        for prof in &snap.profiles {
            if prof.is_default {
                profile_id_map.insert(prof.id, state.default_profile_id());
            } else {
                let new_id =
                    state.restore_profile(&prof.name, prof.id, prof.storage_key.as_deref())?;
                profile_id_map.insert(prof.id, new_id);
            }
        }

        // 2. Workspaces in exact saved order.
        for ws in &snap.workspaces {
            let mapped_prof = ws
                .assigned_profile_id
                .and_then(|old| profile_id_map.get(&old).copied());
            let new_ws = state.create_workspace_with_id(
                ws.name.clone(),
                mapped_prof,
                ws.project_link.clone(),
                ws.desktop_mapping.clone(),
                Some(ws.id),
            )?;
            if let Some(icon) = ws.icon.clone() {
                let _ = state.set_workspace_icon(new_ws, Some(icon));
            }
            if let Some(cleanup) = ws.cleanup_override.clone() {
                state.set_workspace_cleanup_override(new_ws, Some(cleanup))?;
            }
            workspace_id_map.insert(ws.id, new_ws);
        }

        // 3. Ordinary/Detached Windows in exact saved order.
        for win in &snap.windows {
            let mapped_ws = win
                .workspace_id
                .and_then(|old| workspace_id_map.get(&old).copied());
            let new_win = state.create_window_with_id(mapped_ws, Some(win.id))?;
            state.set_window_rail_folded(new_win, win.rail_folded)?;
            window_id_map.insert(win.id, new_win);
        }

        // 4. Tabs in exact per-window sort_key order as T5 Cold metadata (zero views).
        for win in &snap.windows {
            let Some(&new_win) = window_id_map.get(&win.id) else {
                continue;
            };
            let mut win_tabs: Vec<&SavedTab> =
                snap.tabs.iter().filter(|t| t.window_id == win.id).collect();
            win_tabs.sort_by(|a, b| a.sort_key.cmp(&b.sort_key).then_with(|| a.id.cmp(&b.id)));
            for saved_tab in win_tabs {
                let mapped_prof = profile_id_map
                    .get(&saved_tab.profile_id)
                    .copied()
                    .unwrap_or_else(|| state.default_profile_id());
                let new_tab = state.restore_cold_tab_with_id(
                    new_win,
                    saved_tab.url.clone(),
                    saved_tab.title.clone(),
                    Some(mapped_prof),
                    Some(saved_tab.id),
                )?;
                tab_id_map.insert(saved_tab.id, new_tab);
            }
        }

        // 5. Folders (depth 1 then depth 2). Use `restore_cold_folder` for purely-cold
        //    root folders so drifted cold pins retain their exact `current_url`.
        let mut restored_pin_ids = BTreeSet::new();
        let depth1_folders: Vec<&SavedFolder> = snap
            .folders
            .iter()
            .filter(|f| f.parent_folder_id.is_none())
            .collect();
        for root in depth1_folders {
            let Some(mapped_scope) = map_saved_scope(root.scope, &workspace_id_map, &window_id_map)
            else {
                continue;
            };
            let child_folders: Vec<&SavedFolder> = snap
                .folders
                .iter()
                .filter(|f| f.parent_folder_id == Some(root.id))
                .collect();
            let subtree_has_linked_tab = snap.pins.iter().any(|p| {
                p.tab_id.is_some()
                    && (p.folder_id == Some(root.id)
                        || child_folders.iter().any(|c| p.folder_id == Some(c.id)))
            });

            if !subtree_has_linked_tab {
                let root_pins: Vec<&SavedPin> = snap
                    .pins
                    .iter()
                    .filter(|p| p.folder_id == Some(root.id))
                    .collect();
                let mut child_specs = Vec::new();
                let mut child_pin_lists = Vec::new();
                for child in &child_folders {
                    let cpins: Vec<&SavedPin> = snap
                        .pins
                        .iter()
                        .filter(|p| p.folder_id == Some(child.id))
                        .collect();
                    let spec_pins = cpins
                        .iter()
                        .map(|p| ColdPinSpec {
                            title: p.title.clone(),
                            home_url: p.home_url.clone(),
                            current_url: Some(p.current_url.clone()),
                            profile_id: profile_id_map
                                .get(&p.profile_id)
                                .copied()
                                .unwrap_or_else(|| state.default_profile_id()),
                        })
                        .collect();
                    child_specs.push(ColdFolderRestoreSpec {
                        title: child.title.clone(),
                        kind: child.kind,
                        collapsed: child.collapsed,
                        pins: spec_pins,
                        child_folders: Vec::new(),
                    });
                    child_pin_lists.push(cpins);
                }

                let spec = ColdFolderRestoreSpec {
                    title: root.title.clone(),
                    kind: root.kind,
                    collapsed: root.collapsed,
                    pins: root_pins
                        .iter()
                        .map(|p| ColdPinSpec {
                            title: p.title.clone(),
                            home_url: p.home_url.clone(),
                            current_url: Some(p.current_url.clone()),
                            profile_id: profile_id_map
                                .get(&p.profile_id)
                                .copied()
                                .unwrap_or_else(|| state.default_profile_id()),
                        })
                        .collect(),
                    child_folders: child_specs,
                };
                let res = state.restore_cold_folder(mapped_scope, &spec)?;
                // Map restored folder & pin IDs in deterministic preorder.
                let mut f_iter = res.all_folder_ids.into_iter();
                if let Some(new_root_id) = f_iter.next() {
                    folder_id_map.insert(root.id, new_root_id);
                }
                for child in &child_folders {
                    if let Some(new_cid) = f_iter.next() {
                        folder_id_map.insert(child.id, new_cid);
                    }
                }
                let mut p_iter = res.created_pin_ids.into_iter();
                for rp in &root_pins {
                    if let Some(new_pid) = p_iter.next() {
                        pin_id_map.insert(rp.id, new_pid);
                        restored_pin_ids.insert(rp.id);
                    }
                }
                for cpins in child_pin_lists {
                    for cp in cpins {
                        if let Some(new_pid) = p_iter.next() {
                            pin_id_map.insert(cp.id, new_pid);
                            restored_pin_ids.insert(cp.id);
                        }
                    }
                }
            } else {
                let new_root = state.create_folder(
                    mapped_scope,
                    None,
                    root.title.clone(),
                    root.kind,
                    root.collapsed,
                )?;
                folder_id_map.insert(root.id, new_root);
                for child in child_folders {
                    let new_child = state.create_folder(
                        mapped_scope,
                        Some(new_root),
                        child.title.clone(),
                        child.kind,
                        child.collapsed,
                    )?;
                    folder_id_map.insert(child.id, new_child);
                }
            }
        }

        // 6. Remaining Pins (top-level pins and pins inside mixed folders).
        for pin in &snap.pins {
            if restored_pin_ids.contains(&pin.id) {
                continue;
            }
            let Some(mapped_scope) = map_saved_scope(pin.scope, &workspace_id_map, &window_id_map)
            else {
                continue;
            };
            let mapped_folder = pin
                .folder_id
                .and_then(|fid| folder_id_map.get(&fid).copied());
            let mapped_prof = profile_id_map
                .get(&pin.profile_id)
                .copied()
                .unwrap_or_else(|| state.default_profile_id());

            let new_pid = if let Some(old_tid) = pin.tab_id
                && let Some(&new_tid) = tab_id_map.get(&old_tid)
            {
                let pid = state.pin_tab(new_tid, mapped_folder)?;
                state.set_pin_home(pid, pin.home_url.clone())?;
                pid
            } else {
                state.add_pin(
                    mapped_scope,
                    mapped_folder,
                    pin.title.clone(),
                    pin.home_url.clone(),
                    mapped_prof,
                )?
            };
            pin_id_map.insert(pin.id, new_pid);
            restored_pin_ids.insert(pin.id);
        }

        // 6b. Restore tab-group folder membership for non-pinned tabs.
        for saved_tab in &snap.tabs {
            if saved_tab.pin_id.is_none()
                && let Some(old_fid) = saved_tab.folder_id
                && let Some(&new_tid) = tab_id_map.get(&saved_tab.id)
                && let Some(&new_fid) = folder_id_map.get(&old_fid)
            {
                let _ = state.move_tab_to_folder(new_tid, Some(new_fid));
            }
        }

        // 7. Global Pins in exact saved order.
        for gpin in &snap.global_pins {
            let mapped_prof = profile_id_map
                .get(&gpin.profile_id)
                .copied()
                .unwrap_or_else(|| state.default_profile_id());
            let new_gpin = state.add_global_pin(
                gpin.title.clone(),
                gpin.home_url.clone(),
                Some(mapped_prof),
            )?;
            pin_id_map.insert(gpin.id, new_gpin);
        }

        // 8. Split Pairs (materialize when an Engine is provided, else record specs cleanly).
        let mut restored_splits = Vec::new();
        for sp in &snap.split_pairs {
            let (Some(&new_win), Some(&new_primary), Some(&new_secondary)) = (
                window_id_map.get(&sp.window_id),
                tab_id_map.get(&sp.primary_tab_id),
                tab_id_map.get(&sp.secondary_tab_id),
            ) else {
                continue;
            };
            let restored_pair_id = if engine.is_some() {
                let Ok(new_pair_id) = state.restore_split_pair(
                    new_win,
                    new_primary,
                    new_secondary,
                    SplitOptions {
                        axis: sp.axis,
                        ratio: sp.ratio,
                        focused: sp.last_focused,
                    },
                ) else {
                    continue;
                };
                state.set_split_pinned(new_pair_id, sp.pinned)?;
                Some(new_pair_id)
            } else {
                None
            };
            restored_splits.push(RestoredSplitPair {
                saved_pair_id: sp.id,
                restored_pair_id,
                window_id: new_win,
                axis: sp.axis,
                ratio: sp.ratio,
                primary_tab_id: new_primary,
                secondary_tab_id: new_secondary,
                last_focused: sp.last_focused,
                pinned: sp.pinned,
            });
        }

        // If an engine was provided, present only each saved slot, regardless of split ID order.
        if let Some(eng) = engine {
            for win in &snap.windows {
                let active = win.active_tab_id.or_else(|| {
                    let pair = snap.split_pairs.iter().find(|p| {
                        Some(p.id) == win.active_split_pair_id && p.window_id == win.id
                    })?;
                    Some(if pair.last_focused == SplitPane::Primary {
                        pair.primary_tab_id
                    } else {
                        pair.secondary_tab_id
                    })
                });
                if let Some(old_tab) = active
                    && snap
                        .tabs
                        .iter()
                        .any(|t| t.id == old_tab && t.window_id == win.id)
                    && let Some(&new_tab) = tab_id_map.get(&old_tab)
                {
                    state.activate_tab(new_tab, eng)?;
                }
            }
            if let Some(focused_saved) = snap.windows.iter().find(|w| w.is_focused)
                && let Some(&new_focused_win) = window_id_map.get(&focused_saved.id)
            {
                state.focus_window(new_focused_win, eng)?;
            }
            let _ = state.process_engine_events(eng);
        }

        state
            .validate_invariants()
            .map_err(StoreError::IntegrityFailed)?;

        Ok(RestoredSession {
            state,
            profile_id_map,
            workspace_id_map,
            window_id_map,
            tab_id_map,
            folder_id_map,
            pin_id_map,
            split_pairs: restored_splits,
        })
    }

    // -------------------------------------------------------------------------
    // Syncable Domain Tables & FTS5 Search (`bookmarks`, `reading_list`,
    // `notes_meta`, `shield_overrides`, `downloads`, `visited_history`)
    // -------------------------------------------------------------------------

    pub fn upsert_bookmark(&mut self, rec: &BookmarkRecord) -> Result<(), StoreError> {
        Self::write_bookmark(&self.conn, rec)
    }

    pub fn upsert_bookmark_batch(&mut self, records: &[BookmarkRecord]) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for rec in records {
            Self::write_bookmark(&tx, rec)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn undo_bookmark_batch(
        &mut self,
        changes: &[(BookmarkRecord, Option<BookmarkRecord>)],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (after, before) in changes {
            let id = after.id.to_string();
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM bookmarks WHERE id=?1 AND profile_id=?2 AND hlc_ts=?3 AND deleted_at IS NULL)",
                params![id,after.profile_id.as_ulid().to_string(),after.hlc_ts.to_canonical_string()],|r|r.get(0))?;
            if !valid
                || before
                    .as_ref()
                    .is_some_and(|b| b.id != after.id || b.profile_id != after.profile_id)
            {
                return Err(StoreError::InvalidData(
                    "A bookmark changed after the import".into(),
                ));
            }
            let hlc = self.hlc.tick(now_ms);
            if let Some(before) = before {
                let mut rec = before.clone();
                rec.hlc_ts = hlc;
                Self::write_bookmark(&tx, &rec)?;
            } else {
                tx.execute(
                    "UPDATE bookmarks SET hlc_ts=?1,deleted_at=?1 WHERE id=?2",
                    params![hlc.to_canonical_string(), id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn write_bookmark(conn: &Connection, rec: &BookmarkRecord) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO bookmarks (
                id, profile_id, url, canonical_url, title, path_tags, sort_key,
                created_at_ms, hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                url = excluded.url,
                canonical_url = excluded.canonical_url,
                title = excluded.title,
                path_tags = excluded.path_tags,
                sort_key = excluded.sort_key,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at",
            params![
                rec.id.to_string(),
                rec.profile_id.as_ulid().to_string(),
                rec.url,
                rec.canonical_url,
                rec.title,
                rec.path_tags,
                rec.sort_key,
                rec.created_at_ms,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        Ok(())
    }

    pub fn list_bookmarks(&self) -> Result<Vec<BookmarkRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, profile_id, url, canonical_url, title, path_tags, sort_key,
                    created_at_ms, hlc_ts, deleted_at
             FROM bookmarks WHERE deleted_at IS NULL ORDER BY sort_key ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, pid, url, canon, title, tags, sk, created, hlc, del) = r?;
            out.push(BookmarkRecord {
                id: Ulid::from_str_checked(&id)?,
                profile_id: ProfileId::from_ulid(Ulid::from_str_checked(&pid)?),
                url,
                canonical_url: canon,
                title,
                path_tags: tags,
                sort_key: sk,
                created_at_ms: created,
                hlc_ts: HlcTimestamp::parse(&hlc)?,
                deleted_at: del.as_deref().map(HlcTimestamp::parse).transpose()?,
            });
        }
        Ok(out)
    }

    pub fn soft_delete_bookmark(&mut self, id: Ulid, now_wall_ms: u64) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let changed = self.conn.execute(
            "UPDATE bookmarks SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![hlc, id.to_string()],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_reading_item(
        &mut self,
        rec: &ReadingItemRecord,
        body_markdown: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.savepoint()?;
        let tags_json = serde_json::to_string(&rec.tags)?;
        let id_str = rec.id.to_string();
        tx.execute(
            "INSERT INTO reading_list (
                id, url, canonical_url, title, site, author, file_path, content_sha256,
                status, scroll_pct, word_count, tags_json, saved_at_ms, hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
                url = excluded.url,
                canonical_url = excluded.canonical_url,
                title = excluded.title,
                site = excluded.site,
                author = excluded.author,
                file_path = excluded.file_path,
                content_sha256 = excluded.content_sha256,
                status = excluded.status,
                scroll_pct = excluded.scroll_pct,
                word_count = excluded.word_count,
                tags_json = excluded.tags_json,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at",
            params![
                id_str,
                rec.url,
                rec.canonical_url,
                rec.title,
                rec.site,
                rec.author,
                rec.file_path,
                rec.content_sha256,
                rec.status.as_str(),
                f64::from(rec.scroll_pct),
                i64::from(rec.word_count),
                tags_json,
                rec.saved_at_ms,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        tx.execute(
            "DELETE FROM reading_fts WHERE item_id = ?1",
            params![id_str],
        )?;
        if rec.deleted_at.is_none() {
            let tags_joined = rec.tags.join(" ");
            tx.execute(
                "INSERT INTO reading_fts (item_id, url, title, site, tags, body)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id_str,
                    rec.url,
                    rec.title,
                    rec.site,
                    tags_joined,
                    body_markdown
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn soft_delete_reading_item(
        &mut self,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let id_str = id.to_string();
        let tx = self.conn.savepoint()?;
        let changed = tx.execute(
            "UPDATE reading_list SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![hlc, id_str],
        )?;
        tx.execute(
            "DELETE FROM reading_fts WHERE item_id = ?1",
            params![id_str],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn list_reading_items(&self) -> Result<Vec<ReadingItemRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url, canonical_url, title, site, author, file_path, content_sha256,
                    status, scroll_pct, word_count, tags_json, saved_at_ms, hlc_ts, deleted_at
             FROM reading_list WHERE deleted_at IS NULL ORDER BY saved_at_ms DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, f64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, i64>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, Option<String>>(14)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (
                id,
                url,
                canon,
                title,
                site,
                author,
                file_path,
                sha,
                st,
                scroll,
                wc,
                tags_json,
                saved,
                hlc,
                del,
            ) = r?;
            let status = ReadingStatus::parse(&st).ok_or_else(|| {
                StoreError::InvalidData(format!("invalid reading_list status '{st}'"))
            })?;
            out.push(ReadingItemRecord {
                id: Ulid::from_str_checked(&id)?,
                url,
                canonical_url: canon,
                title,
                site,
                author,
                file_path,
                content_sha256: sha,
                status,
                scroll_pct: scroll as f32,
                word_count: u32::try_from(wc).unwrap_or(0),
                tags: serde_json::from_str(&tags_json)?,
                saved_at_ms: saved,
                hlc_ts: HlcTimestamp::parse(&hlc)?,
                deleted_at: del.as_deref().map(HlcTimestamp::parse).transpose()?,
            });
        }
        Ok(out)
    }

    /// Retrieve the indexed Markdown body for a reading-list item from `reading_fts`, if present.
    pub fn get_reading_item_body(&self, id: Ulid) -> Result<Option<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT body FROM reading_fts WHERE item_id = ?1 LIMIT 1")?;
        let body = stmt
            .query_row(params![id.to_string()], |row| row.get::<_, String>(0))
            .optional()?;
        Ok(body)
    }

    pub fn search_reading_list(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT item_id, title, url, bm25(reading_fts) AS rank
             FROM reading_fts
             WHERE reading_fts MATCH ?1
             ORDER BY rank ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, i64::try_from(limit).unwrap_or(50)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, title, url, rank) = r?;
            out.push(SearchHit {
                id: Ulid::from_str_checked(&id)?,
                title,
                url_or_scope: url,
                rank,
            });
        }
        Ok(out)
    }

    pub fn upsert_note_meta(
        &mut self,
        rec: &NoteMetaRecord,
        body_markdown: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.savepoint()?;
        let id_str = rec.id.to_string();
        tx.execute(
            "INSERT INTO notes_meta (
                id, scope_kind, canonical_url, pin_id, workspace_id, file_path,
                title, content_sha256, updated_at_ms, hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
                scope_kind = excluded.scope_kind,
                canonical_url = excluded.canonical_url,
                pin_id = excluded.pin_id,
                workspace_id = excluded.workspace_id,
                file_path = excluded.file_path,
                title = excluded.title,
                content_sha256 = excluded.content_sha256,
                updated_at_ms = excluded.updated_at_ms,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at",
            params![
                id_str,
                rec.scope_kind.as_str(),
                rec.canonical_url,
                rec.pin_id.map(|p| p.as_ulid().to_string()),
                rec.workspace_id.map(|w| w.as_ulid().to_string()),
                rec.file_path,
                rec.title,
                rec.content_sha256,
                rec.updated_at_ms,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        tx.execute("DELETE FROM notes_fts WHERE note_id = ?1", params![id_str])?;
        if rec.deleted_at.is_none() {
            tx.execute(
                "INSERT INTO notes_fts (note_id, scope_kind, canonical_url, title, body)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id_str,
                    rec.scope_kind.as_str(),
                    rec.canonical_url.as_deref().unwrap_or(""),
                    rec.title,
                    body_markdown
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn soft_delete_note_meta(
        &mut self,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let id_str = id.to_string();
        let tx = self.conn.savepoint()?;
        let changed = tx.execute(
            "UPDATE notes_meta SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![hlc, id_str],
        )?;
        tx.execute("DELETE FROM notes_fts WHERE note_id = ?1", params![id_str])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn list_notes_meta(&self) -> Result<Vec<NoteMetaRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, scope_kind, canonical_url, pin_id, workspace_id, file_path,
                    title, content_sha256, updated_at_ms, hlc_ts, deleted_at
             FROM notes_meta WHERE deleted_at IS NULL ORDER BY updated_at_ms DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, sk, canon, pid, wid, fp, title, sha, upd, hlc, del) = r?;
            let scope_kind = NoteScopeKind::parse(&sk).ok_or_else(|| {
                StoreError::InvalidData(format!("invalid note scope_kind '{sk}'"))
            })?;
            out.push(NoteMetaRecord {
                id: Ulid::from_str_checked(&id)?,
                scope_kind,
                canonical_url: canon,
                pin_id: pid
                    .as_deref()
                    .map(Ulid::from_str_checked)
                    .transpose()?
                    .map(PinId::from_ulid),
                workspace_id: wid
                    .as_deref()
                    .map(Ulid::from_str_checked)
                    .transpose()?
                    .map(WorkspaceId::from_ulid),
                file_path: fp,
                title,
                content_sha256: sha,
                updated_at_ms: upd,
                hlc_ts: HlcTimestamp::parse(&hlc)?,
                deleted_at: del.as_deref().map(HlcTimestamp::parse).transpose()?,
            });
        }
        Ok(out)
    }

    pub fn search_notes(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT note_id, title, canonical_url, bm25(notes_fts) AS rank
             FROM notes_fts
             WHERE notes_fts MATCH ?1
             ORDER BY rank ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, i64::try_from(limit).unwrap_or(50)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, title, url, rank) = r?;
            out.push(SearchHit {
                id: Ulid::from_str_checked(&id)?,
                title,
                url_or_scope: url,
                rank,
            });
        }
        Ok(out)
    }

    pub fn upsert_shield_override(&mut self, rec: &ShieldOverrideRecord) -> Result<(), StoreError> {
        let allowed_json = serde_json::to_string(&rec.allowed_hosts)?;
        self.conn.execute(
            "INSERT INTO shield_overrides (id, host, mode, allowed_hosts_json, hlc_ts, deleted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(host) DO UPDATE SET
                mode = excluded.mode,
                allowed_hosts_json = excluded.allowed_hosts_json,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at",
            params![
                rec.id.to_string(),
                rec.host,
                rec.mode.as_str(),
                allowed_json,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        Ok(())
    }

    pub fn get_shield_override(
        &self,
        host: &str,
    ) -> Result<Option<ShieldOverrideRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, host, mode, allowed_hosts_json, hlc_ts, deleted_at
                 FROM shield_overrides WHERE host = ?1 AND deleted_at IS NULL",
                params![host],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((id, host, mode_str, allowed_json, hlc, del)) => {
                let mode = ShieldMode::parse(&mode_str).ok_or_else(|| {
                    StoreError::InvalidData(format!("invalid shield mode '{mode_str}'"))
                })?;
                Ok(Some(ShieldOverrideRecord {
                    id: Ulid::from_str_checked(&id)?,
                    host,
                    mode,
                    allowed_hosts: serde_json::from_str(&allowed_json)?,
                    hlc_ts: HlcTimestamp::parse(&hlc)?,
                    deleted_at: del.as_deref().map(HlcTimestamp::parse).transpose()?,
                }))
            }
        }
    }

    pub fn soft_delete_shield_override(
        &mut self,
        host: &str,
        now_wall_ms: u64,
    ) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let changed = self.conn.execute(
            "UPDATE shield_overrides SET deleted_at = ?1, hlc_ts = ?1 WHERE host = ?2 AND deleted_at IS NULL",
            params![hlc, host],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_download(&mut self, rec: &DownloadRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO downloads (
                id, profile_id, url, target_path, filename, mime_type,
                total_bytes, received_bytes, state, started_at_ms, completed_at_ms,
                hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                target_path = excluded.target_path,
                received_bytes = excluded.received_bytes,
                state = excluded.state,
                completed_at_ms = excluded.completed_at_ms,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at",
            params![
                rec.id.to_string(),
                rec.profile_id.as_ulid().to_string(),
                rec.url,
                rec.target_path,
                rec.filename,
                rec.mime_type,
                rec.total_bytes,
                rec.received_bytes,
                rec.state.as_str(),
                rec.started_at_ms,
                rec.completed_at_ms,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        Ok(())
    }

    pub fn list_downloads(&self) -> Result<Vec<DownloadRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, profile_id, url, target_path, filename, mime_type,
                    total_bytes, received_bytes, state, started_at_ms, completed_at_ms,
                    hlc_ts, deleted_at
             FROM downloads WHERE deleted_at IS NULL ORDER BY started_at_ms DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, Option<String>>(12)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, pid, url, path, name, mime, total, recv, st, start, done, hlc, del) = r?;
            let state = DownloadState::parse(&st)
                .ok_or_else(|| StoreError::InvalidData(format!("invalid download state '{st}'")))?;
            out.push(DownloadRecord {
                id: Ulid::from_str_checked(&id)?,
                profile_id: ProfileId::from_ulid(Ulid::from_str_checked(&pid)?),
                url,
                target_path: path,
                filename: name,
                mime_type: mime,
                total_bytes: total,
                received_bytes: recv,
                state,
                started_at_ms: start,
                completed_at_ms: done,
                hlc_ts: HlcTimestamp::parse(&hlc)?,
                deleted_at: del.as_deref().map(HlcTimestamp::parse).transpose()?,
            });
        }
        Ok(out)
    }

    pub fn soft_delete_download(&mut self, id: Ulid, now_wall_ms: u64) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let changed = self.conn.execute(
            "UPDATE downloads SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![hlc, id.to_string()],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_visited_history(&mut self, rec: &VisitedHistoryRecord) -> Result<(), StoreError> {
        let tx = self.conn.savepoint()?;
        let id_str = rec.id.to_string();
        let changed = tx.execute(
            "INSERT INTO visited_history (
                id, profile_id, workspace_id, url, host, title, excerpt,
                visited_at_ms, hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                url = excluded.url,
                host = excluded.host,
                title = excluded.title,
                excerpt = excluded.excerpt,
                visited_at_ms = excluded.visited_at_ms,
                hlc_ts = excluded.hlc_ts,
                deleted_at = excluded.deleted_at
             WHERE visited_history.deleted_at IS NULL
               AND visited_history.profile_id = excluded.profile_id",
            params![
                id_str,
                rec.profile_id.as_ulid().to_string(),
                rec.workspace_id.map(|w| w.as_ulid().to_string()),
                rec.url,
                rec.host,
                rec.title,
                rec.excerpt,
                rec.visited_at_ms,
                rec.hlc_ts.to_canonical_string(),
                rec.deleted_at
                    .as_ref()
                    .map(HlcTimestamp::to_canonical_string),
            ],
        )?;
        // A late title or address callback must never resurrect a forgotten visit.
        if changed == 0 {
            return Ok(());
        }
        tx.execute(
            "DELETE FROM visited_fts WHERE visit_id = ?1",
            params![id_str],
        )?;
        if rec.deleted_at.is_none() {
            tx.execute(
                "INSERT INTO visited_fts (visit_id, profile_id, workspace_id, url, host, title, excerpt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id_str,
                    rec.profile_id.as_ulid().to_string(),
                    rec.workspace_id
                        .map(|w| w.as_ulid().to_string())
                        .unwrap_or_default(),
                    rec.url,
                    rec.host,
                    rec.title,
                    rec.excerpt
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Expire a bounded batch of visits and their search rows atomically.
    /// A zero-day policy explicitly retains all history.
    pub fn expire_history(
        &mut self,
        now_ms: u64,
        days: u32,
        limit: u32,
    ) -> Result<usize, StoreError> {
        if days == 0 || limit == 0 {
            return Ok(0);
        }
        let cutoff = now_ms.saturating_sub(u64::from(days) * 86_400_000);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids = {
            let mut stmt=tx.prepare("SELECT id FROM visited_history WHERE deleted_at IS NULL AND visited_at_ms < ?1 ORDER BY visited_at_ms LIMIT ?2")?;
            stmt.query_map(
                params![i64::try_from(cutoff).unwrap_or(i64::MAX), limit],
                |row| row.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?
        };
        for id in &ids {
            let hlc = self.hlc.tick(now_ms).to_canonical_string();
            tx.execute("DELETE FROM visited_fts WHERE visit_id=?1", [id])?;
            tx.execute(
                "UPDATE visited_history SET title='',url='',host='',excerpt='',deleted_at=?1,hlc_ts=?1 WHERE id=?2",
                params![hlc, id],
            )?;
        }
        tx.commit()?;
        Ok(ids.len())
    }

    pub fn soft_delete_visited(&mut self, id: Ulid, now_wall_ms: u64) -> Result<bool, StoreError> {
        let hlc = self.hlc.tick(now_wall_ms).to_canonical_string();
        let id_str = id.to_string();
        let tx = self.conn.savepoint()?;
        let changed = tx.execute(
            "UPDATE visited_history SET title='', url='', host='', excerpt='', deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![hlc, id_str],
        )?;
        tx.execute(
            "DELETE FROM visited_fts WHERE visit_id = ?1",
            params![id_str],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn search_visited(
        &self,
        query: &str,
        profile_filter: Option<ProfileId>,
        limit: usize,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let mut out = Vec::new();
        if let Some(pid) = profile_filter {
            let mut stmt = self.conn.prepare(
                "SELECT visit_id, title, url, bm25(visited_fts) AS rank
                 FROM visited_fts
                 WHERE visited_fts MATCH ?1 AND profile_id = ?2
                 ORDER BY rank ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![
                    query,
                    pid.as_ulid().to_string(),
                    i64::try_from(limit).unwrap_or(50)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                    ))
                },
            )?;
            for r in rows {
                let (id, title, url, rank) = r?;
                out.push(SearchHit {
                    id: Ulid::from_str_checked(&id)?,
                    title,
                    url_or_scope: url,
                    rank,
                });
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT visit_id, title, url, bm25(visited_fts) AS rank
                 FROM visited_fts
                 WHERE visited_fts MATCH ?1
                 ORDER BY rank ASC
                 LIMIT ?2",
            )?;
            let rows =
                stmt.query_map(params![query, i64::try_from(limit).unwrap_or(50)], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f64>(3)?,
                    ))
                })?;
            for r in rows {
                let (id, title, url, rank) = r?;
                out.push(SearchHit {
                    id: Ulid::from_str_checked(&id)?,
                    title,
                    url_or_scope: url,
                    rank,
                });
            }
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // App Preferences & Persistent Bookmark Folders (Migration v2)
    // -------------------------------------------------------------------------

    /// Connection-local triggers make the row and its pending change durable
    /// together. Only IDs and revisions are journalled. Nothing is copied to
    /// the shared folder while the user is editing or importing a library.
    pub fn track_library_changes(&self, bookmarks: bool, reading: bool) -> Result<(), StoreError> {
        self.conn
            .execute_batch("CREATE TEMP TABLE IF NOT EXISTS applying_sync (guard INTEGER)")?;
        for (table, enabled) in [("bookmarks", bookmarks), ("reading_list", reading)] {
            for event in ["INSERT", "UPDATE"] {
                let name = format!("observe_{table}_{event}");
                if !enabled {
                    self.conn
                        .execute_batch(&format!("DROP TRIGGER IF EXISTS temp.{name}"))?;
                    continue;
                }
                self.conn.execute_batch(&format!(
                    "CREATE TEMP TRIGGER IF NOT EXISTS {name} AFTER {event} ON main.{table}
                     WHEN NOT EXISTS (SELECT 1 FROM applying_sync)
                     BEGIN
                         INSERT INTO app_preferences(key,value,updated_at_ms)
                         VALUES ('sync.local.{table}.' || NEW.id, NEW.hlc_ts, 0)
                         ON CONFLICT(key) DO UPDATE SET value=excluded.value;
                     END;"
                ))?;
            }
        }
        Ok(())
    }

    /// Match the exact persisted revision. Missing rows are never deletions.
    pub fn pending_library_changes(
        &self,
        reading: bool,
    ) -> Result<Vec<(Ulid, String, bool)>, StoreError> {
        let table = if reading { "reading_list" } else { "bookmarks" };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT r.id, r.hlc_ts, r.deleted_at IS NOT NULL FROM {table} AS r
             JOIN app_preferences AS p ON p.key='sync.local.{table}.' || r.id AND r.hlc_ts=p.value
             ORDER BY r.id"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.map(|row| {
            let (id, revision, deleted) = row?;
            Ok((Ulid::from_str_checked(&id)?, revision, deleted))
        })
        .collect()
    }

    /// Acknowledge only what has reached the durable local operation log.
    pub fn acknowledge_library_changes(
        &mut self,
        changes: &[(bool, Ulid, String)],
    ) -> Result<(), StoreError> {
        if changes.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (reading, id, revision) in changes {
            let table = if *reading {
                "reading_list"
            } else {
                "bookmarks"
            };
            tx.execute(
                "DELETE FROM app_preferences WHERE key = ?1 AND value = ?2",
                params![format!("sync.local.{table}.{id}"), revision],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// All remote rows and search index writes commit together. The guard is
    /// connection-local so simultaneous edits in other windows still journal.
    pub fn apply_remote_batch<T, E: From<StoreError>>(
        &mut self,
        write: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let clock = self.hlc.clone();
        let exec = |db: &Connection, sql: &str| db.execute_batch(sql).map_err(StoreError::from);
        exec(
            &self.conn,
            "CREATE TEMP TABLE IF NOT EXISTS applying_sync (guard INTEGER); BEGIN IMMEDIATE;",
        )?;
        let result = (|| {
            exec(&self.conn, "INSERT INTO applying_sync VALUES(1);")?;
            let result = write(self)?;
            exec(&self.conn, "DELETE FROM applying_sync; COMMIT;")?;
            Ok(result)
        })();
        if result.is_err() {
            self.hlc = clock;
            if !self.conn.is_autocommit() {
                exec(&self.conn, "ROLLBACK;")?;
            }
        }
        result
    }

    /// Read a key from `app_preferences`.
    pub fn get_preference(&self, key: &str) -> Result<Option<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM app_preferences WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get::<_, String>(0)?))
        } else {
            Ok(None)
        }
    }

    /// Set or clear a key in `app_preferences`.
    pub fn set_preference(
        &mut self,
        key: &str,
        value: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        match value.map(str::trim).filter(|s| !s.is_empty()) {
            Some(val) => {
                self.conn.execute(
                    "INSERT INTO app_preferences (key, value, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value,
                        updated_at_ms = excluded.updated_at_ms",
                    params![key, val, now_ms],
                )?;
            }
            None => {
                self.conn
                    .execute("DELETE FROM app_preferences WHERE key = ?1", params![key])?;
            }
        }
        Ok(())
    }

    /// List all user-created bookmark folders stored in `bookmark_folders`.
    pub fn list_bookmark_folders(&self) -> Result<Vec<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM bookmark_folders ORDER BY path ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Persist a bookmark folder path (preserving empty folders across restarts).
    pub fn create_bookmark_folder(&mut self, path: &str, now_ms: i64) -> Result<(), StoreError> {
        let clean = path.trim().trim_matches('/');
        if clean.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO bookmark_folders (path, created_at_ms)
             VALUES (?1, ?2)
             ON CONFLICT(path) DO NOTHING",
            params![clean, now_ms],
        )?;
        Ok(())
    }

    /// Remove a bookmark folder entry from `bookmark_folders`.
    pub fn delete_bookmark_folder(&mut self, path: &str) -> Result<(), StoreError> {
        let clean = path.trim().trim_matches('/');
        self.conn.execute(
            "DELETE FROM bookmark_folders WHERE path = ?1",
            params![clean],
        )?;
        Ok(())
    }

    /// Look up a persisted per-profile, per-origin site permission decision.
    pub fn get_site_permission(
        &self,
        profile_id: &str,
        origin: &str,
        permission: &str,
    ) -> Result<Option<SitePermissionDecision>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT decision FROM site_permissions
             WHERE profile_id = ?1 AND origin = ?2 AND permission = ?3",
        )?;
        let raw: Option<String> = stmt
            .query_row(params![profile_id, origin, permission], |row| row.get(0))
            .optional()?;
        Ok(raw.and_then(|v| SitePermissionDecision::parse(&v)))
    }

    /// Persist a per-profile, per-origin site permission decision (`allow` or `deny`).
    pub fn set_site_permission(
        &mut self,
        profile_id: &str,
        origin: &str,
        permission: &str,
        decision: SitePermissionDecision,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO site_permissions (profile_id, origin, permission, decision, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(profile_id, origin, permission)
             DO UPDATE SET decision = excluded.decision, updated_at_ms = excluded.updated_at_ms",
            params![profile_id, origin, permission, decision.as_str(), now_ms],
        )?;
        Ok(())
    }

    /// Revoke a saved per-profile site permission (returns to prompt-on-request).
    pub fn delete_site_permission(
        &mut self,
        profile_id: &str,
        origin: &str,
        permission: &str,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM site_permissions
             WHERE profile_id = ?1 AND origin = ?2 AND permission = ?3",
            params![profile_id, origin, permission],
        )?;
        Ok(())
    }

    /// List persisted site permissions for `profile_id` (optionally filtered to `origin`).
    pub fn list_site_permissions(
        &self,
        profile_id: &str,
        origin: Option<&str>,
    ) -> Result<Vec<SitePermissionRecord>, StoreError> {
        let mut out = Vec::new();
        if let Some(origin) = origin {
            let mut stmt = self.conn.prepare(
                "SELECT profile_id, origin, permission, decision, updated_at_ms
                 FROM site_permissions
                 WHERE profile_id = ?1 AND origin = ?2
                 ORDER BY permission ASC",
            )?;
            let rows = stmt.query_map(params![profile_id, origin], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            for r in rows {
                let (pid, orig, perm, dec, ts) = r?;
                if let Some(decision) = SitePermissionDecision::parse(&dec) {
                    out.push(SitePermissionRecord {
                        profile_id: pid,
                        origin: orig,
                        permission: perm,
                        decision,
                        updated_at_ms: ts,
                    });
                }
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT profile_id, origin, permission, decision, updated_at_ms
                 FROM site_permissions
                 WHERE profile_id = ?1
                 ORDER BY origin ASC, permission ASC",
            )?;
            let rows = stmt.query_map(params![profile_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            for r in rows {
                let (pid, orig, perm, dec, ts) = r?;
                if let Some(decision) = SitePermissionDecision::parse(&dec) {
                    out.push(SitePermissionRecord {
                        profile_id: pid,
                        origin: orig,
                        permission: perm,
                        decision,
                        updated_at_ms: ts,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Look up a persisted per-profile, per-host zoom level (`0.0` = 100%).
    pub fn get_site_zoom(&self, profile_id: &str, host: &str) -> Result<Option<f64>, StoreError> {
        let host_norm = host.trim().to_ascii_lowercase();
        if host_norm.is_empty() {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare(
            "SELECT zoom_level FROM site_zoom_levels WHERE profile_id = ?1 AND host = ?2",
        )?;
        Ok(stmt
            .query_row(params![profile_id, host_norm], |row| row.get(0))
            .optional()?)
    }

    /// Persist a per-profile, per-host zoom level (deletes the row when `zoom_level` is `0.0`).
    pub fn set_site_zoom(
        &mut self,
        profile_id: &str,
        host: &str,
        zoom_level: f64,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let host_norm = host.trim().to_ascii_lowercase();
        if host_norm.is_empty() {
            return Ok(());
        }
        if !zoom_level.is_finite() || zoom_level.abs() < 0.001 {
            self.conn.execute(
                "DELETE FROM site_zoom_levels WHERE profile_id = ?1 AND host = ?2",
                params![profile_id, host_norm],
            )?;
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO site_zoom_levels (profile_id, host, zoom_level, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(profile_id, host)
             DO UPDATE SET zoom_level = excluded.zoom_level, updated_at_ms = excluded.updated_at_ms",
            params![profile_id, host_norm, zoom_level.clamp(-8.0, 9.0), now_ms],
        )?;
        Ok(())
    }

    /// List all persisted non-default per-host zoom levels for `profile_id`.
    pub fn list_site_zooms(&self, profile_id: &str) -> Result<Vec<(String, f64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT host, zoom_level FROM site_zoom_levels WHERE profile_id = ?1 ORDER BY host ASC",
        )?;
        let rows = stmt.query_map(params![profile_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

fn collect_scope_org_entries(
    state: &BrowserState,
    window_id: WindowId,
    folders_d1: &mut Vec<(omasium_core::Folder, String)>,
    folders_d2: &mut Vec<(omasium_core::Folder, String)>,
    pins: &mut Vec<(omasium_core::Pin, String)>,
) -> Result<(), StoreError> {
    let entries = state.visible_rail_entries(window_id)?;
    let mut top_pin_idx = 0usize;
    let mut top_folder_idx = 0usize;
    for entry in entries {
        match entry {
            RailEntry::Pin(pin_id) => {
                if let Some(pin) = state.pin(pin_id) {
                    pins.push((pin.clone(), sort_key_for_index(top_pin_idx)));
                    top_pin_idx += 1;
                }
            }
            RailEntry::Folder { folder_id, .. } => {
                if let Some(folder) = state.folder(folder_id) {
                    folders_d1.push((folder.clone(), sort_key_for_index(top_folder_idx)));
                    top_folder_idx += 1;
                    for (pidx, &pid) in folder.pins.iter().enumerate() {
                        if let Some(pin) = state.pin(pid) {
                            pins.push((pin.clone(), sort_key_for_index(pidx)));
                        }
                    }
                    for (cidx, &cid) in folder.child_folders.iter().enumerate() {
                        if let Some(child) = state.folder(cid) {
                            folders_d2.push((child.clone(), sort_key_for_index(cidx)));
                            for (cpidx, &cpid) in child.pins.iter().enumerate() {
                                if let Some(pin) = state.pin(cpid) {
                                    pins.push((pin.clone(), sort_key_for_index(cpidx)));
                                }
                            }
                        }
                    }
                }
            }
            RailEntry::SplitPair(_) | RailEntry::Tab(_) => {}
        }
    }
    Ok(())
}

fn tombstone_missing_rows(
    tx: &Transaction<'_>,
    table: &str,
    active_ids: &BTreeSet<String>,
    hlc_clock: &mut HlcClock,
    wall_ms: u64,
) -> Result<(), StoreError> {
    let existing: Vec<String> = {
        let sql = format!("SELECT id FROM {table} WHERE deleted_at IS NULL");
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for r in rows {
            ids.push(r?);
        }
        ids
    };
    let update_sql = format!("UPDATE {table} SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2");
    for id in existing {
        if !active_ids.contains(&id) {
            let hlc = hlc_clock.tick(wall_ms).to_canonical_string();
            tx.execute(&update_sql, params![hlc, id])?;
        }
    }
    Ok(())
}

fn sort_key_for_index(idx: usize) -> String {
    format!("{idx:08}")
}

fn encode_org_scope(scope: OrgScope) -> (&'static str, String) {
    match scope {
        OrgScope::Workspace(id) => ("workspace", id.as_ulid().to_string()),
        OrgScope::Window(id) => ("window", id.as_ulid().to_string()),
    }
}

fn decode_saved_scope(kind: &str, id: &str) -> Result<SavedScope, StoreError> {
    let ulid = Ulid::from_str_checked(id)?;
    match kind {
        "workspace" => Ok(SavedScope::Workspace(WorkspaceId::from_ulid(ulid))),
        "window" => Ok(SavedScope::Window(WindowId::from_ulid(ulid))),
        _ => Err(StoreError::InvalidData(format!(
            "invalid scope_kind '{kind}'"
        ))),
    }
}

fn map_saved_scope(
    scope: SavedScope,
    workspace_map: &BTreeMap<WorkspaceId, WorkspaceId>,
    window_map: &BTreeMap<WindowId, WindowId>,
) -> Option<OrgScope> {
    match scope {
        SavedScope::Workspace(old) => workspace_map.get(&old).copied().map(OrgScope::Workspace),
        SavedScope::Window(old) => window_map.get(&old).copied().map(OrgScope::Window),
    }
}

fn encode_folder_kind(kind: FolderKind) -> &'static str {
    match kind {
        FolderKind::Pinned => "pinned",
        FolderKind::Stashed => "stashed",
        FolderKind::Dynamic => "dynamic",
    }
}

fn decode_folder_kind(s: &str) -> Result<FolderKind, StoreError> {
    match s {
        "pinned" => Ok(FolderKind::Pinned),
        "stashed" => Ok(FolderKind::Stashed),
        "dynamic" => Ok(FolderKind::Dynamic),
        _ => Err(StoreError::InvalidData(format!(
            "invalid folder kind '{s}'"
        ))),
    }
}

fn encode_split_axis(axis: SplitAxis) -> &'static str {
    match axis {
        SplitAxis::Horizontal => "horizontal",
        SplitAxis::Vertical => "vertical",
    }
}

fn decode_split_axis(s: &str) -> Result<SplitAxis, StoreError> {
    match s {
        "horizontal" => Ok(SplitAxis::Horizontal),
        "vertical" => Ok(SplitAxis::Vertical),
        _ => Err(StoreError::InvalidData(format!("invalid split axis '{s}'"))),
    }
}

fn encode_split_pane(pane: SplitPane) -> &'static str {
    match pane {
        SplitPane::Primary => "primary",
        SplitPane::Secondary => "secondary",
    }
}

fn decode_split_pane(s: &str) -> Result<SplitPane, StoreError> {
    match s {
        "primary" => Ok(SplitPane::Primary),
        "secondary" => Ok(SplitPane::Secondary),
        _ => Err(StoreError::InvalidData(format!("invalid split pane '{s}'"))),
    }
}

fn is_known_syncable_table(table: &str) -> bool {
    matches!(
        table,
        "profiles"
            | "workspaces"
            | "windows"
            | "tabs"
            | "pins"
            | "folders"
            | "global_pins"
            | "split_pairs"
            | "bookmarks"
            | "reading_list"
            | "notes_meta"
            | "shield_overrides"
            | "downloads"
            | "visited_history"
    )
}

fn current_wall_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
