//! Live Multi-Device CRDT Sync Manager (`crates/omasium-sync` wired into `Shell` & `omasium-store`).
//!
//! Coordinates:
//! - Persistent per-device `DeviceId` stored in `<sync_dir>/device_id`
//! - Append-only Tier-A HLC CRDT op-log authoring (`omasium_sync::SyncEngine`) on live
//!   bookmark, workspace, pin, folder, reading-list, and shield-override mutations
//! - Strictly enforced Tier-A/B/C Trust Boundary Firewall (never syncs cookies,
//!   passwords, passkeys, active form drafts, or Private windows)
//! - Mode 1 zero-conflict Folder/Git transport (`devices/<device_id>.jsonl`,
//!   `cursors/<device_id>.json`, `reading-list/*.md`) + atomic `SyncBundle` export/import
//! - Live [`LiveSyncSnapshot`] surfaced in `Right Panel → About → System → Sync` and
//!   over `omasium-broker` (`sync.status`, `sync.now`, `sync.export`, `sync.import`).

use std::fs;
use std::path::{Path, PathBuf};

use omasium_config::{SyncConfig, SyncMode};
use omasium_store::{
    BookmarkRecord, ReadingItemRecord, SavedFolder, SavedGlobalPin, SavedPin, SavedWorkspace, Store,
};
use omasium_sync::{
    DeviceId, EntityKey, FolderSyncReport, FolderTransport, SyncBookmark, SyncCategory, SyncEngine,
    SyncError, SyncFolder, SyncPin, SyncReadingItem, SyncWorkspace, export_bundle, import_bundle,
};
use serde::{Deserialize, Serialize};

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
    last_synced_ms: Option<u64>,
    last_summary: Option<String>,
    last_error: Option<String>,
}

impl LiveSyncManager {
    /// Initialize from validated [`SyncConfig`] and data directory (e.g. `~/.local/share/omasium`).
    pub fn open(config: SyncConfig, data_dir: &Path) -> Result<Self, SyncError> {
        let folder_dir = resolve_sync_folder(&config, data_dir);
        let device_id = load_or_create_device_id(&folder_dir)?;
        let engine = SyncEngine::new(device_id, config)?;
        Ok(Self {
            engine,
            folder_dir,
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
            last_synced_ms: None,
            last_summary: None,
            last_error: None,
        }
    }

    /// Refresh configuration on hot-reload of `config.lua` without losing local op-log sequence.
    pub fn reload_config(&mut self, config: SyncConfig, data_dir: &Path) {
        self.folder_dir = resolve_sync_folder(&config, data_dir);
        let device_id = self.engine.device_id().clone();
        if let Ok(mut next) = SyncEngine::new(device_id, config) {
            let existing = self.engine.local_ops().to_vec();
            for op in &existing {
                let _ = next.apply_remote_op(op, 0);
            }
            self.engine = next;
        }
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
        let _ = self.engine.upsert_bookmark(
            rec.id.to_string(),
            SyncBookmark::from_record(rec),
            now_wall_ms,
        );
    }

    pub fn record_bookmark_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        let _ = self.engine.delete_entity(
            SyncCategory::Bookmarks,
            entity_id,
            Some("user_deleted".to_owned()),
            now_wall_ms,
        );
    }

    pub fn record_workspace_upsert(&mut self, ws: &SavedWorkspace, now_wall_ms: u64) {
        let _ = self.engine.upsert_workspace(
            ws.id.to_string(),
            SyncWorkspace::from_saved_workspace(ws),
            now_wall_ms,
        );
    }

    pub fn record_pin_upsert(&mut self, pin: &SavedPin, now_wall_ms: u64) {
        let _ = self.engine.upsert_pin(
            pin.id.to_string(),
            SyncPin::from_saved_pin(pin),
            now_wall_ms,
        );
    }

    pub fn record_global_pin_upsert(&mut self, pin: &SavedGlobalPin, now_wall_ms: u64) {
        let _ = self.engine.upsert_pin(
            pin.id.to_string(),
            SyncPin::from_saved_global_pin(pin),
            now_wall_ms,
        );
    }

    pub fn record_folder_upsert(&mut self, folder: &SavedFolder, now_wall_ms: u64) {
        let _ = self.engine.upsert_folder(
            folder.id.to_string(),
            SyncFolder::from_saved_folder(folder),
            now_wall_ms,
        );
    }

    pub fn record_reading_item_upsert(
        &mut self,
        rec: &ReadingItemRecord,
        body_markdown: Option<String>,
        now_wall_ms: u64,
    ) {
        let _ = self.engine.upsert_reading_item(
            rec.id.to_string(),
            SyncReadingItem::from_record(rec, body_markdown, None),
            now_wall_ms,
        );
    }

