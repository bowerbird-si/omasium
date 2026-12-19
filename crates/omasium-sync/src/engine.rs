//! Unified local-first [`SyncEngine`] coordinating op-log authoring, HLC
//! progression, Trust Boundary enforcement, `SyncConfig` category filtering,
//! CRDT merge, tombstone GC, `omasium-store` persistence, and all three
//! pluggable transports (Folder/Git, Tailscale P2P + Headless Relay, and
//! Bowerbird Zero-Knowledge E2EE).

use crate::e2ee::{BowerbirdClient, BowerbirdRelay, EncryptedEnvelope, KeyRing};
use crate::error::SyncError;
use crate::folder::{FolderSyncReport, FolderTransport, SyncBundle};
use crate::merge::{ApplyOutcome, GcReport, StoreSyncReport, SyncState, TombstoneGcPolicy};
use crate::oplog::{
    CategoryFilter, DeviceId, DeviceTabSnapshot, OpenTabEntry, SyncBookmark, SyncCategory,
    SyncFolder, SyncHistoryVisit, SyncNote, SyncOp, SyncPayload, SyncPin, SyncProfile,
    SyncReadingItem, SyncRoutingRule, SyncShieldOverride, SyncWorkspace,
};
use crate::tailscale::{DeviceIdentity, HeadlessRelay};
use omasium_config::{SyncConfig, SyncMode};
use omasium_store::{HlcClock, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Summary of ingesting a batch of remote [`SyncOp`]s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteApplySummary {
    pub applied: usize,
    pub duplicates_or_compacted: usize,
    pub filtered_out: usize,
}

/// Compact runtime status snapshot (`omasium sync status --json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub mode: SyncMode,
    pub device_id: DeviceId,
    pub device_name: String,
    pub local_seq: u64,
    pub live_entities: usize,
    pub retained_tombstones: usize,
    pub other_devices_count: usize,
}

/// Single local-first sync engine shared across all three pluggable transports.
#[derive(Clone, Debug)]
pub struct SyncEngine {
    device_id: DeviceId,
    device_name: String,
    config: SyncConfig,
    filter: CategoryFilter,
    hlc: HlcClock,
    local_seq: u64,
    local_log: Vec<SyncOp>,
    state: SyncState,
    peer_cursors: BTreeMap<DeviceId, BTreeMap<DeviceId, u64>>,
}

impl SyncEngine {
    /// Create a new [`SyncEngine`] for `device_id` using `config`, starting at sequence `0`.
    pub fn new(device_id: DeviceId, config: SyncConfig) -> Result<Self, SyncError> {
        Self::with_initial_sequence(device_id, config, 0)
    }

    /// Create a [`SyncEngine`] seeded with an existing monotonic `initial_seq`
    /// (the next locally authored op will receive `initial_seq + 1`).
    pub fn with_initial_sequence(
        device_id: DeviceId,
        config: SyncConfig,
        initial_seq: u64,
    ) -> Result<Self, SyncError> {
        let hlc = HlcClock::new(device_id.as_str())?;
        let device_name = config
            .device_name
            .clone()
            .unwrap_or_else(|| device_id.to_string());
        let filter = CategoryFilter::from_sync_config(&config);
        Ok(Self {
            device_id,
            device_name,
            config,
            filter,
            hlc,
            local_seq: initial_seq,
            local_log: Vec::new(),
            state: SyncState::default(),
            peer_cursors: BTreeMap::new(),
        })
    }

    /// Advance the local sequence floor so future local ops are strictly greater than `min_seq`.
    pub fn advance_local_sequence_to(&mut self, min_seq: u64) {
        if min_seq > self.local_seq {
            self.local_seq = min_seq;
        }
    }

    /// Hot-reload [`SyncConfig`] in place without resetting `local_seq`, dropping
    /// `local_log`, or replaying local operations as remote operations.
    pub fn update_config(&mut self, config: SyncConfig) {
        self.device_name = config
            .device_name
            .clone()
            .unwrap_or_else(|| self.device_id.to_string());
        self.filter = CategoryFilter::from_sync_config(&config);
        self.config = config;
    }

