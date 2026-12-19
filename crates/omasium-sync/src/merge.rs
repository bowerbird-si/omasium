//! Deterministic, commutative, associative, and idempotent HLC CRDT merge
//! engine with per-field LWW resolution, delete-wins tombstones, configurable
//! tombstone retention GC, content-addressed Markdown conflict copies, atomic
//! per-device open-tab snapshots, and `omasium-store` materialization
//! (`docs/sync.md` §3).

use crate::error::SyncError;
use crate::oplog::{
    CategoryFilter, DeviceId, DeviceTabSnapshot, EntityKey, OpKey, OpenTabEntry, SyncBookmark,
    SyncCategory, SyncFolder, SyncHistoryVisit, SyncNote, SyncOp, SyncPayload, SyncPin,
    SyncProfile, SyncReadingItem, SyncRoutingRule, SyncShieldOverride, SyncWorkspace, sha256_hex,
};
use omasium_core::{FolderKind, Ulid};
use omasium_store::snapshot::SavedScope;
use omasium_store::{
    BookmarkRecord, HlcTimestamp, NoteMetaRecord, ReadingItemRecord, ShieldOverrideRecord, Store,
    VisitedHistoryRecord,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default tombstone retention window: 90 days (`docs/sync.md` §3.3).
pub const DEFAULT_TOMBSTONE_RETENTION_MS: u64 = 90 * 24 * 60 * 60 * 1_000;

/// Strict total-order LWW stamp `(HlcTimestamp, DeviceId, seq)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LwwStamp {
    pub hlc: HlcTimestamp,
    pub device_id: DeviceId,
    pub seq: u64,
}

/// Single LWW register holding a JSON field value and its winning [`LwwStamp`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LwwField {
    pub value: serde_json::Value,
    pub stamp: LwwStamp,
}

/// Delete-wins soft-delete tombstone record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneRecord {
    pub deleted_at: HlcTimestamp,
    pub deleted_by: DeviceId,
    pub origin_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl TombstoneRecord {
    #[must_use]
    pub fn stamp(&self) -> LwwStamp {
        LwwStamp {
            hlc: self.deleted_at.clone(),
            device_id: self.deleted_by.clone(),
            seq: self.origin_seq,
        }
    }
}

/// Content-addressed Markdown body revision for Reading List items and Notes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyRevision {
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sha256: Option<String>,
    pub body_markdown: String,
    pub stamp: LwwStamp,
}

/// Deterministic conflict copy surfaced when two devices concurrently edited
/// the same Reading List article or Note body while offline (`docs/sync.md` §3.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyConflictCopy {
    pub conflict_filename: String,
    pub sha256: String,
    pub authored_by: DeviceId,
    pub hlc: HlcTimestamp,
    pub body_markdown: String,
}

/// Materialized CRDT state for a single logical entity `(category, entity_id)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntityState {
    pub category: SyncCategory,
    pub entity_id: String,
    pub fields: BTreeMap<String, LwwField>,
    pub tombstone: Option<TombstoneRecord>,
    /// Content-addressed Markdown body revisions keyed by lowercase hex SHA-256.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body_revisions: BTreeMap<String, BodyRevision>,
}

impl EntityState {
    #[must_use]
    pub fn new(category: SyncCategory, entity_id: impl Into<String>) -> Self {
        Self {
            category,
            entity_id: entity_id.into(),
            fields: BTreeMap::new(),
            tombstone: None,
            body_revisions: BTreeMap::new(),
        }
    }

    /// Returns `true` iff this entity has NOT been tombstoned (delete-wins).
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.tombstone.is_none()
    }

    /// Return the latest [`HlcTimestamp`] observed on any field, body revision,
    /// or tombstone of this entity.
    #[must_use]
    pub fn latest_hlc(&self) -> Option<HlcTimestamp> {
        let mut max_hlc: Option<&HlcTimestamp> = self.tombstone.as_ref().map(|t| &t.deleted_at);
        for f in self.fields.values() {
            if max_hlc.is_none_or(|cur| &f.stamp.hlc > cur) {
                max_hlc = Some(&f.stamp.hlc);
            }
        }
        for rev in self.body_revisions.values() {
            if max_hlc.is_none_or(|cur| &rev.stamp.hlc > cur) {
                max_hlc = Some(&rev.stamp.hlc);
            }
        }
        max_hlc.cloned()
    }

    /// Retrieve the winning value for `field_name`, if present.
    #[must_use]
    pub fn field(&self, field_name: &str) -> Option<&serde_json::Value> {
        self.fields.get(field_name).map(|f| &f.value)
    }

    /// Merge a single field register using strict LWW by [`LwwStamp`].
    pub fn merge_field(&mut self, name: String, incoming: LwwField) {
        match self.fields.get(&name) {
            Some(existing) if existing.stamp >= incoming.stamp => {}
            _ => {
                self.fields.insert(name, incoming);
            }
        }
    }

    /// Merge a delete-wins tombstone (once deleted, an entity ULID never
    /// resurrects from stale upserts or offline field patches).
    pub fn merge_tombstone(&mut self, incoming: TombstoneRecord) {
        match &self.tombstone {
            Some(existing) if existing.stamp() >= incoming.stamp() => {}
            _ => {
                self.tombstone = Some(incoming);
            }
        }
    }

    /// Merge a content-addressed Markdown body revision.
    pub fn merge_body_revision(&mut self, incoming: BodyRevision) {
        match self.body_revisions.get(&incoming.sha256) {
            Some(existing) if existing.stamp >= incoming.stamp => {}
            _ => {
                self.body_revisions
                    .insert(incoming.sha256.clone(), incoming);
            }
        }
    }

    /// Return the winning primary Markdown body revision (highest [`LwwStamp`]).
    #[must_use]
    pub fn primary_body(&self) -> Option<&BodyRevision> {
        if !self.is_live() {
            return None;
        }
        self.body_revisions
            .values()
            .max_by(|a, b| a.stamp.cmp(&b.stamp))
    }

    /// Return deterministic conflict copies for concurrent divergent edits
    /// whose `sha256` is NOT an ancestor of the primary body revision.
    #[must_use]
    pub fn conflict_copies(&self) -> Vec<BodyConflictCopy> {
        let Some(primary) = self.primary_body() else {
            return Vec::new();
        };

        // Walk ancestor chain from primary to identify causally superseded revisions.
        let mut ancestors = BTreeSet::new();
        let mut cursor = Some(primary.sha256.as_str());
        while let Some(sha) = cursor {
            if !ancestors.insert(sha.to_owned()) {
                break;
            }
            cursor = self
                .body_revisions
                .get(sha)
                .and_then(|rev| rev.base_sha256.as_deref());
        }

        let base_stem = self
            .field("relative_path")
            .and_then(|v| v.as_str())
            .map(|p| p.strip_suffix(".md").unwrap_or(p))
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.entity_id);

        let mut copies = Vec::new();
        for rev in self.body_revisions.values() {
            if ancestors.contains(&rev.sha256) {
                continue;
            }
            let short_sha = &rev.sha256[..rev.sha256.len().min(8)];
            copies.push(BodyConflictCopy {
                conflict_filename: format!(
                    "{base_stem}.conflict-{}-{short_sha}.md",
                    rev.stamp.device_id
                ),
                sha256: rev.sha256.clone(),
                authored_by: rev.stamp.device_id.clone(),
                hlc: rev.stamp.hlc.clone(),
                body_markdown: rev.body_markdown.clone(),
            });
        }
        copies.sort_by(|a, b| {
            a.conflict_filename
                .cmp(&b.conflict_filename)
                .then_with(|| a.sha256.cmp(&b.sha256))
        });
        copies
    }

    /// Reconstruct a typed JSON object from this entity's winning LWW fields.
    #[must_use]
    pub fn to_json_object(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for (k, v) in &self.fields {
            if k == "__entity_kind" {
                continue;
            }
            map.insert(k.clone(), v.value.clone());
        }
        serde_json::Value::Object(map)
    }

    /// Merge another [`EntityState`] into `self` (pure join-semilattice).
    pub fn merge_from(&mut self, other: &Self) {
        for (k, v) in &other.fields {
            self.merge_field(k.clone(), v.clone());
        }
        if let Some(ref ts) = other.tombstone {
            self.merge_tombstone(ts.clone());
        }
        for rev in other.body_revisions.values() {
            self.merge_body_revision(rev.clone());
        }
    }
}