    pub fn record_reading_item_delete(&mut self, entity_id: &str, now_wall_ms: u64) {
        let _ = self.engine.delete_entity(
            SyncCategory::ReadingList,
            entity_id,
            Some("user_deleted".to_owned()),
            now_wall_ms,
        );
    }

    /// Seed any live Tier-A records from SQLite `Store` that are not yet tracked in the
    /// CRDT state (avoiding duplicate ops on repeated sync cycles).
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
                    self.record_reading_item_upsert(item, None, now_wall_ms);
                }
            }
        }
        if let Ok(snap) = store.load_session_snapshot() {
            for ws in &snap.workspaces {
                let key = EntityKey::new(SyncCategory::Workspaces, ws.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_workspace_upsert(ws, now_wall_ms);
                }
            }
            for folder in &snap.folders {
                let key = EntityKey::new(SyncCategory::PinsAndFolders, folder.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_folder_upsert(folder, now_wall_ms);
                }
            }
            for pin in &snap.pins {
                let key = EntityKey::new(SyncCategory::PinsAndFolders, pin.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_pin_upsert(pin, now_wall_ms);
                }
            }
            for gpin in &snap.global_pins {
                let key = EntityKey::new(SyncCategory::PinsAndFolders, gpin.id.to_string());
                if !self.engine.state().entities.contains_key(&key) {
                    self.record_global_pin_upsert(gpin, now_wall_ms);
                }
            }
        }
    }

    /// Execute an immediate local-folder CRDT sync cycle (push local shard + pull peers +
    /// deterministic HLC merge + persist converged Tier-A records into SQLite [`Store`]).
    ///
    /// When `sync.mode == Off`, performs a manual local folder flush only when `allow_when_off`
    /// is true (explicit user "Sync now" click); automatic ticks stay strictly silent when `Off`.
    pub fn sync_now(
        &mut self,
        store: Option<&mut Store>,
        now_wall_ms: u64,
        allow_when_off: bool,
    ) -> Result<FolderSyncReport, SyncError> {
        let was_off = !self.engine.filter().is_sync_active();
        if was_off && !allow_when_off {
            return Ok(FolderSyncReport::default());
        }
        if let Some(st) = store.as_deref() {
            self.seed_missing_from_store(st, now_wall_ms);
        }

        let transport = FolderTransport::open(&self.folder_dir, self.engine.device_id().clone())?;
        let report = if was_off {
            // Explicit user-triggered sync while config.sync.mode == Off: append local shard
            // and scan peer shards safely without enabling automatic background polling.
            let ops_appended = transport.append_local_ops(self.engine.local_ops())?;
            let (all_ops, shards_scanned) = transport.read_all_shard_ops()?;
            let summary = self.engine.apply_remote_ops(&all_ops, now_wall_ms)?;
            let _ = transport
                .write_local_cursor(&self.engine.state().device_watermarks, now_wall_ms)?;
            FolderSyncReport {
                ops_appended,
                ops_read: summary.applied,
                shards_scanned,
                reading_list_files_written: 0,
            }
        } else {
            self.engine.sync_folder(&transport, now_wall_ms)?
        };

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

fn load_or_create_device_id(sync_dir: &Path) -> Result<DeviceId, SyncError> {
    let id_file = sync_dir.join("device_id");
    if let Ok(existing) = fs::read_to_string(&id_file) {
        let trimmed = existing.trim();
        if let Ok(id) = DeviceId::new(trimmed) {
            return Ok(id);
        }
    }
    fs::create_dir_all(sync_dir)?;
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
    let suffix = format!(
        "{:016x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64)
    );
    let raw = format!(
        "{}-{}",
        if clean_host.is_empty() {
            "omarchy"
        } else {
            &clean_host
        },
        &suffix[suffix.len().saturating_sub(8)..]
    );
    let device_id = DeviceId::new(raw)?;
    let _ = fs::write(&id_file, format!("{device_id}\n"));
    Ok(device_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, Ulid};
    use omasium_store::HlcTimestamp;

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

        let mut dev_a = LiveSyncManager::open(cfg.clone(), tmp.path().join("a").as_path()).unwrap();
        // Force distinct device id for device B in a sibling folder, pointing at same shared sync folder.
        let mut dev_b = LiveSyncManager::ephemeral(cfg.clone(), sync_dir.clone());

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
        let rep_a = dev_a.sync_now(None, 1_700_000_000_200, false).unwrap();
        assert_eq!(rep_a.ops_appended, 1);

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
}