    /// Hydrate this device's own previously persisted local op-log entries (e.g.
    /// from its own shard on restart) without treating them as remote operations.
    ///
    /// - Rejects any op whose `device_id != self.device_id` with
    ///   [`SyncError::ForeignShardWrite`].
    /// - Strictly advances `local_seq` and the local HLC clock past every restored op.
    /// - Populates `local_log` and `state` idempotently.
    pub fn restore_local_ops(&mut self, ops: &[SyncOp]) -> Result<usize, SyncError> {
        let mut sorted = ops.to_vec();
        sorted.sort_by_key(|op| op.seq);
        let mut restored = 0usize;
        for op in sorted {
            if op.device_id != self.device_id {
                return Err(SyncError::ForeignShardWrite {
                    local: self.device_id.to_string(),
                    target: op.device_id.to_string(),
                });
            }
            op.validate()?;
            if op.seq > self.local_seq {
                self.local_seq = op.seq;
            }
            let outcome = self.state.apply_op(&op, Some(&self.filter))?;
            if outcome == ApplyOutcome::Applied {
                let _ = self.hlc.receive(&op.hlc, op.hlc.wall_ms);
                restored += 1;
            }
            if !self.local_log.iter().any(|existing| existing.seq == op.seq) {
                self.local_log.push(op);
            }
        }
        self.local_log.sort_by_key(|op| op.seq);
        Ok(restored)
    }

    #[must_use]
    pub fn device_id(&self) -> &DeviceId {
        &self.device_id
    }

    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    #[must_use]
    pub fn config(&self) -> &SyncConfig {
        &self.config
    }

    #[must_use]
    pub fn filter(&self) -> &CategoryFilter {
        &self.filter
    }

    pub fn filter_mut(&mut self) -> &mut CategoryFilter {
        &mut self.filter
    }

    #[must_use]
    pub fn state(&self) -> &SyncState {
        &self.state
    }

    #[must_use]
    pub fn local_seq(&self) -> u64 {
        self.local_seq
    }

    /// Return all locally authored [`SyncOp`]s in ascending sequence order.
    #[must_use]
    pub fn local_ops(&self) -> &[SyncOp] {
        &self.local_log
    }

    /// Return locally authored ops with `op.seq > after_seq`.
    #[must_use]
    pub fn local_ops_since(&self, after_seq: u64) -> Vec<SyncOp> {
        self.local_log
            .iter()
            .filter(|op| op.seq > after_seq)
            .cloned()
            .collect()
    }

    /// Return a compact [`SyncStatus`] report (`omasium sync status --json`).
    #[must_use]
    pub fn status(&self) -> SyncStatus {
        SyncStatus {
            mode: self.config.mode,
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            local_seq: self.local_seq,
            live_entities: self.state.live_entity_count(),
            retained_tombstones: self.state.tombstone_count(),
            other_devices_count: self.state.other_devices_tabs(&self.device_id).len(),
        }
    }

    /// Author, validate, append, and locally apply a new [`SyncOp`].
    ///
    /// - Refuses ops in categories disabled by `self.filter` with
    ///   [`SyncError::CategoryDisabled`].
    /// - Refuses any Tier-C or Tier-B violation via [`crate::boundary::TrustBoundaryFirewall`].
    pub fn emit_op(
        &mut self,
        category: SyncCategory,
        entity_id: impl Into<String>,
        payload: SyncPayload,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        if !self.filter.allows_category(category) {
            return Err(SyncError::CategoryDisabled(category));
        }

        let next_seq = self.local_seq.saturating_add(1);
        let mut preview_clock = self.hlc.clone();
        let hlc = preview_clock.tick(now_wall_ms);

        let op = SyncOp::new_checked(
            self.device_id.clone(),
            next_seq,
            hlc,
            category,
            entity_id,
            payload,
        )?;

        self.state.apply_op(&op, Some(&self.filter))?;
        self.hlc = preview_clock;
        self.local_seq = next_seq;
        self.local_log.push(op.clone());
        Ok(op)
    }

    // -------------------------------------------------------------------------
    // Typed Tier-A Write Helpers
    // -------------------------------------------------------------------------