/// Versioned atomic per-device open-tab snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedTabSnapshot {
    pub snapshot: DeviceTabSnapshot,
    pub stamp: LwwStamp,
}

/// Policy governing periodic compaction of soft-delete tombstones (`docs/sync.md` §3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneGcPolicy {
    /// Minimum age in milliseconds before a tombstone is eligible for compaction.
    pub retention_ms: u64,
    /// When `true` and peers are known, every known peer must have acknowledged
    /// the tombstone's `(deleted_by, origin_seq)` before compaction proceeds.
    pub require_all_peers_acked: bool,
}

impl Default for TombstoneGcPolicy {
    fn default() -> Self {
        Self {
            retention_ms: DEFAULT_TOMBSTONE_RETENTION_MS,
            require_all_peers_acked: true,
        }
    }
}

/// Summary returned by [`SyncState::compact_tombstones`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub compacted: usize,
    pub retained: usize,
}

/// Outcome of applying a single [`SyncOp`] into [`SyncState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Op was freshly applied to the CRDT state.
    Applied,
    /// Op was already applied or superseded by compacted history (idempotent no-op).
    DuplicateOrCompacted,
    /// Op belonged to a category disabled by the active [`CategoryFilter`].
    FilteredOut,
}

/// Materialized live Reading List entry with optional primary Markdown body and
/// any deterministic offline conflict copies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaterializedReadingItem {
    pub record: ReadingItemRecord,
    pub body_markdown: Option<String>,
    pub conflict_copies: Vec<BodyConflictCopy>,
}

/// Materialized live owner-only Markdown note with primary body and any
/// deterministic offline conflict copies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedNote {
    pub record: NoteMetaRecord,
    pub body_markdown: String,
    pub conflict_copies: Vec<BodyConflictCopy>,
}

/// Summary returned by [`SyncState::apply_to_store`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreSyncReport {
    pub bookmarks_written: usize,
    pub reading_items_written: usize,
    pub notes_written: usize,
    pub shield_overrides_written: usize,
    pub history_written: usize,
    #[serde(default)]
    pub workspaces_written: usize,
    #[serde(default)]
    pub folders_written: usize,
    #[serde(default)]
    pub pins_written: usize,
}

/// Complete converged multi-device CRDT state.
///
/// Satisfies strict **commutativity**, **associativity**, and **idempotence**:
/// applying any permutation or duplicate replay of valid [`SyncOp`]s yields
/// bit-for-bit identical [`SyncState`] and [`SyncState::state_digest`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    pub entities: BTreeMap<EntityKey, EntityState>,
    pub open_tabs_by_device: BTreeMap<DeviceId, VersionedTabSnapshot>,
    /// Set of applied op keys for exact idempotent deduplication.
    pub seen_ops: BTreeSet<OpKey>,
    /// Highest contiguous or observed sequence number per device.
    pub device_watermarks: BTreeMap<DeviceId, u64>,
    /// Sequence watermark up to which tombstones authored by each device have
    /// been garbage-collected; stale pre-compaction replays cannot resurrect them.
    pub compacted_watermarks: BTreeMap<DeviceId, u64>,
    /// Compacted tombstoned entity keys whose deletion has already been purged
    /// after retention GC, guaranteeing zero resurrection even from un-acked
    /// third-party snapshots.
    pub compacted_entities: BTreeSet<EntityKey>,
}

