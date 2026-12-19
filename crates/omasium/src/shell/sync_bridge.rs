//! Live Multi-Device CRDT Sync Manager (`crates/omasium-sync` wired into `Shell` & `omasium-store`).
//!
//! Coordinates:
//! - Persistent machine-local `DeviceId` + monotonic `last_local_seq` stored in
//!   `<local_state_dir>/sync-device.json` (e.g. `$XDG_DATA_HOME/omasium/sync-device.json`),
//!   NEVER inside the shared sync folder
//! - Append-only Tier-A HLC CRDT op-log authoring (`omasium_sync::SyncEngine`) on live
//!   bookmark, workspace, pin, folder, reading-list, and shield-override mutations
//! - Strictly enforced Tier-A/B/C Trust Boundary Firewall (never syncs cookies,
//!   passwords, passkeys, active form drafts, or Private windows)
//! - Mode 1 zero-conflict Folder/Git transport (`devices/<device_id>.jsonl`,
//!   `cursors/<device_id>.json`, `reading-list/*.md`) + atomic `SyncBundle` export/import
//! - Live [`LiveSyncSnapshot`] surfaced in `Right Panel → About → System → Sync` and
//!   over `omasium-broker` (`sync.status`, `sync.now`, `sync.export`, `sync.import`).

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use omasium_config::{SyncConfig, SyncMode};
use omasium_store::{
    BookmarkRecord, ReadingItemRecord, SavedFolder, SavedGlobalPin, SavedPin, SavedWorkspace, Store,
};
use omasium_sync::{
    DeviceId, EntityKey, FolderSyncReport, FolderTransport, SYNC_SCHEMA_VERSION, SyncBookmark,
    SyncCategory, SyncEngine, SyncError, SyncFolder, SyncOp, SyncPayload, SyncPin, SyncReadingItem,
    SyncWorkspace, export_bundle, import_bundle,
};
use serde::{Deserialize, Serialize};

const LOCAL_DEVICE_STATE_FILENAME: &str = "sync-device.json";
static DEVICE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static STATE_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Machine-local sync writer identity and monotonic sequence floor persisted outside
/// the shared sync folder (`<local_state_dir>/sync-device.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LocalSyncDeviceState {
    schema_version: u32,
    device_id: DeviceId,
    last_local_seq: u64,
    // Preserve unexported operations across a crash, including deletions that
    // cannot be reconstructed by enumerating the remaining SQLite records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<SyncOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<PathBuf>,
}

/// Live UI & IPC snapshot of Omasium's local-first multi-device sync engine.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSyncSnapshot {
    pub mode_label: String,
    pub mode_active: bool,
    pub device_id: String,
    pub device_name: String,
    pub folder_path: String,
    pub local_seq: u64,
    pub live_entities: usize,
    pub retained_tombstones: usize,
    pub other_devices_count: usize,
    pub conflict_copies: usize,
    pub last_synced_ms: Option<u64>,
    pub last_summary: Option<String>,
    pub last_error: Option<String>,
}

/// Live local-first sync manager owned by `ShellController` / `Shell`.
pub struct LiveSyncManager {
    engine: SyncEngine,
    folder_dir: PathBuf,
    local_state_dir: Option<PathBuf>,
    persisted_seq: u64,
    exported_seq: u64,
    pending_on_disk: bool,
    last_synced_ms: Option<u64>,
    last_summary: Option<String>,
    last_error: Option<String>,
}

impl LiveSyncManager {
    /// Initialize from validated [`SyncConfig`] and local app-data directory
    /// (e.g. `$XDG_DATA_HOME/omasium`).
    pub fn open(config: SyncConfig, data_dir: &Path) -> Result<Self, SyncError> {
        Self::open_with_local_state_dir(config, data_dir.to_path_buf())
    }

    /// Initialize from validated [`SyncConfig`] using an explicit machine-local
    /// state directory for `<local_state_dir>/sync-device.json` (useful for
    /// deterministic multi-device tests sharing a single sync folder).
    pub fn open_with_local_state_dir(
        config: SyncConfig,
        local_state_dir: PathBuf,
    ) -> Result<Self, SyncError> {
        let folder_dir = resolve_sync_folder(&config, &local_state_dir);
        let (mut state, existed) = load_or_create_local_device_state(&local_state_dir)?;
        let (local_ops, folder_max_seq) =
            if config.mode == SyncMode::Folder && !config.folder.encrypt {
                FolderTransport::read_device_shard_ops_readonly(&folder_dir, &state.device_id)?
            } else {
                (Vec::new(), 0)
            };
        if !state.pending.is_empty() && state.destination.as_ref() != Some(&folder_dir) {
            return Err(SyncError::InvalidOp(
                "Finish pending sync in the previous folder before changing destinations".into(),
            ));
        }
        let initial_seq = state.last_local_seq.max(folder_max_seq);
        let mut engine =
            SyncEngine::with_initial_sequence(state.device_id.clone(), config, initial_seq)?;
        if !local_ops.is_empty() {
            let _ = engine.restore_local_ops(&local_ops)?;
        }
        if !state.pending.is_empty() {
            engine.restore_local_ops(&state.pending)?;
        }
        let effective_seq = engine.local_seq().max(initial_seq);
        engine.advance_local_sequence_to(effective_seq);
        if !existed || effective_seq > state.last_local_seq {
            state.last_local_seq = effective_seq;
            save_local_device_state_atomic(&local_state_dir, &state)?;
        }
        Ok(Self {
            engine,
            folder_dir,
            local_state_dir: Some(local_state_dir),
            persisted_seq: state.last_local_seq,
            exported_seq: folder_max_seq,
            pending_on_disk: !state.pending.is_empty(),
            last_synced_ms: None,
            last_summary: None,
            last_error: None,
        })
    }

    /// Fallback in-memory manager used in ephemeral/test setups when filesystem init fails.
    #[must_use]
    pub fn ephemeral(config: SyncConfig, folder_dir: PathBuf) -> Self {
        let device_id = DeviceId::new("dev-ephemeral").expect("static fallback device id is valid");
        let engine = SyncEngine::new(device_id, config).expect("sync engine init");
        Self {
            engine,
            folder_dir,
            local_state_dir: None,
            persisted_seq: 0,
            exported_seq: 0,
            pending_on_disk: false,
            last_synced_ms: None,
            last_summary: None,
            last_error: None,
        }
    }

    /// Return the path to `<local_state_dir>/sync-device.json` when backed by disk.
    #[cfg(test)]
    #[must_use]
    pub fn local_state_file_path(&self) -> Option<PathBuf> {
        self.local_state_dir
            .as_ref()
            .map(|dir| dir.join(LOCAL_DEVICE_STATE_FILENAME))
    }

    /// Refresh configuration on hot-reload of `config.lua` without losing local
    /// op-log sequence or replaying local operations as remote operations.
    pub fn reload_config(&mut self, config: SyncConfig, data_dir: &Path) {
        let folder = resolve_sync_folder(&config, data_dir);
        if folder != self.folder_dir
            && let Some(local) = self.local_state_dir.clone()
        {
            match Self::open_with_local_state_dir(config, local) {
                Ok(replacement) => *self = replacement,
                Err(err) => {
                    let mut paused = self.engine.config().clone();
                    paused.mode = SyncMode::Off;
                    self.engine.update_config(paused);
                    self.last_error = Some(err.to_string());
                }
            }
            return;
        }
        self.folder_dir = folder;
        self.engine.update_config(config);
        if self.engine.config().mode != SyncMode::Folder || self.engine.config().folder.encrypt {
            return;
        }
        if let Ok((local_ops, folder_max_seq)) = FolderTransport::read_device_shard_ops_readonly(
            &self.folder_dir,
            self.engine.device_id(),
        ) {
            if !local_ops.is_empty() {
                let _ = self.engine.restore_local_ops(&local_ops);
            }
            self.engine.advance_local_sequence_to(folder_max_seq);
            self.exported_seq = folder_max_seq;
        }
        self.save_pending();
    }