    pub fn upsert_bookmark(
        &mut self,
        entity_id: impl Into<String>,
        bookmark: SyncBookmark,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::Bookmarks,
            entity_id,
            SyncPayload::UpsertBookmark(bookmark),
            now_wall_ms,
        )
    }

    pub fn patch_entity(
        &mut self,
        category: SyncCategory,
        entity_id: impl Into<String>,
        fields: BTreeMap<String, serde_json::Value>,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            category,
            entity_id,
            SyncPayload::PatchEntityFields { fields },
            now_wall_ms,
        )
    }

    pub fn upsert_pin(
        &mut self,
        entity_id: impl Into<String>,
        pin: SyncPin,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::PinsAndFolders,
            entity_id,
            SyncPayload::UpsertPin(pin),
            now_wall_ms,
        )
    }

    pub fn upsert_folder(
        &mut self,
        entity_id: impl Into<String>,
        folder: SyncFolder,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::PinsAndFolders,
            entity_id,
            SyncPayload::UpsertFolder(folder),
            now_wall_ms,
        )
    }

    pub fn upsert_workspace(
        &mut self,
        entity_id: impl Into<String>,
        workspace: SyncWorkspace,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::Workspaces,
            entity_id,
            SyncPayload::UpsertWorkspace(workspace),
            now_wall_ms,
        )
    }

    pub fn upsert_profile(
        &mut self,
        entity_id: impl Into<String>,
        profile: SyncProfile,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::Workspaces,
            entity_id,
            SyncPayload::UpsertProfile(profile),
            now_wall_ms,
        )
    }

    pub fn upsert_reading_item(
        &mut self,
        entity_id: impl Into<String>,
        item: SyncReadingItem,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::ReadingList,
            entity_id,
            SyncPayload::UpsertReadingItem(item),
            now_wall_ms,
        )
    }

    pub fn upsert_note(
        &mut self,
        entity_id: impl Into<String>,
        note: SyncNote,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::Notes,
            entity_id,
            SyncPayload::UpsertNote(note),
            now_wall_ms,
        )
    }

    pub fn publish_open_tabs(
        &mut self,
        tabs: Vec<OpenTabEntry>,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        let snapshot = DeviceTabSnapshot {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            updated_at_ms: now_wall_ms,
            tabs,
        };
        let entity_id = self.device_id.to_string();
        self.emit_op(
            SyncCategory::OpenTabs,
            entity_id,
            SyncPayload::ReplaceOpenTabs(snapshot),
            now_wall_ms,
        )
    }

    pub fn upsert_history(
        &mut self,
        entity_id: impl Into<String>,
        visit: SyncHistoryVisit,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::History,
            entity_id,
            SyncPayload::UpsertHistory(visit),
            now_wall_ms,
        )
    }

    pub fn upsert_shield_override(
        &mut self,
        entity_id: impl Into<String>,
        override_rec: SyncShieldOverride,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::ShieldOverrides,
            entity_id,
            SyncPayload::UpsertShieldOverride(override_rec),
            now_wall_ms,
        )
    }

    pub fn upsert_routing_rule(
        &mut self,
        entity_id: impl Into<String>,
        rule: SyncRoutingRule,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            SyncCategory::RoutingRules,
            entity_id,
            SyncPayload::UpsertRoutingRule(rule),
            now_wall_ms,
        )
    }

    /// Soft-delete an entity by appending a delete-wins tombstone op.
    pub fn delete_entity(
        &mut self,
        category: SyncCategory,
        entity_id: impl Into<String>,
        reason: Option<String>,
        now_wall_ms: u64,
    ) -> Result<SyncOp, SyncError> {
        self.emit_op(
            category,
            entity_id,
            SyncPayload::Tombstone { reason },
            now_wall_ms,
        )
    }

    // -------------------------------------------------------------------------
    // Remote Op Ingest & Tombstone GC
    // -------------------------------------------------------------------------

    /// Ingest a single remote [`SyncOp`], enforcing firewall checks, category
    /// filtering, causal HLC clock merge, and deterministic CRDT application.
    ///
    /// Operations authored by this engine's own [`DeviceId`] are never applied
    /// through the remote ingest path (local history is restored explicitly via
    /// [`Self::restore_local_ops`]).
    pub fn apply_remote_op(
        &mut self,
        op: &SyncOp,
        now_wall_ms: u64,
    ) -> Result<ApplyOutcome, SyncError> {
        if op.device_id == self.device_id {
            return Ok(ApplyOutcome::DuplicateOrCompacted);
        }
        let outcome = self.state.apply_op(op, Some(&self.filter))?;
        if outcome == ApplyOutcome::Applied {
            let _ = self.hlc.receive(&op.hlc, now_wall_ms);
        }
        Ok(outcome)
    }

    /// Ingest a slice of remote [`SyncOp`]s in any order (idempotent & commutative).
    pub fn apply_remote_ops(
        &mut self,
        ops: &[SyncOp],
        now_wall_ms: u64,
    ) -> Result<RemoteApplySummary, SyncError> {
        let mut summary = RemoteApplySummary::default();
        for op in ops {
            match self.apply_remote_op(op, now_wall_ms)? {
                ApplyOutcome::Applied => summary.applied += 1,
                ApplyOutcome::DuplicateOrCompacted => summary.duplicates_or_compacted += 1,
                ApplyOutcome::FilteredOut => summary.filtered_out += 1,
            }
        }
        Ok(summary)
    }

    /// Record another peer's acknowledged watermark vector for safe tombstone GC.
    pub fn record_peer_cursor(
        &mut self,
        peer_id: DeviceId,
        known_watermarks: BTreeMap<DeviceId, u64>,
    ) {
        if peer_id != self.device_id {
            self.peer_cursors.insert(peer_id, known_watermarks);
        }
    }

    /// Run configurable retention GC on soft-delete tombstones.
    pub fn compact_tombstones(&mut self, now_wall_ms: u64, policy: &TombstoneGcPolicy) -> GcReport {
        self.state
            .compact_tombstones(now_wall_ms, &self.peer_cursors, policy)
    }

    // -------------------------------------------------------------------------
    // Mode 1 · Folder / Git & Bundle Transport Integration
    // -------------------------------------------------------------------------

    /// Perform one push/pull sync cycle against a Mode 1 [`FolderTransport`].
    ///
    /// When `self.config.mode == SyncMode::Off`, performs zero reads or writes.
    pub fn sync_folder(
        &mut self,
        transport: &FolderTransport,
        now_wall_ms: u64,
    ) -> Result<FolderSyncReport, SyncError> {
        if !self.filter.is_sync_active() {
            return Ok(FolderSyncReport::default());
        }

        let ops_appended = transport.append_local_ops(&self.local_log)?;
        self.advance_local_sequence_to(transport.local_shard_max_seq()?);
        if let Some(local_tabs) = self.state.open_tabs_by_device.get(&self.device_id) {
            let _ = transport.write_local_tabs_snapshot(&local_tabs.snapshot)?;
        }

        let (remote_ops, shards_scanned) = transport.read_remote_shard_ops()?;
        let summary = self.apply_remote_ops(&remote_ops, now_wall_ms)?;

        let reading_list_files_written = if self.filter.allows_category(SyncCategory::ReadingList) {
            transport.mirror_reading_list(&self.state)?
        } else {
            0
        };

        let _ = transport.write_local_cursor(&self.state.device_watermarks, now_wall_ms)?;
        for (peer_id, watermarks) in transport.read_all_peer_cursors()? {
            self.record_peer_cursor(peer_id, watermarks);
        }

        Ok(FolderSyncReport {
            ops_appended,
            ops_read: summary.applied,
            shards_scanned,
            reading_list_files_written,
        })
    }

    /// Build a self-contained [`SyncBundle`] from this device's local op-log
    /// and open-tab snapshots (works even when `sync.mode == Off`).
    pub fn build_bundle(
        &self,
        bundle_id: impl Into<String>,
        exported_at_ms: u64,
    ) -> Result<SyncBundle, SyncError> {
        let open_tabs: Vec<DeviceTabSnapshot> = self
            .state
            .open_tabs_by_device
            .values()
            .map(|v| v.snapshot.clone())
            .collect();
        SyncBundle::build(
            bundle_id,
            self.device_id.clone(),
            exported_at_ms,
            self.local_log.clone(),
            open_tabs,
            BTreeMap::new(),
        )
    }

    /// Import all validated operations from a [`SyncBundle`] into this engine.
    pub fn import_bundle_ops(
        &mut self,
        bundle: &SyncBundle,
        now_wall_ms: u64,
    ) -> Result<RemoteApplySummary, SyncError> {
        bundle.verify()?;
        self.apply_remote_ops(&bundle.ops, now_wall_ms)
    }

    // -------------------------------------------------------------------------
    // Mode 2 · Tailscale Headless Relay Integration
    // -------------------------------------------------------------------------

    /// Encrypt local ops since `after_seq` under `keyring`, sign with
    /// `identity`, and push to a Mode 2 [`HeadlessRelay`].
    pub fn push_to_headless_relay(
        &self,
        identity: &DeviceIdentity,
        keyring: &KeyRing,
        relay: &mut HeadlessRelay,
        after_seq: u64,
        now_wall_ms: u64,
    ) -> Result<Option<u64>, SyncError> {
        if !self.filter.is_sync_active() {
            return Ok(None);
        }
        let ops = self.local_ops_since(after_seq);
        if ops.is_empty() {
            return Ok(None);
        }
        let envelope =
            EncryptedEnvelope::seal_ops(keyring, self.device_id.clone(), self.local_seq, &ops)?;
        let sig = HeadlessRelay::sign_envelope_upload(identity, &envelope)?;
        let cursor = relay.push_segment(envelope, &sig, now_wall_ms)?;
        Ok(Some(cursor))
    }

    /// Pull encrypted op-log segments after `after_cursor` from a Mode 2
    /// [`HeadlessRelay`], decrypt with `keyring`, and merge into local state.
    pub fn pull_from_headless_relay(
        &mut self,
        keyring: &KeyRing,
        relay: &HeadlessRelay,
        after_cursor: u64,
        now_wall_ms: u64,
    ) -> Result<(u64, RemoteApplySummary), SyncError> {
        if !self.filter.is_sync_active() {
            return Ok((after_cursor, RemoteApplySummary::default()));
        }
        let segments = relay.pull_segments(&self.device_id, after_cursor)?;
        let mut max_cursor = after_cursor;
        let mut total = RemoteApplySummary::default();
        for seg in segments {
            let ops = seg.envelope.open_ops(keyring)?;
            let summary = self.apply_remote_ops(&ops, now_wall_ms)?;
            total.applied += summary.applied;
            total.duplicates_or_compacted += summary.duplicates_or_compacted;
            total.filtered_out += summary.filtered_out;
            if seg.cursor > max_cursor {
                max_cursor = seg.cursor;
            }
        }
        Ok((max_cursor, total))
    }

    // -------------------------------------------------------------------------
    // Mode 3 · Bowerbird Zero-Knowledge E2EE Relay Integration
    // -------------------------------------------------------------------------

    /// Push new local ops and pull remote E2EE ops via [`BowerbirdClient`] and
    /// [`BowerbirdRelay`].
    pub fn sync_bowerbird(
        &mut self,
        client: &mut BowerbirdClient,
        relay: &mut BowerbirdRelay,
        last_pushed_local_seq: &mut u64,
        now_wall_ms: u64,
    ) -> Result<RemoteApplySummary, SyncError> {
        if !self.filter.is_sync_active() {
            return Ok(RemoteApplySummary::default());
        }
        let pending = self.local_ops_since(*last_pushed_local_seq);
        if !pending.is_empty() {
            let _ = client.push_ops(relay, &pending, now_wall_ms)?;
            *last_pushed_local_seq = self.local_seq;
        }
        let pulled = client.pull_ops(relay)?;
        self.apply_remote_ops(&pulled, now_wall_ms)
    }

    // -------------------------------------------------------------------------
    // SQLite `omasium-store` Materialization Bridge
    // -------------------------------------------------------------------------

    /// Persist converged Tier-A records and tombstones into an
    /// [`omasium_store::Store`].
    pub fn persist_to_store(&self, store: &mut Store) -> Result<StoreSyncReport, SyncError> {
        self.state.apply_to_store(store)
    }
}