impl SyncState {
    /// Apply a single [`SyncOp`] after validating trust boundaries and optional
    /// [`CategoryFilter`].
    pub fn apply_op(
        &mut self,
        op: &SyncOp,
        filter: Option<&CategoryFilter>,
    ) -> Result<ApplyOutcome, SyncError> {
        op.validate()?;

        if let Some(f) = filter
            && !f.allows_category(op.category)
        {
            return Ok(ApplyOutcome::FilteredOut);
        }

        let op_key = op.key();
        if self.seen_ops.contains(&op_key) {
            return Ok(ApplyOutcome::DuplicateOrCompacted);
        }

        if let Some(&cutoff) = self.compacted_watermarks.get(&op.device_id)
            && op.seq <= cutoff
        {
            return Ok(ApplyOutcome::DuplicateOrCompacted);
        }

        let stamp = LwwStamp {
            hlc: op.hlc.clone(),
            device_id: op.device_id.clone(),
            seq: op.seq,
        };

        // Always record op observation before entity checks so idempotency holds.
        self.seen_ops.insert(op_key);
        self.device_watermarks
            .entry(op.device_id.clone())
            .and_modify(|max_seq| {
                if op.seq > *max_seq {
                    *max_seq = op.seq;
                }
            })
            .or_insert(op.seq);

        if let SyncPayload::ReplaceOpenTabs(snapshot) = &op.payload {
            let entry = self.open_tabs_by_device.get(&snapshot.device_id);
            if entry.is_none_or(|cur| stamp > cur.stamp) {
                self.open_tabs_by_device.insert(
                    snapshot.device_id.clone(),
                    VersionedTabSnapshot {
                        snapshot: snapshot.clone(),
                        stamp,
                    },
                );
            }
            return Ok(ApplyOutcome::Applied);
        }

        let entity_key = op.entity_key();
        if self.compacted_entities.contains(&entity_key) {
            // Entity was already tombstoned and garbage-collected; refuse resurrection.
            return Ok(ApplyOutcome::DuplicateOrCompacted);
        }

        let entity = self
            .entities
            .entry(entity_key)
            .or_insert_with(|| EntityState::new(op.category, &op.entity_id));

        match &op.payload {
            SyncPayload::Tombstone { reason } => {
                entity.merge_tombstone(TombstoneRecord {
                    deleted_at: op.hlc.clone(),
                    deleted_by: op.device_id.clone(),
                    origin_seq: op.seq,
                    reason: reason.clone(),
                });
            }
            SyncPayload::UpsertReadingItem(item) => {
                if let Some(fields) = op.payload.to_field_map()? {
                    for (name, value) in fields {
                        // Never allow an empty or null `body_markdown` field in a metadata-only
                        // update to overwrite a non-empty Markdown body (commutative & idempotent).
                        if name == "body_markdown"
                            && (value.is_null() || value.as_str().is_some_and(str::is_empty))
                        {
                            continue;
                        }
                        entity.merge_field(
                            name,
                            LwwField {
                                value,
                                stamp: stamp.clone(),
                            },
                        );
                    }
                }
                if let Some(ref body) = item.body_markdown
                    && !body.is_empty()
                {
                    let sha = if item.content_sha256.is_empty() {
                        sha256_hex(body.as_bytes())
                    } else {
                        item.content_sha256.clone()
                    };
                    entity.merge_body_revision(BodyRevision {
                        sha256: sha,
                        base_sha256: item.base_content_sha256.clone(),
                        body_markdown: body.clone(),
                        stamp,
                    });
                }
            }
            SyncPayload::UpsertNote(note) => {
                if let Some(fields) = op.payload.to_field_map()? {
                    for (name, value) in fields {
                        entity.merge_field(
                            name,
                            LwwField {
                                value,
                                stamp: stamp.clone(),
                            },
                        );
                    }
                }
                let sha = if note.content_sha256.is_empty() {
                    sha256_hex(note.body_markdown.as_bytes())
                } else {
                    note.content_sha256.clone()
                };
                entity.merge_body_revision(BodyRevision {
                    sha256: sha,
                    base_sha256: note.base_content_sha256.clone(),
                    body_markdown: note.body_markdown.clone(),
                    stamp,
                });
            }
            SyncPayload::ReplaceOpenTabs(_) => unreachable!("handled above"),
            _ => {
                if let Some(fields) = op.payload.to_field_map()? {
                    for (name, value) in fields {
                        entity.merge_field(
                            name,
                            LwwField {
                                value,
                                stamp: stamp.clone(),
                            },
                        );
                    }
                }
            }
        }

        Ok(ApplyOutcome::Applied)
    }

    /// Merge another [`SyncState`] into `self` as a commutative, associative,
    /// idempotent join-semilattice operation.
    pub fn merge_state(&mut self, other: &Self) {
        for key in &other.compacted_entities {
            self.compacted_entities.insert(key.clone());
            self.entities.remove(key);
        }
        for (dev, &seq) in &other.compacted_watermarks {
            self.compacted_watermarks
                .entry(dev.clone())
                .and_modify(|cur| {
                    if seq > *cur {
                        *cur = seq;
                    }
                })
                .or_insert(seq);
        }
        for (key, other_entity) in &other.entities {
            if self.compacted_entities.contains(key) {
                continue;
            }
            self.entities
                .entry(key.clone())
                .and_modify(|existing| existing.merge_from(other_entity))
                .or_insert_with(|| other_entity.clone());
        }
        for (dev, other_snap) in &other.open_tabs_by_device {
            let replace = self
                .open_tabs_by_device
                .get(dev)
                .is_none_or(|cur| other_snap.stamp > cur.stamp);
            if replace {
                self.open_tabs_by_device
                    .insert(dev.clone(), other_snap.clone());
            }
        }
        for op_key in &other.seen_ops {
            self.seen_ops.insert(op_key.clone());
        }
        for (dev, &seq) in &other.device_watermarks {
            self.device_watermarks
                .entry(dev.clone())
                .and_modify(|cur| {
                    if seq > *cur {
                        *cur = seq;
                    }
                })
                .or_insert(seq);
        }
    }