    fn save_pending(&mut self) {
        if let Err(e) = self.persist_local_device_state() {
            self.last_error = Some(format!("Could not save pending changes. {e}"));
        }
    }

    fn persist_local_device_state(&mut self) -> Result<(), SyncError> {
        let Some(ref state_dir) = self.local_state_dir else {
            return Ok(());
        };
        let current_seq = self.engine.local_seq();
        let pending_cleared = self.pending_on_disk && self.exported_seq >= current_seq;
        if current_seq <= self.persisted_seq
            && !pending_cleared
            && state_dir.join(LOCAL_DEVICE_STATE_FILENAME).is_file()
        {
            return Ok(());
        }
        let pending = if self.engine.config().mode == SyncMode::Folder || self.pending_on_disk {
            self.engine.local_ops_since(self.exported_seq)
        } else {
            Vec::new()
        };
        let state = LocalSyncDeviceState {
            destination: (!pending.is_empty()).then(|| self.folder_dir.clone()),
            pending,
            schema_version: SYNC_SCHEMA_VERSION,
            device_id: self.engine.device_id().clone(),
            last_local_seq: current_seq.max(self.persisted_seq),
        };
        save_local_device_state_atomic(state_dir, &state)?;
        self.persisted_seq = state.last_local_seq;
        self.pending_on_disk = !state.pending.is_empty();
        Ok(())
    }

    #[must_use]
    pub fn snapshot(&self) -> LiveSyncSnapshot {
        let st = self.engine.status();
        let mode_label = match st.mode {
            SyncMode::Off => "Off (local only)",
            SyncMode::Folder => "Local folder / Git",
            SyncMode::Tailscale => "Tailscale P2P",
            SyncMode::Bowerbird => "Bowerbird E2EE",
        }
        .to_owned();
        LiveSyncSnapshot {
            mode_label,
            mode_active: st.mode != SyncMode::Off,
            device_id: st.device_id.to_string(),
            device_name: st.device_name,
            folder_path: self.folder_dir.display().to_string(),
            local_seq: st.local_seq,
            live_entities: st.live_entities,
            retained_tombstones: st.retained_tombstones,
            other_devices_count: st.other_devices_count,
            conflict_copies: self
                .engine
                .state()
                .entities
                .values()
                .map(|e| e.conflict_copies().len())
                .sum(),
            last_synced_ms: self.last_synced_ms,
            last_summary: self.last_summary.clone(),
            last_error: self.last_error.clone(),
        }
    }

    // -------------------------------------------------------------------------
    // Live Tier-A Mutation Hooks (Honoring SyncConfig + TrustBoundaryFirewall)
    // -------------------------------------------------------------------------