    /// Garbage-collect soft-delete tombstones older than `policy.retention_ms`
    /// that have been acknowledged by all known peers (when
    /// `policy.require_all_peers_acked` is enabled).
    ///
    /// Compacted entity keys are recorded in `compacted_entities` and device
    /// watermarks advance so late stale snapshots never resurrect deleted items.
    pub fn compact_tombstones(
        &mut self,
        now_wall_ms: u64,
        peer_cursors: &BTreeMap<DeviceId, BTreeMap<DeviceId, u64>>,
        policy: &TombstoneGcPolicy,
    ) -> GcReport {
        let mut to_compact = Vec::new();
        let mut retained = 0usize;

        for (key, entity) in &self.entities {
            let Some(ref tomb) = entity.tombstone else {
                continue;
            };
            let age_ms = now_wall_ms.saturating_sub(tomb.deleted_at.wall_ms);
            let old_enough = age_ms >= policy.retention_ms;
            let acked_by_all = if policy.require_all_peers_acked && !peer_cursors.is_empty() {
                peer_cursors.values().all(|cursor_map| {
                    cursor_map
                        .get(&tomb.deleted_by)
                        .is_some_and(|&acked_seq| acked_seq >= tomb.origin_seq)
                })
            } else {
                true
            };

            if old_enough && acked_by_all {
                to_compact.push((key.clone(), tomb.deleted_by.clone(), tomb.origin_seq));
            } else {
                retained += 1;
            }
        }

        let compacted = to_compact.len();
        for (key, origin_dev, origin_seq) in to_compact {
            self.entities.remove(&key);
            self.compacted_entities.insert(key);
            self.compacted_watermarks
                .entry(origin_dev)
                .and_modify(|cur| {
                    if origin_seq > *cur {
                        *cur = origin_seq;
                    }
                })
                .or_insert(origin_seq);
        }

        GcReport {
            compacted,
            retained,
        }
    }

    /// Return a single entity (live or tombstoned) by `(category, entity_id)`.
    #[must_use]
    pub fn get_entity(&self, category: SyncCategory, entity_id: &str) -> Option<&EntityState> {
        self.entities.get(&EntityKey::new(category, entity_id))
    }

    /// Return a live (non-tombstoned) entity by `(category, entity_id)`.
    #[must_use]
    pub fn get_live_entity(&self, category: SyncCategory, entity_id: &str) -> Option<&EntityState> {
        self.get_entity(category, entity_id).filter(|e| e.is_live())
    }

    /// Count all live entities across all categories.
    #[must_use]
    pub fn live_entity_count(&self) -> usize {
        self.entities.values().filter(|e| e.is_live()).count()
    }

    /// Count all currently retained (un-compacted) tombstones.
    #[must_use]
    pub fn tombstone_count(&self) -> usize {
        self.entities.values().filter(|e| !e.is_live()).count()
    }

    /// Return all live entities in `category`.
    #[must_use]
    pub fn live_entities_in(&self, category: SyncCategory) -> Vec<&EntityState> {
        self.entities
            .values()
            .filter(|e| e.category == category && e.is_live())
            .collect()
    }

    /// Return open-tab snapshots for all devices OTHER than `local_device`
    /// (`"Other devices"` list in `Ctrl+K` and Workspaces).
    #[must_use]
    pub fn other_devices_tabs(
        &self,
        local_device: &DeviceId,
    ) -> BTreeMap<DeviceId, &DeviceTabSnapshot> {
        self.open_tabs_by_device
            .iter()
            .filter(|(dev, _)| *dev != local_device)
            .map(|(dev, snap)| (dev.clone(), &snap.snapshot))
            .collect()
    }

    /// Return clean open tabs belonging to `workspace_name` on `device_id`.
    #[must_use]
    pub fn workspace_tabs_on_device(
        &self,
        device_id: &DeviceId,
        workspace_name: &str,
    ) -> Vec<&OpenTabEntry> {
        self.open_tabs_by_device
            .get(device_id)
            .map(|snap| {
                snap.snapshot
                    .tabs
                    .iter()
                    .filter(|t| t.workspace_name.as_deref() == Some(workspace_name))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Compute a canonical SHA-256 digest of the entire converged [`SyncState`].
    ///
    /// Two devices with identical converged state produce bit-for-bit identical
    /// digests regardless of op arrival order or duplicate replay.
    pub fn state_digest(&self) -> Result<String, SyncError> {
        let canonical = serde_json::to_vec(self)?;
        Ok(sha256_hex(&canonical))
    }

    /// Materialize all live bookmarks as [`BookmarkRecord`]s.
    pub fn live_bookmarks(&self) -> Result<Vec<BookmarkRecord>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::Bookmarks) {
            let bm: SyncBookmark = serde_json::from_value(entity.to_json_object())?;
            let id = Ulid::from_str_checked(&entity.entity_id)
                .map_err(|e| SyncError::InvalidOp(format!("bookmark ULID: {e}")))?;
            let hlc = entity
                .latest_hlc()
                .ok_or_else(|| SyncError::InvalidOp("entity missing HLC".to_owned()))?;
            out.push(bm.to_record(id, hlc, None));
        }
        Ok(out)
    }

    /// Materialize all live pins as `(entity_id, SyncPin)`.
    pub fn live_pins(&self) -> Result<Vec<(String, SyncPin)>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::PinsAndFolders) {
            if entity.field("__entity_kind").and_then(|v| v.as_str()) == Some("folder") {
                continue;
            }
            let pin: SyncPin = serde_json::from_value(entity.to_json_object())?;
            out.push((entity.entity_id.clone(), pin));
        }
        Ok(out)
    }

    /// Materialize all live pinned folders as `(entity_id, SyncFolder)`.
    pub fn live_folders(&self) -> Result<Vec<(String, SyncFolder)>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::PinsAndFolders) {
            if entity.field("__entity_kind").and_then(|v| v.as_str()) != Some("folder") {
                continue;
            }
            let folder: SyncFolder = serde_json::from_value(entity.to_json_object())?;
            out.push((entity.entity_id.clone(), folder));
        }
        Ok(out)
    }

    /// Materialize all live workspaces as `(entity_id, SyncWorkspace)`.
    pub fn live_workspaces(&self) -> Result<Vec<(String, SyncWorkspace)>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::Workspaces) {
            if entity.field("__entity_kind").and_then(|v| v.as_str()) == Some("profile") {
                continue;
            }
            let ws: SyncWorkspace = serde_json::from_value(entity.to_json_object())?;
            out.push((entity.entity_id.clone(), ws));
        }
        Ok(out)
    }

    /// Materialize all live profile definitions as `(entity_id, SyncProfile)`.
    pub fn live_profiles(&self) -> Result<Vec<(String, SyncProfile)>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::Workspaces) {
            if entity.field("__entity_kind").and_then(|v| v.as_str()) != Some("profile") {
                continue;
            }
            let prof: SyncProfile = serde_json::from_value(entity.to_json_object())?;
            out.push((entity.entity_id.clone(), prof));
        }
        Ok(out)
    }

    /// Materialize all live Reading List items along with their primary Markdown
    /// body and any deterministic offline conflict copies.
    pub fn live_reading_items(&self) -> Result<Vec<MaterializedReadingItem>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::ReadingList) {
            let item: SyncReadingItem = serde_json::from_value(entity.to_json_object())?;
            let id = Ulid::from_str_checked(&entity.entity_id)
                .map_err(|e| SyncError::InvalidOp(format!("reading_item ULID: {e}")))?;
            let hlc = entity
                .latest_hlc()
                .ok_or_else(|| SyncError::InvalidOp("entity missing HLC".to_owned()))?;
            let body_markdown = entity
                .primary_body()
                .map(|r| r.body_markdown.clone())
                .or_else(|| item.body_markdown.clone());
            let conflict_copies = entity.conflict_copies();
            let mut record = item.to_record(id, hlc, None);
            if let Some(rev) = entity.primary_body() {
                record.content_sha256 = rev.sha256.clone();
            }
            out.push(MaterializedReadingItem {
                record,
                body_markdown,
                conflict_copies,
            });
        }
        Ok(out)
    }

    /// Materialize all live owner-only Notes along with their primary Markdown
    /// body and any deterministic offline conflict copies.
    pub fn live_notes(&self) -> Result<Vec<MaterializedNote>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::Notes) {
            let note: SyncNote = serde_json::from_value(entity.to_json_object())?;
            let id = Ulid::from_str_checked(&entity.entity_id)
                .map_err(|e| SyncError::InvalidOp(format!("note ULID: {e}")))?;
            let hlc = entity
                .latest_hlc()
                .ok_or_else(|| SyncError::InvalidOp("entity missing HLC".to_owned()))?;
            let body_markdown = entity
                .primary_body()
                .map(|r| r.body_markdown.clone())
                .unwrap_or_else(|| note.body_markdown.clone());
            let conflict_copies = entity.conflict_copies();
            let mut record = note.to_record(id, hlc, None);
            if let Some(rev) = entity.primary_body() {
                record.content_sha256 = rev.sha256.clone();
            }
            out.push(MaterializedNote {
                record,
                body_markdown,
                conflict_copies,
            });
        }
        Ok(out)
    }

    /// Materialize all live Shield overrides.
    pub fn live_shield_overrides(&self) -> Result<Vec<ShieldOverrideRecord>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::ShieldOverrides) {
            let ov: SyncShieldOverride = serde_json::from_value(entity.to_json_object())?;
            let id = Ulid::from_str_checked(&entity.entity_id)
                .map_err(|e| SyncError::InvalidOp(format!("shield_override ULID: {e}")))?;
            let hlc = entity
                .latest_hlc()
                .ok_or_else(|| SyncError::InvalidOp("entity missing HLC".to_owned()))?;
            out.push(ov.to_record(id, hlc, None));
        }
        Ok(out)
    }

    /// Materialize all live site routing rules.
    pub fn live_routing_rules(&self) -> Result<Vec<(String, SyncRoutingRule)>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::RoutingRules) {
            let rule: SyncRoutingRule = serde_json::from_value(entity.to_json_object())?;
            out.push((entity.entity_id.clone(), rule));
        }
        Ok(out)
    }

    /// Materialize all live cleaned history visits.
    pub fn live_history(&self) -> Result<Vec<VisitedHistoryRecord>, SyncError> {
        let mut out = Vec::new();
        for entity in self.live_entities_in(SyncCategory::History) {
            let visit: SyncHistoryVisit = serde_json::from_value(entity.to_json_object())?;
            let id = Ulid::from_str_checked(&entity.entity_id)
                .map_err(|e| SyncError::InvalidOp(format!("history ULID: {e}")))?;
            let hlc = entity
                .latest_hlc()
                .ok_or_else(|| SyncError::InvalidOp("entity missing HLC".to_owned()))?;
            out.push(visit.to_record(id, hlc, None));
        }
        Ok(out)
    }

    /// Persist converged Tier-A domain records (including profiles, workspaces
    /// without touching local Hyprland mappings, and tombstones via `deleted_at`)
    /// into an [`omasium_store::Store`].
    pub fn apply_to_store(&self, store: &mut Store) -> Result<StoreSyncReport, SyncError> {
        store.apply_remote_batch(|db| self.materialize(db))
    }

    fn materialize(&self, store: &mut Store) -> Result<StoreSyncReport, SyncError> {
        let mut report = StoreSyncReport::default();

        // Pass 1: Persist synced profiles so downstream FK constraints resolve.
        for entity in self.entities.values() {
            if entity.category != SyncCategory::Workspaces
                || entity.field("__entity_kind").and_then(|v| v.as_str()) != Some("profile")
            {
                continue;
            }
            let Some(hlc) = entity.latest_hlc() else {
                continue;
            };
            if let Ok(prof) = serde_json::from_value::<SyncProfile>(entity.to_json_object())
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                let deleted_at = entity
                    .tombstone
                    .as_ref()
                    .map(|t| t.deleted_at.to_canonical_string());
                store
                    .connection_mut()
                    .execute(
                        "INSERT INTO profiles (id, name, kind, storage_key, is_default, sort_key, hlc_ts, deleted_at)
                         VALUES (?1, ?2, 'human', NULL, ?3, ?4, ?5, ?6)
                         ON CONFLICT(id) DO UPDATE SET
                            name = excluded.name,
                            is_default = excluded.is_default,
                            sort_key = excluded.sort_key,
                            hlc_ts = excluded.hlc_ts,
                            deleted_at = excluded.deleted_at",
                        rusqlite::params![
                            id.to_string(),
                            prof.name,
                            i64::from(prof.is_default),
                            prof.sort_key,
                            hlc.to_canonical_string(),
                            deleted_at,
                        ],
                    )
                    .map_err(omasium_store::StoreError::from)?;
            } else if let Some(tomb) = &entity.tombstone
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                let del = tomb.deleted_at.to_canonical_string();
                store
                    .connection_mut()
                    .execute(
                        "UPDATE profiles SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2",
                        rusqlite::params![del, id.to_string()],
                    )
                    .map_err(omasium_store::StoreError::from)?;
            }
        }

        // Pass 2: Persist synced workspaces, preserving any device-local Hyprland
        // `desktop_display` / `desktop_slot` already present in SQLite.
        for entity in self.entities.values() {
            if entity.category != SyncCategory::Workspaces
                || entity.field("__entity_kind").and_then(|v| v.as_str()) == Some("profile")
            {
                continue;
            }
            let Some(hlc) = entity.latest_hlc() else {
                continue;
            };
            if let Ok(ws) = serde_json::from_value::<SyncWorkspace>(entity.to_json_object())
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                if let Some(pid) = ws.assigned_profile_id {
                    ensure_profile_fk_row(store, pid.as_ulid(), &hlc)?;
                }
                let cleanup_json = ws
                    .cleanup_override
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                let deleted_at = entity
                    .tombstone
                    .as_ref()
                    .map(|t| t.deleted_at.to_canonical_string());
                store
                    .connection_mut()
                    .execute(
                        "INSERT INTO workspaces (
                            id, name, icon, assigned_profile_id,
                            project_git_repo, project_t3_project, project_dev_machine,
                            desktop_display, desktop_slot, cleanup_policy_json,
                            sort_key, hlc_ts, deleted_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8, ?9, ?10, ?11)
                         ON CONFLICT(id) DO UPDATE SET
                            name = excluded.name,
                            icon = excluded.icon,
                            assigned_profile_id = excluded.assigned_profile_id,
                            project_git_repo = excluded.project_git_repo,
                            project_t3_project = excluded.project_t3_project,
                            project_dev_machine = excluded.project_dev_machine,
                            cleanup_policy_json = excluded.cleanup_policy_json,
                            sort_key = excluded.sort_key,
                            hlc_ts = excluded.hlc_ts,
                            deleted_at = excluded.deleted_at",
                        rusqlite::params![
                            id.to_string(),
                            ws.name,
                            ws.icon,
                            ws.assigned_profile_id.map(|p| p.as_ulid().to_string()),
                            ws.project_link.as_ref().and_then(|l| l.git_repo.clone()),
                            ws.project_link.as_ref().and_then(|l| l.t3_project.clone()),
                            ws.project_link.as_ref().and_then(|l| l.dev_machine.clone()),
                            cleanup_json,
                            ws.sort_key,
                            hlc.to_canonical_string(),
                            deleted_at,
                        ],
                    )
                    .map_err(omasium_store::StoreError::from)?;
                report.workspaces_written += 1;
            } else if let Some(tomb) = &entity.tombstone
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                let del = tomb.deleted_at.to_canonical_string();
                let changed = store
                    .connection_mut()
                    .execute(
                        "UPDATE workspaces SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2",
                        rusqlite::params![del, id.to_string()],
                    )
                    .map_err(omasium_store::StoreError::from)?;
                if changed > 0 {
                    report.workspaces_written += 1;
                }
            }
        }

        // Pass 3: Persist synced folders (depth-1 parents before depth-2 children so
        // `parent_folder_id` foreign-key constraints resolve cleanly).
        let mut parsed_folders: Vec<(Ulid, SyncFolder, HlcTimestamp, Option<String>)> = Vec::new();
        for entity in self.entities.values() {
            if entity.category != SyncCategory::PinsAndFolders
                || entity.field("__entity_kind").and_then(|v| v.as_str()) != Some("folder")
            {
                continue;
            }
            let Some(hlc) = entity.latest_hlc() else {
                continue;
            };
            if let Ok(folder) = serde_json::from_value::<SyncFolder>(entity.to_json_object())
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                let deleted_at = entity
                    .tombstone
                    .as_ref()
                    .map(|t| t.deleted_at.to_canonical_string());
                parsed_folders.push((id, folder, hlc, deleted_at));
            }
        }
        parsed_folders.sort_by_key(|(id, f, _, _)| (f.parent_folder_id.is_some(), *id));
        for (id, folder, hlc, deleted_at) in parsed_folders {
            let (scope_kind, scope_id) = encode_saved_scope(folder.scope);
            if let Some(parent_id) = folder.parent_folder_id {
                ensure_folder_fk_row(store, parent_id.as_ulid(), scope_kind, &scope_id, &hlc)?;
            }
            store
                .connection_mut()
                .execute(
                    "INSERT INTO folders (
                        id, scope_kind, scope_id, parent_folder_id, title, kind, collapsed,
                        sort_key, hlc_ts, deleted_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                        scope_kind = excluded.scope_kind,
                        scope_id = excluded.scope_id,
                        parent_folder_id = excluded.parent_folder_id,
                        title = excluded.title,
                        kind = excluded.kind,
                        collapsed = excluded.collapsed,
                        sort_key = excluded.sort_key,
                        hlc_ts = excluded.hlc_ts,
                        deleted_at = excluded.deleted_at",
                    rusqlite::params![
                        id.to_string(),
                        scope_kind,
                        scope_id,
                        folder.parent_folder_id.map(|p| p.as_ulid().to_string()),
                        folder.title,
                        encode_folder_kind(folder.kind),
                        i64::from(folder.collapsed),
                        folder.sort_key,
                        hlc.to_canonical_string(),
                        deleted_at,
                    ],
                )
                .map_err(omasium_store::StoreError::from)?;
            report.folders_written += 1;
        }

        // Pass 4: Persist synced pins, global pins, and tombstone-only `PinsAndFolders`
        // deletions (preserving any device-local `tab_id` on live pins).
        for entity in self.entities.values() {
            if entity.category != SyncCategory::PinsAndFolders
                || entity.field("__entity_kind").and_then(|v| v.as_str()) == Some("folder")
            {
                continue;
            }
            let Some(hlc) = entity.latest_hlc() else {
                continue;
            };
            if let Ok(pin) = serde_json::from_value::<SyncPin>(entity.to_json_object())
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                ensure_profile_fk_row(store, pin.profile_id.as_ulid(), &hlc)?;
                let deleted_at = entity
                    .tombstone
                    .as_ref()
                    .map(|t| t.deleted_at.to_canonical_string());
                if pin.is_global {
                    store
                        .connection_mut()
                        .execute(
                            "INSERT INTO global_pins (
                                id, profile_id, title, home_url, current_url, tab_id,
                                sort_key, hlc_ts, deleted_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8)
                             ON CONFLICT(id) DO UPDATE SET
                                profile_id = excluded.profile_id,
                                title = excluded.title,
                                home_url = excluded.home_url,
                                current_url = excluded.current_url,
                                tab_id = CASE
                                    WHEN excluded.deleted_at IS NOT NULL THEN NULL
                                    ELSE global_pins.tab_id
                                END,
                                sort_key = excluded.sort_key,
                                hlc_ts = excluded.hlc_ts,
                                deleted_at = excluded.deleted_at",
                            rusqlite::params![
                                id.to_string(),
                                pin.profile_id.as_ulid().to_string(),
                                pin.title,
                                pin.home_url,
                                pin.current_url,
                                pin.sort_key,
                                hlc.to_canonical_string(),
                                deleted_at,
                            ],
                        )
                        .map_err(omasium_store::StoreError::from)?;
                    report.pins_written += 1;
                } else if let Some(scope) = pin.scope {
                    let (scope_kind, scope_id) = encode_saved_scope(scope);
                    if let Some(folder_id) = pin.folder_id {
                        ensure_folder_fk_row(
                            store,
                            folder_id.as_ulid(),
                            scope_kind,
                            &scope_id,
                            &hlc,
                        )?;
                    }
                    store
                        .connection_mut()
                        .execute(
                            "INSERT INTO pins (
                                id, scope_kind, scope_id, folder_id, profile_id, title,
                                home_url, current_url, tab_id, sort_key, hlc_ts, deleted_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11)
                             ON CONFLICT(id) DO UPDATE SET
                                scope_kind = excluded.scope_kind,
                                scope_id = excluded.scope_id,
                                folder_id = excluded.folder_id,
                                profile_id = excluded.profile_id,
                                title = excluded.title,
                                home_url = excluded.home_url,
                                current_url = excluded.current_url,
                                tab_id = CASE
                                    WHEN excluded.deleted_at IS NOT NULL THEN NULL
                                    ELSE pins.tab_id
                                END,
                                sort_key = excluded.sort_key,
                                hlc_ts = excluded.hlc_ts,
                                deleted_at = excluded.deleted_at",
                            rusqlite::params![
                                id.to_string(),
                                scope_kind,
                                scope_id,
                                pin.folder_id.map(|f| f.as_ulid().to_string()),
                                pin.profile_id.as_ulid().to_string(),
                                pin.title,
                                pin.home_url,
                                pin.current_url,
                                pin.sort_key,
                                hlc.to_canonical_string(),
                                deleted_at,
                            ],
                        )
                        .map_err(omasium_store::StoreError::from)?;
                    report.pins_written += 1;
                }
            } else if let Some(tomb) = &entity.tombstone
                && let Some(id) = parse_entity_ulid(&entity.entity_id)
            {
                let del = tomb.deleted_at.to_canonical_string();
                let id_str = id.to_string();
                let p = store
                    .connection_mut()
                    .execute(
                        "UPDATE pins SET deleted_at = ?1, hlc_ts = ?1, tab_id = NULL WHERE id = ?2",
                        rusqlite::params![del, id_str],
                    )
                    .map_err(omasium_store::StoreError::from)?;
                let gp = store
                    .connection_mut()
                    .execute(
                        "UPDATE global_pins SET deleted_at = ?1, hlc_ts = ?1, tab_id = NULL WHERE id = ?2",
                        rusqlite::params![del, id_str],
                    )
                    .map_err(omasium_store::StoreError::from)?;
                let f = store
                    .connection_mut()
                    .execute(
                        "UPDATE folders SET deleted_at = ?1, hlc_ts = ?1 WHERE id = ?2",
                        rusqlite::params![del, id_str],
                    )
                    .map_err(omasium_store::StoreError::from)?;
                report.pins_written += p + gp;
                report.folders_written += f;
            }
        }

        // Pass 5: Persist domain records (bookmarks, reading list, notes, Shield, history).
        for entity in self.entities.values() {
            let deleted_at = entity.tombstone.as_ref().map(|t| t.deleted_at.clone());
            let Some(hlc) = entity.latest_hlc() else {
                continue;
            };

            match entity.category {
                SyncCategory::Bookmarks => {
                    if let Ok(bm) = serde_json::from_value::<SyncBookmark>(entity.to_json_object())
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        ensure_profile_fk_row(store, bm.profile_id.as_ulid(), &hlc)?;
                        let rec = bm.to_record(id, hlc, deleted_at);
                        store.upsert_bookmark(&rec)?;
                        report.bookmarks_written += 1;
                    } else if let Some(tomb) = &entity.tombstone
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let _ = store.soft_delete_bookmark(id, tomb.deleted_at.wall_ms)?;
                    }
                }
                SyncCategory::ReadingList => {
                    if let Ok(item) =
                        serde_json::from_value::<SyncReadingItem>(entity.to_json_object())
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let synced_body = entity
                            .primary_body()
                            .map(|r| r.body_markdown.as_str())
                            .or(item.body_markdown.as_deref())
                            .filter(|b| !b.is_empty());
                        let existing_local_body = if synced_body.is_none() && deleted_at.is_none() {
                            store.get_reading_item_body(id)?
                        } else {
                            None
                        };
                        let body = synced_body
                            .or_else(|| existing_local_body.as_deref().filter(|b| !b.is_empty()))
                            .unwrap_or("");
                        let mut rec = item.to_record(id, hlc, deleted_at);
                        if let Some(rev) = entity.primary_body() {
                            rec.content_sha256 = rev.sha256.clone();
                        }
                        store.upsert_reading_item(&rec, body)?;
                        report.reading_items_written += 1;
                    } else if let Some(tomb) = &entity.tombstone
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let _ = store.soft_delete_reading_item(id, tomb.deleted_at.wall_ms)?;
                    }
                }
                SyncCategory::Notes => {
                    if let Ok(note) = serde_json::from_value::<SyncNote>(entity.to_json_object())
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        if let Some(ws_id) = note.workspace_id {
                            ensure_workspace_fk_row(store, ws_id.as_ulid(), &hlc)?;
                        }
                        let body = entity
                            .primary_body()
                            .map(|r| r.body_markdown.as_str())
                            .unwrap_or(note.body_markdown.as_str());
                        let mut rec = note.to_record(id, hlc, deleted_at);
                        if let Some(rev) = entity.primary_body() {
                            rec.content_sha256 = rev.sha256.clone();
                        }
                        store.upsert_note_meta(&rec, body)?;
                        report.notes_written += 1;
                    } else if let Some(tomb) = &entity.tombstone
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let _ = store.soft_delete_note_meta(id, tomb.deleted_at.wall_ms)?;
                    }
                }
                SyncCategory::ShieldOverrides => {
                    if let Ok(ov) =
                        serde_json::from_value::<SyncShieldOverride>(entity.to_json_object())
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let rec = ov.to_record(id, hlc, deleted_at);
                        store.upsert_shield_override(&rec)?;
                        report.shield_overrides_written += 1;
                    }
                }
                SyncCategory::History => {
                    if let Ok(visit) =
                        serde_json::from_value::<SyncHistoryVisit>(entity.to_json_object())
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        ensure_profile_fk_row(store, visit.profile_id.as_ulid(), &hlc)?;
                        if let Some(ws_id) = visit.workspace_id {
                            ensure_workspace_fk_row(store, ws_id.as_ulid(), &hlc)?;
                        }
                        let rec = visit.to_record(id, hlc, deleted_at);
                        store.upsert_visited_history(&rec)?;
                        report.history_written += 1;
                    } else if let Some(tomb) = &entity.tombstone
                        && let Ok(id) = Ulid::from_str_checked(&entity.entity_id)
                    {
                        let _ = store.soft_delete_visited(id, tomb.deleted_at.wall_ms)?;
                    }
                }
                SyncCategory::PinsAndFolders
                | SyncCategory::Workspaces
                | SyncCategory::OpenTabs
                | SyncCategory::RoutingRules => {}
            }
        }

        Ok(report)
    }
}