    pub fn record_bookmark_upsert(&mut self, rec: &BookmarkRecord, now_wall_ms: u64) {
        if self
            .engine
            .upsert_bookmark(
                rec.id.to_string(),
                SyncBookmark::from_record(rec),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_bookmark_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        if self
            .engine
            .delete_entity(
                SyncCategory::Bookmarks,
                entity_id,
                Some("user_deleted".to_owned()),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_workspace_upsert(&mut self, ws: &SavedWorkspace, now_wall_ms: u64) {
        if self
            .engine
            .upsert_workspace(
                ws.id.as_ulid().to_string(),
                SyncWorkspace::from_saved_workspace(ws),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    #[allow(dead_code)]
    pub fn record_workspace_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        if self
            .engine
            .delete_entity(
                SyncCategory::Workspaces,
                canonical_entity_id(entity_id),
                Some("user_deleted".to_owned()),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_pin_upsert(&mut self, pin: &SavedPin, now_wall_ms: u64) {
        if self
            .engine
            .upsert_pin(
                pin.id.as_ulid().to_string(),
                SyncPin::from_saved_pin(pin),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_global_pin_upsert(&mut self, pin: &SavedGlobalPin, now_wall_ms: u64) {
        if self
            .engine
            .upsert_pin(
                pin.id.as_ulid().to_string(),
                SyncPin::from_saved_global_pin(pin),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    #[allow(dead_code)]
    pub fn record_pin_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        if self
            .engine
            .delete_entity(
                SyncCategory::PinsAndFolders,
                canonical_entity_id(entity_id),
                Some("user_deleted".to_owned()),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_folder_upsert(&mut self, folder: &SavedFolder, now_wall_ms: u64) {
        if self
            .engine
            .upsert_folder(
                folder.id.as_ulid().to_string(),
                SyncFolder::from_saved_folder(folder),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    #[allow(dead_code)]
    pub fn record_folder_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        if self
            .engine
            .delete_entity(
                SyncCategory::PinsAndFolders,
                canonical_entity_id(entity_id),
                Some("user_deleted".to_owned()),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_reading_item_upsert(
        &mut self,
        rec: &ReadingItemRecord,
        body_markdown: Option<String>,
        now_wall_ms: u64,
    ) {
        if self
            .engine
            .upsert_reading_item(
                rec.id.to_string(),
                SyncReadingItem::from_record(rec, body_markdown, None),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn record_reading_item_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        if self
            .engine
            .delete_entity(
                SyncCategory::ReadingList,
                entity_id,
                Some("user_deleted".to_owned()),
                now_wall_ms,
            )
            .is_ok()
        {
            self.save_pending();
        }
    }

    pub fn track_library(&mut self, store: &Store) {
        let active = self.engine.config().mode == SyncMode::Folder
            && !self.engine.config().folder.encrypt
            && self.local_state_dir.is_some();
        let allows = |cat| active && self.engine.filter().allows_category(cat);
        if let Err(e) = store.track_library_changes(
            allows(SyncCategory::Bookmarks),
            allows(SyncCategory::ReadingList),
        ) {
            self.last_error = Some(format!("Cannot journal library edits. {e}"));
        }
    }

    /// Recover changes missed by UI notifications (including a crash between
    /// SQLite commit and log append). Never infer a deletion from a missing row.
    fn journal_library(&mut self, store: &mut Store, now: u64) -> Result<(), SyncError> {
        if self.engine.config().mode != SyncMode::Folder
            || self.engine.config().folder.encrypt
            || self.local_state_dir.is_none()
        {
            return Ok(());
        }
        let mut queued = Vec::new();
        for (reading, cat) in [
            (false, SyncCategory::Bookmarks),
            (true, SyncCategory::ReadingList),
        ] {
            if !self.engine.filter().allows_category(cat) {
                continue;
            }
            let changes = store.pending_library_changes(reading)?;
            if changes.is_empty() {
                continue;
            }
            let mut rows = std::collections::BTreeMap::new();
            if reading {
                for rec in store.list_reading_items()? {
                    rows.insert(
                        rec.id,
                        (
                            rec.hlc_ts.to_canonical_string(),
                            SyncPayload::UpsertReadingItem(SyncReadingItem::from_record(
                                &rec, None, None,
                            )),
                        ),
                    );
                }
            } else {
                for rec in store.list_bookmarks()? {
                    rows.insert(
                        rec.id,
                        (
                            rec.hlc_ts.to_canonical_string(),
                            SyncPayload::UpsertBookmark(SyncBookmark::from_record(&rec)),
                        ),
                    );
                }
            }
            for (id, revision, deleted) in changes {
                let payload = if deleted {
                    SyncPayload::Tombstone {
                        reason: Some("user_deleted".into()),
                    }
                } else {
                    let Some((_, mut payload)) =
                        rows.remove(&id).filter(|(stamp, _)| stamp == &revision)
                    else {
                        return Err(SyncError::InvalidOp(
                            "Library changed during sync. Retry sync".into(),
                        ));
                    };
                    if let SyncPayload::UpsertReadingItem(item) = &mut payload {
                        item.body_markdown =
                            store.get_reading_item_body(id)?.filter(|s| !s.is_empty());
                    }
                    payload
                };
                queued.push((cat, id, revision, payload));
            }
        }
        if queued.is_empty() {
            return Ok(());
        }
        let mut ack = Vec::with_capacity(queued.len());
        // One filesystem write for the entire import. A retry or a notification
        // already recorded by the shell must not allocate another sequence.
        let pending: std::collections::BTreeMap<_, _> = self
            .engine
            .local_ops()
            .iter()
            .filter(|op| op.seq > self.exported_seq)
            .map(|op| ((op.category, op.entity_id.clone()), op.payload.clone()))
            .collect();
        for (cat, id, revision, payload) in queued {
            let key = id.to_string();
            if pending.get(&(cat, key.clone())) != Some(&payload) {
                self.engine.emit_op(cat, key, payload, now)?;
            }
            ack.push((cat == SyncCategory::ReadingList, id, revision));
        }
        self.persist_local_device_state()?;
        store.acknowledge_library_changes(&ack)?;
        Ok(())
    }

    /// Seed any live Tier-A records from SQLite `Store` that are not yet tracked in the
    /// CRDT state (avoiding duplicate ops on repeated sync cycles and preserving
    /// Reading List Markdown body content from `reading_fts` / mirrored files).
    fn seed_missing_from_store(&mut self, store: &Store, now_wall_ms: u64) {
        if let Ok(bookmarks) = store.list_bookmarks() {
            for bm in &bookmarks {
                let key = EntityKey::new(SyncCategory::Bookmarks, bm.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_bookmark_upsert(bm, now_wall_ms);
                }
            }
        }
        if let Ok(reading) = store.list_reading_items() {
            for item in &reading {
                let key = EntityKey::new(SyncCategory::ReadingList, item.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    let body = store
                        .get_reading_item_body(item.id)
                        .ok()
                        .flatten()
                        .filter(|b| !b.is_empty())
                        .or_else(|| self.read_fallback_reading_body(&item.file_path));
                    self.record_reading_item_upsert(item, body, now_wall_ms);
                }
            }
        }
        if let Ok(snap) = store.load_session_snapshot() {
            for ws in &snap.workspaces {
                let key = EntityKey::new(SyncCategory::Workspaces, ws.id.as_ulid().to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_workspace_upsert(ws, now_wall_ms);
                }
            }
            for folder in &snap.folders {
                let key = EntityKey::new(
                    SyncCategory::PinsAndFolders,
                    folder.id.as_ulid().to_string(),
                );
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_folder_upsert(folder, now_wall_ms);
                }
            }
            for pin in &snap.pins {
                let key =
                    EntityKey::new(SyncCategory::PinsAndFolders, pin.id.as_ulid().to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_pin_upsert(pin, now_wall_ms);
                }
            }
            for gpin in &snap.global_pins {
                let key =
                    EntityKey::new(SyncCategory::PinsAndFolders, gpin.id.as_ulid().to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_global_pin_upsert(gpin, now_wall_ms);
                }
            }
        }
    }

    fn read_fallback_reading_body(&self, file_path: &str) -> Option<String> {
        let p = Path::new(file_path);
        if p.is_absolute()
            && p.is_file()
            && let Ok(text) = fs::read_to_string(p)
            && !text.is_empty()
        {
            return Some(text);
        }
        let file_name = p.file_name().and_then(|n| n.to_str())?;
        let mirrored = self.folder_dir.join("reading-list").join(file_name);
        if mirrored.is_file()
            && let Ok(text) = fs::read_to_string(&mirrored)
            && !text.is_empty()
        {
            return Some(text);
        }
        None
    }

    /// Execute an immediate local-folder CRDT sync cycle (pull remote peers -> seed any
    /// genuinely untracked local Tier-A rows -> push local shard -> deterministic HLC merge ->
    /// persist converged Tier-A records into SQLite [`Store`]).
    ///
    /// When `sync.mode == Off`, performs a manual local folder flush only when `allow_when_off`
    /// is true (explicit user "Sync now" click); automatic ticks stay strictly silent when `Off`.
    pub fn sync_now(
        &mut self,
        mut store: Option<&mut Store>,
        now_wall_ms: u64,
        allow_when_off: bool,
    ) -> Result<FolderSyncReport, SyncError> {
        let was_off = !self.engine.filter().is_sync_active();
        if was_off && !allow_when_off {
            return Ok(FolderSyncReport::default());
        }

        if self.engine.config().folder.encrypt
            || !matches!(self.engine.config().mode, SyncMode::Off | SyncMode::Folder)
        {
            return Err(SyncError::InvalidOp(
                "This transport is unavailable. No folder data was written".into(),
            ));
        }
        if self.engine.local_ops().iter().any(|op| {
            op.seq > self.exported_seq && !self.engine.filter().allows_category(op.category)
        }) {
            return Err(SyncError::InvalidOp(
                "Pending changes include a disabled sync category".into(),
            ));
        }
        let transport = FolderTransport::open(&self.folder_dir, self.engine.device_id().clone())?;
        let disk_max = transport.local_shard_max_seq()?;
        self.engine.advance_local_sequence_to(disk_max);

        if let Some(st) = store.as_deref_mut() {
            self.journal_library(st, now_wall_ms)?;
        }

        // Pull remote peer shards BEFORE seeding from SQLite so restarted devices
        // never overwrite newer remote edits or deletions with stale local store rows.
        let mut pre_applied = 0usize;
        if let Some(st) = store.as_deref() {
            let (remote_ops, _) = transport.read_remote_shard_ops()?;
            let pre_summary = self.engine.apply_remote_ops(&remote_ops, now_wall_ms)?;
            pre_applied = pre_summary.applied;
            self.seed_missing_from_store(st, now_wall_ms);
        }

        let mut report = if was_off {
            // Explicit user-triggered sync while config.sync.mode == Off: append local shard
            // and scan remote peer shards safely without enabling automatic background polling.
            let ops_appended = transport.append_local_ops(self.engine.local_ops())?;
            let (remote_ops, shards_scanned) = transport.read_remote_shard_ops()?;
            let summary = self.engine.apply_remote_ops(&remote_ops, now_wall_ms)?;
            let reading_list_files_written = if self
                .engine
                .filter()
                .allows_category(SyncCategory::ReadingList)
            {
                transport.mirror_reading_list(self.engine.state())?
            } else {
                0
            };
            let _ = transport
                .write_local_cursor(&self.engine.state().device_watermarks, now_wall_ms)?;
            FolderSyncReport {
                ops_appended,
                ops_read: summary.applied,
                shards_scanned,
                reading_list_files_written,
            }
        } else {
            self.engine.sync_folder(&transport, now_wall_ms)?
        };
        report.ops_read += pre_applied;
        self.exported_seq = transport.local_shard_max_seq()?;
        self.persist_local_device_state()?;

        if let Some(store) = store
            && let Err(err) = self.engine.persist_to_store(store)
        {
            self.last_error = Some(err.to_string());
            return Err(err);
        }

        self.last_synced_ms = Some(now_wall_ms);
        self.last_error = None;
        self.last_summary = Some(format!(
            "+{} pushed · {} merged · {} shard{}",
            report.ops_appended,
            report.ops_read,
            report.shards_scanned,
            if report.shards_scanned == 1 { "" } else { "s" }
        ));
        Ok(report)
    }

    /// Export a verified plaintext or passphrase-encrypted [`SyncBundle`] to `path`.
    pub fn export_bundle_to_path(
        &self,
        path: &Path,
        passphrase: Option<&str>,
        now_wall_ms: u64,
    ) -> Result<usize, SyncError> {
        let bundle_id = format!("bundle-{}-{now_wall_ms}", self.engine.device_id());
        let bundle = self.engine.build_bundle(bundle_id, now_wall_ms)?;
        let count = bundle.ops.len();
        export_bundle(path, &bundle, passphrase)?;
        Ok(count)
    }

    /// Import and CRDT-merge a [`SyncBundle`] from `path`, persisting into SQLite [`Store`].
    pub fn import_bundle_from_path(
        &mut self,
        path: &Path,
        passphrase: Option<&str>,
        store: Option<&mut Store>,
        now_wall_ms: u64,
    ) -> Result<usize, SyncError> {
        let bundle = import_bundle(path, passphrase)?;
        let mut store = store;
        if let Some(st) = store.as_deref_mut() {
            self.journal_library(st, now_wall_ms)?;
        }
        let summary = self.engine.import_bundle_ops(&bundle, now_wall_ms)?;
        if let Some(store) = store {
            let _ = self.engine.persist_to_store(store)?;
        }
        self.last_synced_ms = Some(now_wall_ms);
        self.last_error = None;
        self.last_summary = Some(format!("Imported {} ops from bundle", summary.applied));
        Ok(summary.applied)
    }
}

fn canonical_entity_id(entity_id: &str) -> &str {
    if let Some((_, suffix)) = entity_id.rsplit_once('_')
        && omasium_core::Ulid::from_str_checked(suffix).is_ok()
    {
        return suffix;
    }
    entity_id
}

fn resolve_sync_folder(config: &SyncConfig, data_dir: &Path) -> PathBuf {
    let raw = config.folder.path.trim();
    if !raw.is_empty() {
        if let Some(stripped) = raw.strip_prefix("~/")
            && let Some(home) = std::env::var_os("HOME")
        {
            return PathBuf::from(home).join(stripped);
        }
        return PathBuf::from(raw);
    }
    data_dir.join("sync")
}

fn load_or_create_local_device_state(
    local_state_dir: &Path,
) -> Result<(LocalSyncDeviceState, bool), SyncError> {
    let state_path = local_state_dir.join(LOCAL_DEVICE_STATE_FILENAME);
    match fs::read(&state_path) {
        Ok(bytes) => return Ok((serde_json::from_slice(&bytes)?, true)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }

    fs::create_dir_all(local_state_dir)?;
    let device_id = generate_unique_device_id()?;
    let state = LocalSyncDeviceState {
        schema_version: SYNC_SCHEMA_VERSION,
        device_id,
        last_local_seq: 0,
        pending: Vec::new(),
        destination: None,
    };
    save_local_device_state_atomic(local_state_dir, &state)?;
    Ok((state, false))
}

fn save_local_device_state_atomic(
    local_state_dir: &Path,
    state: &LocalSyncDeviceState,
) -> Result<(), SyncError> {
    fs::create_dir_all(local_state_dir)?;
    let target = local_state_dir.join(LOCAL_DEVICE_STATE_FILENAME);
    let bytes = serde_json::to_vec_pretty(state)?;
    let pid = std::process::id();
    let seq = STATE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = local_state_dir.join(format!(".{LOCAL_DEVICE_STATE_FILENAME}.tmp.{pid}.{seq}"));
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, &target)?;
    fs::File::open(local_state_dir)?.sync_all()?;
    Ok(())
}

fn generate_unique_device_id() -> Result<DeviceId, SyncError> {
    let host = fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "omarchy".to_owned());
    let clean_host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect();
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = DEVICE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(now_nanos);
    hasher.write_u32(std::process::id());
    hasher.write_u64(seq);
    let entropy = hasher.finish();
    let raw = format!(
        "{}-{:016x}",
        if clean_host.is_empty() {
            "omarchy"
        } else {
            &clean_host
        },
        entropy
    );
    DeviceId::new(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{
        DesktopMapping, FolderId, FolderKind, PinId, ProfileId, ProjectLink, Ulid, WorkspaceId,
    };
    use omasium_store::snapshot::SavedScope;
    use omasium_store::{HlcTimestamp, ReadingStatus};

    #[test]
    fn live_sync_manager_pushes_merges_and_persists_two_devices_over_folder_transport() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_dir = tmp.path().join("shared-sync");
        let cfg = SyncConfig {
            mode: SyncMode::Folder,
            folder: omasium_config::SyncFolderConfig {
                path: sync_dir.display().to_string(),
                encrypt: false,
            },
            ..SyncConfig::default()
        };

        let mut dev_a =
            LiveSyncManager::open_with_local_state_dir(cfg.clone(), tmp.path().join("state-a"))
                .unwrap();
        let mut dev_b =
            LiveSyncManager::open_with_local_state_dir(cfg.clone(), tmp.path().join("state-b"))
                .unwrap();
        assert_ne!(
            dev_a.snapshot().device_id,
            dev_b.snapshot().device_id,
            "two devices sharing a sync folder must have distinct machine-local device IDs"
        );
        assert!(
            !sync_dir.join("device_id").exists() && !sync_dir.join("sync-device.json").exists(),
            "device identity must never be persisted inside the shared sync folder"
        );

        let bm = BookmarkRecord {
            id: Ulid::from_u128(101),
            profile_id: ProfileId::from_ulid(Ulid::from_u128(1)),
            url: "https://omarchy.org/docs".to_owned(),
            canonical_url: "https://omarchy.org/docs".to_owned(),
            title: "Omarchy Docs".to_owned(),
            path_tags: "dev/linux".to_owned(),
            sort_key: "a0".to_owned(),
            created_at_ms: 1_700_000_000_000,
            hlc_ts: HlcTimestamp::new(1_700_000_000_000, 0, "dev-a").unwrap(),
            deleted_at: None,
        };
        dev_a.record_bookmark_upsert(&bm, 1_700_000_000_100);
        drop(dev_a);
        let mut dev_a =
            LiveSyncManager::open_with_local_state_dir(cfg.clone(), tmp.path().join("state-a"))
                .unwrap();
        assert_eq!(
            dev_a.engine.local_ops().len(),
            1,
            "unexported edit must survive restart"
        );
        let rep_a = dev_a.sync_now(None, 1_700_000_000_200, false).unwrap();
        assert_eq!(rep_a.ops_appended, 1);
        assert!(
            load_or_create_local_device_state(&tmp.path().join("state-a"))
                .unwrap()
                .0
                .pending
                .is_empty()
        );

        let mut store_b = Store::open_in_memory("dev-b").unwrap();
        let rep_b = dev_b
            .sync_now(Some(&mut store_b), 1_700_000_000_300, false)
            .unwrap();
        assert_eq!(rep_b.ops_read, 1);
        assert_eq!(dev_b.snapshot().live_entities, 1);

        let saved = store_b.list_bookmarks().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].title, "Omarchy Docs");

        // Bundle export & import round-trip
        let bundle_path = tmp.path().join("delta.omasium-sync");
        let exported = dev_a
            .export_bundle_to_path(&bundle_path, Some("correct-horse"), 1_700_000_000_400)
            .unwrap();
        assert_eq!(exported, 1);
        let mut dev_c = LiveSyncManager::ephemeral(cfg, tmp.path().join("c-sync"));
        let imported = dev_c
            .import_bundle_from_path(&bundle_path, Some("correct-horse"), None, 1_700_000_000_500)
            .unwrap();
        assert_eq!(imported, 1);
        assert_eq!(dev_c.snapshot().live_entities, 1);
    }

    #[test]
    fn library_commit_survives_crash_and_remote_failure_without_echo() {
        let home = tempfile::tempdir().unwrap();
        let db_path = home.path().join("b.sqlite");
        let cfg = SyncConfig {
            mode: SyncMode::Folder,
            folder: omasium_config::SyncFolderConfig {
                path: home.path().join("shared").display().to_string(),
                encrypt: false,
            },
            ..SyncConfig::default()
        };
        let open = |name| LiveSyncManager::open(cfg.clone(), &home.path().join(name)).unwrap();
        let mut a = open("machine-a");
        let mut b = open("machine-b");
        let mut db_a = Store::open_in_memory("a").unwrap();
        let mut db_b = Store::open(&db_path, "b").unwrap();
        a.track_library(&db_a);
        b.track_library(&db_b);
        let id = Ulid::from_u128(101);
        let bookmark = BookmarkRecord {
            id,
            profile_id: ProfileId::from_ulid(Ulid::from_u128(11)),
            url: "https://example.org/".into(),
            canonical_url: "https://example.org/".into(),
            title: "Initial".into(),
            path_tags: "dev".into(),
            sort_key: "a".into(),
            created_at_ms: 100,
            hlc_ts: db_a.next_hlc(100),
            deleted_at: None,
        };
        a.record_bookmark_upsert(&bookmark, 100);
        a.sync_now(Some(&mut db_a), 110, false).unwrap();
        b.sync_now(Some(&mut db_b), 120, false).unwrap();
        assert!(db_b.pending_library_changes(false).unwrap().is_empty());

        let mut edited = db_b.list_bookmarks().unwrap().remove(0);
        edited.title = "Edited while offline".into();
        edited.path_tags = "moved".into();
        edited.hlc_ts = db_b.next_hlc(130);
        db_b.upsert_bookmark_batch(&[edited]).unwrap();
        let body = "# Offline article";
        let article = ReadingItemRecord {
            id: Ulid::from_u128(202),
            url: "https://example.org/article".into(),
            canonical_url: "https://example.org/article".into(),
            title: "Offline".into(),
            site: "example.org".into(),
            author: None,
            file_path: "offline.md".into(),
            content_sha256: omasium_sync::sha256_hex(body.as_bytes()),
            status: ReadingStatus::Unread,
            scroll_pct: 0.0,
            word_count: 2,
            tags: vec![],
            saved_at_ms: 131,
            hlc_ts: db_b.next_hlc(131),
            deleted_at: None,
        };
        db_b.upsert_reading_item(&article, body).unwrap();
        drop((b, db_b));
        let mut b = open("machine-b");
        let mut db_b = Store::open(&db_path, "b").unwrap();
        b.track_library(&db_b);
        assert_eq!(
            b.sync_now(Some(&mut db_b), 140, false)
                .unwrap()
                .ops_appended,
            2
        );
        // Failing late in the incoming batch must also roll back the bookmark
        // edited earlier in the transaction, including all index changes.
        db_a.connection()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_insert BEFORE INSERT ON reading_list
            BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        assert!(a.sync_now(Some(&mut db_a), 150, false).is_err());
        assert_eq!(db_a.list_bookmarks().unwrap()[0].title, "Initial");
        assert_eq!(db_a.get_reading_item_body(article.id).unwrap(), None);
        db_a.connection()
            .execute_batch("DROP TRIGGER fail_insert;")
            .unwrap();
        a.sync_now(Some(&mut db_a), 160, false).unwrap();
        assert_eq!(db_a.list_bookmarks().unwrap()[0].path_tags, "moved");
        assert_eq!(
            db_a.get_reading_item_body(article.id).unwrap().as_deref(),
            Some(body)
        );
        assert!(db_a.pending_library_changes(false).unwrap().is_empty());
        assert!(db_a.pending_library_changes(true).unwrap().is_empty());
        assert_eq!(
            a.sync_now(Some(&mut db_a), 170, false)
                .unwrap()
                .ops_appended,
            0
        );
        db_b.soft_delete_bookmark(id, 180).unwrap();
        db_b.soft_delete_reading_item(article.id, 181).unwrap();
        drop((b, db_b));
        let mut b = open("machine-b");
        let mut db_b = Store::open(&db_path, "b").unwrap();
        b.track_library(&db_b);
        assert_eq!(
            b.sync_now(Some(&mut db_b), 190, false)
                .unwrap()
                .ops_appended,
            2
        );
        a.sync_now(Some(&mut db_a), 200, false).unwrap();
        assert!(db_a.list_bookmarks().unwrap().is_empty());
        assert_eq!(db_a.get_reading_item_body(article.id).unwrap(), None);
        assert_eq!(
            a.sync_now(Some(&mut db_a), 210, false)
                .unwrap()
                .ops_appended,
            0
        );
    }

    #[test]
    fn two_device_restart_edit_delete_restart_converges_identically() {
        let tmp = tempfile::tempdir().unwrap();
        let shared_sync = tmp.path().join("shared-sync");
        let state_a = tmp.path().join("machine-a-xdg-data");
        let state_b = tmp.path().join("machine-b-xdg-data");
        let db_a_path = tmp.path().join("store-a.sqlite");
        let db_b_path = tmp.path().join("store-b.sqlite");

        let cfg_a = SyncConfig {
            mode: SyncMode::Folder,
            device_name: Some("laptop-a".to_owned()),
            folder: omasium_config::SyncFolderConfig {
                path: shared_sync.display().to_string(),
                encrypt: false,
            },
            ..SyncConfig::default()
        };
        let cfg_b = SyncConfig {
            mode: SyncMode::Folder,
            device_name: Some("desktop-b".to_owned()),
            folder: omasium_config::SyncFolderConfig {
                path: shared_sync.display().to_string(),
                encrypt: false,
            },
            ..SyncConfig::default()
        };

        let profile_id = ProfileId::from_ulid(Ulid::from_u128(10));
        let ws1_id = WorkspaceId::from_ulid(Ulid::from_u128(20));
        let ws2_id = WorkspaceId::from_ulid(Ulid::from_u128(21));
        let folder1_id = FolderId::from_ulid(Ulid::from_u128(30));
        let folder2_id = FolderId::from_ulid(Ulid::from_u128(31));
        let pin1_id = PinId::from_ulid(Ulid::from_u128(40));
        let pin2_id = PinId::from_ulid(Ulid::from_u128(41));
        let pin3_id = PinId::from_ulid(Ulid::from_u128(42));
        let gpin1_id = PinId::from_ulid(Ulid::from_u128(50));
        let gpin2_id = PinId::from_ulid(Ulid::from_u128(51));
        let bm1_id = Ulid::from_u128(101);
        let bm2_id = Ulid::from_u128(102);
        let bm3_id = Ulid::from_u128(103);
        let rl1_id = Ulid::from_u128(201);
        let rl2_id = Ulid::from_u128(202);

        let rl1_body = "# CRDT Convergence Deep Dive\n\nThis article proves quantum_crdt_durability survives restarts and metadata-only sync updates.\n";
        let rl2_body = "# Ephemeral Reading Item\n\nScheduled for deletion after restart.\n";

        let dev_a_id: String;
        let dev_b_id: String;
        let seq_a_before_restart: u64;

        // ---------------------------------------------------------------------
        // Phase 1: Initial creation on Device A (including direct SQLite seeding
        // of reading-list items with FTS5 Markdown bodies) -> Sync A -> Sync B.
        // ---------------------------------------------------------------------
        {
            let mut dev_a =
                LiveSyncManager::open_with_local_state_dir(cfg_a.clone(), state_a.clone()).unwrap();
            let mut dev_b =
                LiveSyncManager::open_with_local_state_dir(cfg_b.clone(), state_b.clone()).unwrap();

            dev_a_id = dev_a.snapshot().device_id;
            dev_b_id = dev_b.snapshot().device_id;
            assert_ne!(
                dev_a_id, dev_b_id,
                "Device A and Device B MUST have distinct writer device_ids"
            );
            assert_eq!(
                dev_a.local_state_file_path(),
                Some(state_a.join(LOCAL_DEVICE_STATE_FILENAME))
            );
            assert_eq!(
                dev_b.local_state_file_path(),
                Some(state_b.join(LOCAL_DEVICE_STATE_FILENAME))
            );
            assert!(
                state_a.join(LOCAL_DEVICE_STATE_FILENAME).is_file(),
                "Device A identity must be stored in machine-local state dir"
            );
            assert!(
                state_b.join(LOCAL_DEVICE_STATE_FILENAME).is_file(),
                "Device B identity must be stored in machine-local state dir"
            );
            assert!(
                !shared_sync.join("device_id").exists()
                    && !shared_sync.join(LOCAL_DEVICE_STATE_FILENAME).exists(),
                "shared sync folder must NEVER store device_id or sync-device.json"
            );

            let mut store_a = Store::open(&db_a_path, &dev_a_id).unwrap();
            let mut store_b = Store::open(&db_b_path, &dev_b_id).unwrap();

            // Seed reading-list items directly into store_a WITH Markdown bodies to prove
            // `seed_missing_from_store` carries Markdown bodies into sync ops!
            let rl1_rec = ReadingItemRecord {
                id: rl1_id,
                url: "https://omarchy.org/crdt".to_owned(),
                canonical_url: "https://omarchy.org/crdt".to_owned(),
                title: "CRDT Convergence".to_owned(),
                site: "omarchy.org".to_owned(),
                author: Some("Astra".to_owned()),
                file_path: "crdt-convergence.md".to_owned(),
                content_sha256: omasium_sync::sha256_hex(rl1_body.as_bytes()),
                status: ReadingStatus::Unread,
                scroll_pct: 0.0,
                word_count: 16,
                tags: vec!["sync".to_owned(), "crdt".to_owned()],
                saved_at_ms: 1_700_000_000_010,
                hlc_ts: HlcTimestamp::new(1_700_000_000_010, 0, &dev_a_id).unwrap(),
                deleted_at: None,
            };
            let rl2_rec = ReadingItemRecord {
                id: rl2_id,
                url: "https://omarchy.org/temp".to_owned(),
                canonical_url: "https://omarchy.org/temp".to_owned(),
                title: "Temporary Note".to_owned(),
                site: "omarchy.org".to_owned(),
                author: None,
                file_path: "temp-note.md".to_owned(),
                content_sha256: omasium_sync::sha256_hex(rl2_body.as_bytes()),
                status: ReadingStatus::Unread,
                scroll_pct: 0.0,
                word_count: 10,
                tags: vec!["temp".to_owned()],
                saved_at_ms: 1_700_000_000_020,
                hlc_ts: HlcTimestamp::new(1_700_000_000_020, 0, &dev_a_id).unwrap(),
                deleted_at: None,
            };
            store_a.upsert_reading_item(&rl1_rec, rl1_body).unwrap();
            store_a.upsert_reading_item(&rl2_rec, rl2_body).unwrap();

            // Record bookmarks, workspaces, nested folders, workspace pins, and global pin on A.
            let bm1 = BookmarkRecord {
                id: bm1_id,
                profile_id,
                url: "https://omarchy.org/".to_owned(),
                canonical_url: "https://omarchy.org/".to_owned(),
                title: "Omarchy Home".to_owned(),
                path_tags: "os/linux".to_owned(),
                sort_key: "000001".to_owned(),
                created_at_ms: 1_700_000_000_030,
                hlc_ts: HlcTimestamp::new(1_700_000_000_030, 0, &dev_a_id).unwrap(),
                deleted_at: None,
            };
            let bm2 = BookmarkRecord {
                id: bm2_id,
                profile_id,
                url: "https://obsolete.example/".to_owned(),
                canonical_url: "https://obsolete.example/".to_owned(),
                title: "Obsolete Link".to_owned(),
                path_tags: "temp".to_owned(),
                sort_key: "000002".to_owned(),
                created_at_ms: 1_700_000_000_040,
                hlc_ts: HlcTimestamp::new(1_700_000_000_040, 0, &dev_a_id).unwrap(),
                deleted_at: None,
            };
            dev_a.record_bookmark_upsert(&bm1, 1_700_000_000_030);
            dev_a.record_bookmark_upsert(&bm2, 1_700_000_000_040);

            let ws1 = SavedWorkspace {
                id: ws1_id,
                name: "Engineering".to_owned(),
                icon: Some("code".to_owned()),
                assigned_profile_id: Some(profile_id),
                project_link: Some(ProjectLink {
                    git_repo: Some("https://github.com/omacom/omasium".to_owned()),
                    t3_project: None,
                    dev_machine: Some("devbox".to_owned()),
                }),
                desktop_mapping: Some(DesktopMapping {
                    display: Some("eDP-1".to_owned()),
                    slot: Some(2),
                }),
                cleanup_override: None,
                sort_key: "000001".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_050, 0, &dev_a_id).unwrap(),
            };
            let ws2 = SavedWorkspace {
                id: ws2_id,
                name: "Scratchpad".to_owned(),
                icon: None,
                assigned_profile_id: Some(profile_id),
                project_link: None,
                desktop_mapping: None,
                cleanup_override: None,
                sort_key: "000002".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_060, 0, &dev_a_id).unwrap(),
            };
            dev_a.record_workspace_upsert(&ws1, 1_700_000_000_050);
            dev_a.record_workspace_upsert(&ws2, 1_700_000_000_060);

            let folder1 = SavedFolder {
                id: folder1_id,
                scope: SavedScope::Workspace(ws1_id),
                parent_folder_id: None,
                title: "References".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: false,
                sort_key: "000001".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_070, 0, &dev_a_id).unwrap(),
            };
            let folder2 = SavedFolder {
                id: folder2_id,
                scope: SavedScope::Workspace(ws1_id),
                parent_folder_id: Some(folder1_id),
                title: "Nested Guides".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: true,
                sort_key: "000002".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_080, 0, &dev_a_id).unwrap(),
            };
            dev_a.record_folder_upsert(&folder1, 1_700_000_000_070);
            dev_a.record_folder_upsert(&folder2, 1_700_000_000_080);

            let pin1 = SavedPin {
                id: pin1_id,
                scope: SavedScope::Workspace(ws1_id),
                folder_id: Some(folder2_id),
                profile_id,
                title: "Rust Docs".to_owned(),
                home_url: "https://doc.rust-lang.org/".to_owned(),
                current_url: "https://doc.rust-lang.org/std/".to_owned(),
                tab_id: None,
                sort_key: "000001".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_090, 0, &dev_a_id).unwrap(),
            };
            let pin2 = SavedPin {
                id: pin2_id,
                scope: SavedScope::Workspace(ws1_id),
                folder_id: None,
                profile_id,
                title: "Temp Pin".to_owned(),
                home_url: "https://temp.example/".to_owned(),
                current_url: "https://temp.example/".to_owned(),
                tab_id: None,
                sort_key: "000002".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_095, 0, &dev_a_id).unwrap(),
            };
            let gpin1 = SavedGlobalPin {
                id: gpin1_id,
                profile_id,
                title: "Calendar".to_owned(),
                home_url: "https://calendar.example/".to_owned(),
                current_url: "https://calendar.example/week".to_owned(),
                tab_id: None,
                sort_key: "000001".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_000_100, 0, &dev_a_id).unwrap(),
            };
            dev_a.record_pin_upsert(&pin1, 1_700_000_000_090);
            dev_a.record_pin_upsert(&pin2, 1_700_000_000_095);
            dev_a.record_global_pin_upsert(&gpin1, 1_700_000_000_100);

            let rep_a = dev_a
                .sync_now(Some(&mut store_a), 1_700_000_000_200, false)
                .unwrap();
            assert_eq!(rep_a.ops_appended, 11);
            assert_eq!(
                rep_a.ops_read, 0,
                "local ops must not be re-applied as remote"
            );
            seq_a_before_restart = dev_a.snapshot().local_seq;
            assert_eq!(seq_a_before_restart, 11);

            let rep_b = dev_b
                .sync_now(Some(&mut store_b), 1_700_000_000_300, false)
                .unwrap();
            assert_eq!(rep_b.ops_read, 11);
            assert_eq!(rep_b.ops_appended, 0);

            // Verify Device B materialized EVERYTHING into SQLite, including FTS5 Markdown body!
            assert_eq!(store_b.list_bookmarks().unwrap().len(), 2);
            assert_eq!(store_b.list_reading_items().unwrap().len(), 2);
            assert_eq!(
                store_b
                    .search_reading_list("quantum_crdt_durability", 10)
                    .unwrap()
                    .len(),
                1
            );
            let snap_b = store_b.load_session_snapshot().unwrap();
            assert_eq!(snap_b.workspaces.len(), 2);
            assert_eq!(snap_b.folders.len(), 2);
            assert_eq!(snap_b.pins.len(), 2);
            assert_eq!(snap_b.global_pins.len(), 1);
            // Device-local Hyprland desktop_mapping from A must NOT leak onto B!
            let ws1_on_b = snap_b.workspaces.iter().find(|w| w.id == ws1_id).unwrap();
            assert_eq!(ws1_on_b.desktop_mapping, None);
            assert_eq!(ws1_on_b.icon.as_deref(), Some("code"));
        }

        // ---------------------------------------------------------------------
        // Phase 2: FULL RESTART of BOTH devices -> config reload -> concurrent
        // post-restart edits & deletes on BOTH devices -> sync convergence!
        // ---------------------------------------------------------------------
        let seq_a_after_restart_edits: u64;
        let seq_b_after_restart_edits: u64;
        {
            let mut dev_a =
                LiveSyncManager::open_with_local_state_dir(cfg_a.clone(), state_a.clone()).unwrap();
            let mut dev_b =
                LiveSyncManager::open_with_local_state_dir(cfg_b.clone(), state_b.clone()).unwrap();

            assert_eq!(dev_a.snapshot().device_id, dev_a_id);
            assert_eq!(dev_b.snapshot().device_id, dev_b_id);
            assert_eq!(
                dev_a.snapshot().local_seq,
                seq_a_before_restart,
                "Device A must restore its monotonic local_seq across full restart"
            );

            // Config hot-reload must preserve local_seq and never replay local ops as remote.
            let mut reloaded_cfg_a = cfg_a.clone();
            reloaded_cfg_a.device_name = Some("laptop-a-reloaded".to_owned());
            dev_a.reload_config(reloaded_cfg_a, &state_a);
            assert_eq!(dev_a.snapshot().local_seq, seq_a_before_restart);
            assert_eq!(dev_a.snapshot().device_name, "laptop-a-reloaded");

            let mut store_a = Store::open(&db_a_path, &dev_a_id).unwrap();
            let mut store_b = Store::open(&db_b_path, &dev_b_id).unwrap();

            // Post-restart mutations on Device A (edit bookmark 1 + delete bm2, ws2, pin2, rl2).
            let bm1_edited = BookmarkRecord {
                id: bm1_id,
                profile_id,
                url: "https://omarchy.org/".to_owned(),
                canonical_url: "https://omarchy.org/".to_owned(),
                title: "Omarchy Home (Edited Post-Restart)".to_owned(),
                path_tags: "os/linux/arch".to_owned(),
                sort_key: "000001".to_owned(),
                created_at_ms: 1_700_000_000_030,
                hlc_ts: HlcTimestamp::new(1_700_000_001_000, 0, &dev_a_id).unwrap(),
                deleted_at: None,
            };
            dev_a.record_bookmark_upsert(&bm1_edited, 1_700_000_001_000);
            dev_a.record_bookmark_delete(&bm2_id.to_string(), 1_700_000_001_010);
            dev_a.record_workspace_delete(&ws2_id.to_string(), 1_700_000_001_020);
            dev_a.record_pin_delete(&pin2_id.to_string(), 1_700_000_001_030);
            dev_a.record_reading_item_delete(&rl2_id.to_string(), 1_700_000_001_040);

            seq_a_after_restart_edits = dev_a.snapshot().local_seq;
            assert_eq!(
                seq_a_after_restart_edits,
                seq_a_before_restart + 5,
                "post-restart edits on Device A must strictly advance sequence numbers"
            );

            // Post-restart mutations on Device B:
            // - create bm3, pin3, gpin2
            // - rename folder1 & delete folder2
            // - update rl1 metadata with empty body (must NOT wipe FTS5 Markdown body!)
            let bm3 = BookmarkRecord {
                id: bm3_id,
                profile_id,
                url: "https://rust-lang.org/".to_owned(),
                canonical_url: "https://rust-lang.org/".to_owned(),
                title: "Rust From Device B".to_owned(),
                path_tags: "lang/rust".to_owned(),
                sort_key: "000003".to_owned(),
                created_at_ms: 1_700_000_001_100,
                hlc_ts: HlcTimestamp::new(1_700_000_001_100, 0, &dev_b_id).unwrap(),
                deleted_at: None,
            };
            dev_b.record_bookmark_upsert(&bm3, 1_700_000_001_100);

            let folder1_renamed = SavedFolder {
                id: folder1_id,
                scope: SavedScope::Workspace(ws1_id),
                parent_folder_id: None,
                title: "Core References (Renamed B)".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: true,
                sort_key: "000001".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_001_110, 0, &dev_b_id).unwrap(),
            };
            dev_b.record_folder_upsert(&folder1_renamed, 1_700_000_001_110);
            dev_b.record_folder_delete(&folder2_id.to_string(), 1_700_000_001_120);

            let pin3 = SavedPin {
                id: pin3_id,
                scope: SavedScope::Workspace(ws1_id),
                folder_id: Some(folder1_id),
                profile_id,
                title: "Crates.io".to_owned(),
                home_url: "https://crates.io/".to_owned(),
                current_url: "https://crates.io/".to_owned(),
                tab_id: None,
                sort_key: "000003".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_001_130, 0, &dev_b_id).unwrap(),
            };
            let gpin2 = SavedGlobalPin {
                id: gpin2_id,
                profile_id,
                title: "GitHub".to_owned(),
                home_url: "https://github.com/".to_owned(),
                current_url: "https://github.com/notifications".to_owned(),
                tab_id: None,
                sort_key: "000002".to_owned(),
                hlc_ts: HlcTimestamp::new(1_700_000_001_140, 0, &dev_b_id).unwrap(),
            };
            dev_b.record_pin_upsert(&pin3, 1_700_000_001_130);
            dev_b.record_global_pin_upsert(&gpin2, 1_700_000_001_140);

            let rl1_meta_update = ReadingItemRecord {
                id: rl1_id,
                url: "https://omarchy.org/crdt".to_owned(),
                canonical_url: "https://omarchy.org/crdt".to_owned(),
                title: "CRDT Convergence".to_owned(),
                site: "omarchy.org".to_owned(),
                author: Some("Astra".to_owned()),
                file_path: "crdt-convergence.md".to_owned(),
                content_sha256: omasium_sync::sha256_hex(rl1_body.as_bytes()),
                status: ReadingStatus::Reading,
                scroll_pct: 0.65,
                word_count: 16,
                tags: vec!["sync".to_owned(), "crdt".to_owned(), "reading".to_owned()],
                saved_at_ms: 1_700_000_000_010,
                hlc_ts: HlcTimestamp::new(1_700_000_001_150, 0, &dev_b_id).unwrap(),
                deleted_at: None,
            };
            dev_b.record_reading_item_upsert(
                &rl1_meta_update,
                Some(String::new()),
                1_700_000_001_150,
            );

            seq_b_after_restart_edits = dev_b.snapshot().local_seq;
            assert_eq!(seq_b_after_restart_edits, 6);

            // Converge both devices through the single shared sync folder.
            let rep_a2 = dev_a
                .sync_now(Some(&mut store_a), 1_700_000_001_200, false)
                .unwrap();
            assert_eq!(
                rep_a2.ops_appended, 5,
                "all 5 post-restart Device A ops must be appended (zero dropped ops)"
            );
            let rep_b2 = dev_b
                .sync_now(Some(&mut store_b), 1_700_000_001_300, false)
                .unwrap();
            assert_eq!(
                rep_b2.ops_appended, 6,
                "all 6 post-restart Device B ops must be appended"
            );
            assert_eq!(rep_b2.ops_read, 16, "Device B pulls all 16 ops from A");

            let rep_a3 = dev_a
                .sync_now(Some(&mut store_a), 1_700_000_001_400, false)
                .unwrap();
            assert_eq!(rep_a3.ops_appended, 0);
            assert_eq!(rep_a3.ops_read, 6, "Device A pulls all 6 ops from B");
        }

        // ---------------------------------------------------------------------
        // Phase 3: SECOND FULL RESTART of BOTH devices -> no-op sync -> verify
        // bit-for-bit logical convergence across BOTH real SQLite stores!
        // ---------------------------------------------------------------------
        {
            let mut dev_a = LiveSyncManager::open_with_local_state_dir(cfg_a, state_a).unwrap();
            let mut dev_b = LiveSyncManager::open_with_local_state_dir(cfg_b, state_b).unwrap();

            assert_eq!(dev_a.snapshot().device_id, dev_a_id);
            assert_eq!(dev_b.snapshot().device_id, dev_b_id);
            assert_eq!(dev_a.snapshot().local_seq, seq_a_after_restart_edits);
            assert_eq!(dev_b.snapshot().local_seq, seq_b_after_restart_edits);

            let mut store_a = Store::open(&db_a_path, &dev_a_id).unwrap();
            let mut store_b = Store::open(&db_b_path, &dev_b_id).unwrap();

            let rep_a_final = dev_a
                .sync_now(Some(&mut store_a), 1_700_000_002_000, false)
                .unwrap();
            let rep_b_final = dev_b
                .sync_now(Some(&mut store_b), 1_700_000_002_100, false)
                .unwrap();
            assert_eq!(
                rep_a_final.ops_appended, 0,
                "second restart must not spuriously re-emit already-synced records"
            );
            assert_eq!(
                rep_b_final.ops_appended, 0,
                "second restart must not spuriously re-emit already-synced records"
            );

            // Bookmarks converged identically!
            let bms_a = store_a.list_bookmarks().unwrap();
            let bms_b = store_b.list_bookmarks().unwrap();
            assert_eq!(bms_a.len(), 2);
            assert_eq!(bms_a, bms_b);
            assert!(
                bms_a
                    .iter()
                    .any(|b| b.id == bm1_id && b.title.contains("Edited Post-Restart"))
            );
            assert!(
                bms_a
                    .iter()
                    .any(|b| b.id == bm3_id && b.title == "Rust From Device B")
            );
            assert!(!bms_a.iter().any(|b| b.id == bm2_id));

            // Reading list converged identically AND FTS5 Markdown body survived on BOTH!
            let rls_a = store_a.list_reading_items().unwrap();
            let rls_b = store_b.list_reading_items().unwrap();
            assert_eq!(rls_a.len(), 1);
            assert_eq!(rls_a, rls_b);
            assert_eq!(rls_a[0].id, rl1_id);
            assert_eq!(rls_a[0].status, ReadingStatus::Reading);
            assert_eq!(
                store_a.get_reading_item_body(rl1_id).unwrap().as_deref(),
                Some(rl1_body)
            );
            assert_eq!(
                store_b.get_reading_item_body(rl1_id).unwrap().as_deref(),
                Some(rl1_body)
            );
            assert_eq!(
                store_a
                    .search_reading_list("quantum_crdt_durability", 10)
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                store_b
                    .search_reading_list("quantum_crdt_durability", 10)
                    .unwrap()
                    .len(),
                1
            );

            // Workspaces, folders, pins, and global pins converged identically!
            let snap_a = store_a.load_session_snapshot().unwrap();
            let snap_b = store_b.load_session_snapshot().unwrap();
            assert_eq!(snap_a.workspaces, snap_b.workspaces);
            assert_eq!(snap_a.workspaces.len(), 1);
            assert_eq!(snap_a.workspaces[0].id, ws1_id);
            assert_eq!(snap_a.workspaces[0].name, "Engineering");
            assert_eq!(snap_a.workspaces[0].icon.as_deref(), Some("code"));

            assert_eq!(snap_a.folders, snap_b.folders);
            assert_eq!(snap_a.folders.len(), 1);
            assert_eq!(snap_a.folders[0].id, folder1_id);
            assert_eq!(snap_a.folders[0].title, "Core References (Renamed B)");

            assert_eq!(snap_a.pins, snap_b.pins);
            assert_eq!(snap_a.pins.len(), 2);
            assert!(snap_a.pins.iter().any(|p| p.id == pin1_id));
            assert!(snap_a.pins.iter().any(|p| p.id == pin3_id));
            assert!(!snap_a.pins.iter().any(|p| p.id == pin2_id));

            assert_eq!(snap_a.global_pins, snap_b.global_pins);
            assert_eq!(snap_a.global_pins.len(), 2);
            assert!(snap_a.global_pins.iter().any(|p| p.id == gpin1_id));
            assert!(snap_a.global_pins.iter().any(|p| p.id == gpin2_id));

            store_a.check_integrity().unwrap();
            store_b.check_integrity().unwrap();
        }
    }
}