fn ensure_profile_fk_row(
    store: &mut Store,
    profile_ulid: Ulid,
    hlc: &HlcTimestamp,
) -> Result<(), SyncError> {
    store
        .connection_mut()
        .execute(
            "INSERT OR IGNORE INTO profiles (id, name, kind, storage_key, is_default, sort_key, hlc_ts, deleted_at)
             VALUES (?1, 'Main', 'human', NULL, 0, 'zzzzzz', ?2, NULL)",
            rusqlite::params![profile_ulid.to_string(), hlc.to_canonical_string()],
        )
        .map_err(omasium_store::StoreError::from)?;
    Ok(())
}

fn ensure_workspace_fk_row(
    store: &mut Store,
    workspace_ulid: Ulid,
    hlc: &HlcTimestamp,
) -> Result<(), SyncError> {
    store
        .connection_mut()
        .execute(
            "INSERT OR IGNORE INTO workspaces (
                id, name, assigned_profile_id,
                project_git_repo, project_t3_project, project_dev_machine,
                desktop_display, desktop_slot, cleanup_policy_json,
                sort_key, hlc_ts, deleted_at
             ) VALUES (?1, 'Synced Workspace', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'zzzzzz', ?2, NULL)",
            rusqlite::params![workspace_ulid.to_string(), hlc.to_canonical_string()],
        )
        .map_err(omasium_store::StoreError::from)?;
    Ok(())
}

fn ensure_folder_fk_row(
    store: &mut Store,
    folder_ulid: Ulid,
    scope_kind: &str,
    scope_id: &str,
    hlc: &HlcTimestamp,
) -> Result<(), SyncError> {
    store
        .connection_mut()
        .execute(
            "INSERT OR IGNORE INTO folders (
                id, scope_kind, scope_id, parent_folder_id, title, kind, collapsed,
                sort_key, hlc_ts, deleted_at
             ) VALUES (?1, ?2, ?3, NULL, 'Synced Folder', 'pinned', 0, 'zzzzzz', ?4, NULL)",
            rusqlite::params![
                folder_ulid.to_string(),
                scope_kind,
                scope_id,
                hlc.to_canonical_string(),
            ],
        )
        .map_err(omasium_store::StoreError::from)?;
    Ok(())
}

fn encode_saved_scope(scope: SavedScope) -> (&'static str, String) {
    match scope {
        SavedScope::Workspace(ws_id) => ("workspace", ws_id.as_ulid().to_string()),
        SavedScope::Window(win_id) => ("window", win_id.as_ulid().to_string()),
    }
}

fn parse_entity_ulid(entity_id: &str) -> Option<Ulid> {
    if let Ok(ulid) = Ulid::from_str_checked(entity_id) {
        return Some(ulid);
    }
    entity_id
        .rsplit_once('_')
        .and_then(|(_, suffix)| Ulid::from_str_checked(suffix).ok())
}

fn encode_folder_kind(kind: FolderKind) -> &'static str {
    match kind {
        FolderKind::Pinned => "pinned",
        FolderKind::Stashed => "stashed",
        FolderKind::Dynamic => "dynamic",
    }
}
