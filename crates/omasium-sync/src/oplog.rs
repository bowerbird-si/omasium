//! Versioned append-only sync op-log envelopes, validated device IDs,
//! Tier-A sync payloads, and `SyncConfig` category opt-in filtering
//! (`docs/sync.md` §2–§3).

use crate::boundary::{DataArtifactKind, SyncableTierA, TrustBoundaryFirewall, sealed};
use crate::error::SyncError;
use omasium_config::{SyncConfig, SyncIncludeConfig, SyncMode, SyncOpenTabsMode};
use omasium_core::{
    CleanupPolicy, FolderId, FolderKind, PinId, ProfileId, ProjectLink, Ulid, WorkspaceId,
};
use omasium_store::snapshot::SavedScope;
use omasium_store::{
    BookmarkRecord, HlcTimestamp, NoteMetaRecord, NoteScopeKind, ReadingItemRecord, ReadingStatus,
    SavedFolder, SavedGlobalPin, SavedPin, SavedProfile, SavedWorkspace, ShieldMode,
    ShieldOverrideRecord, VisitedHistoryRecord,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

/// Current wire/storage schema version for [`SyncOp`] envelopes and bundles.
pub const SYNC_SCHEMA_VERSION: u32 = 1;

/// Compute lowercase hex SHA-256 digest of `bytes` (content addressing for
/// Reading List `.md` files, Notes, and bundle integrity checks).
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Validated device identifier (`1..=128` ASCII `[A-Za-z0-9_-]`), safe for use
/// as a shard filename (`devices/<device_id>.jsonl`) and HLC tie-breaker.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    /// Validate and construct a [`DeviceId`].
    pub fn new(raw: impl Into<String>) -> Result<Self, SyncError> {
        let s = raw.into();
        if s.is_empty()
            || s.len() > 128
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(SyncError::InvalidDeviceId(s));
        }
        Ok(Self(s))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DeviceId {
    type Err = SyncError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for DeviceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DeviceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(de::Error::custom)
    }
}

/// Logical sync categories (Tier A only, opt-in per `SyncConfig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncCategory {
    Bookmarks,
    PinsAndFolders,
    Workspaces,
    ReadingList,
    Notes,
    OpenTabs,
    History,
    ShieldOverrides,
    RoutingRules,
}

impl SyncCategory {
    /// All supported Tier-A sync categories.
    pub const ALL: [Self; 9] = [
        Self::Bookmarks,
        Self::PinsAndFolders,
        Self::Workspaces,
        Self::ReadingList,
        Self::Notes,
        Self::OpenTabs,
        Self::History,
        Self::ShieldOverrides,
        Self::RoutingRules,
    ];

    /// Stable snake_case identifier for canonical keys and serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bookmarks => "bookmarks",
            Self::PinsAndFolders => "pins_and_folders",
            Self::Workspaces => "workspaces",
            Self::ReadingList => "reading_list",
            Self::Notes => "notes",
            Self::OpenTabs => "open_tabs",
            Self::History => "history",
            Self::ShieldOverrides => "shield_overrides",
            Self::RoutingRules => "routing_rules",
        }
    }

    /// Parse a canonical snake_case category identifier.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bookmarks" => Some(Self::Bookmarks),
            "pins_and_folders" => Some(Self::PinsAndFolders),
            "workspaces" => Some(Self::Workspaces),
            "reading_list" => Some(Self::ReadingList),
            "notes" => Some(Self::Notes),
            "open_tabs" => Some(Self::OpenTabs),
            "history" => Some(Self::History),
            "shield_overrides" => Some(Self::ShieldOverrides),
            "routing_rules" => Some(Self::RoutingRules),
            _ => None,
        }
    }

    /// Whether this category is included under a [`SyncIncludeConfig`].
    #[must_use]
    pub const fn is_included_by(self, include: &SyncIncludeConfig) -> bool {
        match self {
            Self::Bookmarks => include.bookmarks,
            Self::PinsAndFolders => include.pins,
            Self::Workspaces => include.workspaces,
            Self::ReadingList | Self::Notes => include.reading_list,
            Self::OpenTabs => !matches!(include.open_tabs, SyncOpenTabsMode::Off),
            Self::History => include.history,
            Self::ShieldOverrides | Self::RoutingRules => include.extensions,
        }
    }

    /// Default [`DataArtifactKind`] associated with this category.
    #[must_use]
    pub const fn default_artifact_kind(self) -> DataArtifactKind {
        match self {
            Self::Bookmarks => DataArtifactKind::Bookmark,
            Self::PinsAndFolders => DataArtifactKind::Pin,
            Self::Workspaces => DataArtifactKind::Workspace,
            Self::ReadingList => DataArtifactKind::ReadingListItem,
            Self::Notes => DataArtifactKind::Note,
            Self::OpenTabs => DataArtifactKind::OpenTabSnapshot,
            Self::History => DataArtifactKind::CleanedHistory,
            Self::ShieldOverrides => DataArtifactKind::ShieldOverride,
            Self::RoutingRules => DataArtifactKind::RoutingRule,
        }
    }
}

/// Per-category opt-in filter honoring [`SyncConfig`] toggles, with optional
/// fine-grained overrides for individual categories (e.g. `Notes`,
/// `ShieldOverrides`, `RoutingRules`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CategoryFilter {
    sync_active: bool,
    enabled: BTreeSet<SyncCategory>,
}

impl CategoryFilter {
    /// Derive a [`CategoryFilter`] from a full [`SyncConfig`].
    ///
    /// When `config.mode == SyncMode::Off`, `is_sync_active()` is `false` and
    /// `allows_automatic()` rejects all categories so zero sync traffic occurs.
    #[must_use]
    pub fn from_sync_config(config: &SyncConfig) -> Self {
        let mut filter = Self::from_include_config(&config.include);
        filter.sync_active = config.mode != SyncMode::Off;
        filter
    }

    /// Derive a [`CategoryFilter`] directly from [`SyncIncludeConfig`] toggles
    /// (active for explicit manual operations such as `export`/`import`).
    #[must_use]
    pub fn from_include_config(include: &SyncIncludeConfig) -> Self {
        let mut enabled = BTreeSet::new();
        for cat in SyncCategory::ALL {
            if cat.is_included_by(include) {
                enabled.insert(cat);
            }
        }
        Self {
            sync_active: true,
            enabled,
        }
    }

    /// Filter with every Tier-A category enabled (including opt-in `History`).
    #[must_use]
    pub fn all_enabled() -> Self {
        Self {
            sync_active: true,
            enabled: SyncCategory::ALL.into_iter().collect(),
        }
    }

    /// Whether automatic background sync is active (`sync.mode != "off"`).
    #[must_use]
    pub const fn is_sync_active(&self) -> bool {
        self.sync_active
    }

    /// Override a single category toggle explicitly.
    pub fn set(&mut self, category: SyncCategory, enabled: bool) {
        if enabled {
            self.enabled.insert(category);
        } else {
            self.enabled.remove(&category);
        }
    }

    /// Whether `category` is enabled in the include policy (ignoring `mode == Off`).
    #[must_use]
    pub fn allows_category(&self, category: SyncCategory) -> bool {
        self.enabled.contains(&category)
    }

    /// Whether `category` is permitted for automatic transport sync
    /// (`sync.mode != "off"` AND category enabled).
    #[must_use]
    pub fn allows_automatic(&self, category: SyncCategory) -> bool {
        self.sync_active && self.enabled.contains(&category)
    }

    /// Return the set of enabled categories.
    #[must_use]
    pub fn enabled_categories(&self) -> &BTreeSet<SyncCategory> {
        &self.enabled
    }
}

/// Unique, totally ordered operation identifier `(device_id, seq)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpKey {
    pub device_id: DeviceId,
    pub seq: u64,
}

/// Logical entity primary key `(category, entity_id)`.
///
/// Serializes canonically as `"<category>:<entity_id>"` so it can serve as a
/// deterministic JSON object key in `BTreeMap<EntityKey, EntityState>`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityKey {
    pub category: SyncCategory,
    pub entity_id: String,
}

impl EntityKey {
    #[must_use]
    pub fn new(category: SyncCategory, entity_id: impl Into<String>) -> Self {
        Self {
            category,
            entity_id: entity_id.into(),
        }
    }

    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        format!("{}:{}", self.category.as_str(), self.entity_id)
    }

    pub fn parse(s: &str) -> Result<Self, SyncError> {
        let (cat_str, entity_id) = s
            .split_once(':')
            .ok_or_else(|| SyncError::InvalidOp(format!("invalid EntityKey '{s}'")))?;
        let category = SyncCategory::parse(cat_str)
            .ok_or_else(|| SyncError::InvalidOp(format!("unknown SyncCategory '{cat_str}'")))?;
        if entity_id.is_empty() {
            return Err(SyncError::InvalidOp(format!(
                "empty entity_id in EntityKey '{s}'"
            )));
        }
        Ok(Self {
            category,
            entity_id: entity_id.to_owned(),
        })
    }
}

impl fmt::Display for EntityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.category.as_str(), self.entity_id)
    }
}

impl Serialize for EntityKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_canonical_string())
    }
}

impl<'de> Deserialize<'de> for EntityKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// Tier-A Sync Payloads (Compile-time sealed via `SyncableTierA`)
// ---------------------------------------------------------------------------

/// Syncable Tier-A bookmark payload (maps to [`BookmarkRecord`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBookmark {
    pub profile_id: ProfileId,
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    pub path_tags: String,
    pub sort_key: String,
    pub created_at_ms: i64,
}

impl SyncBookmark {
    #[must_use]
    pub fn from_record(rec: &BookmarkRecord) -> Self {
        Self {
            profile_id: rec.profile_id,
            url: rec.url.clone(),
            canonical_url: rec.canonical_url.clone(),
            title: rec.title.clone(),
            path_tags: rec.path_tags.clone(),
            sort_key: rec.sort_key.clone(),
            created_at_ms: rec.created_at_ms,
        }
    }

    #[must_use]
    pub fn to_record(
        &self,
        id: Ulid,
        hlc_ts: HlcTimestamp,
        deleted_at: Option<HlcTimestamp>,
    ) -> BookmarkRecord {
        BookmarkRecord {
            id,
            profile_id: self.profile_id,
            url: self.url.clone(),
            canonical_url: self.canonical_url.clone(),
            title: self.title.clone(),
            path_tags: self.path_tags.clone(),
            sort_key: self.sort_key.clone(),
            created_at_ms: self.created_at_ms,
            hlc_ts,
            deleted_at,
        }
    }
}

impl sealed::Sealed for SyncBookmark {}
impl SyncableTierA for SyncBookmark {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::Bookmark
    }
}

/// Syncable Tier-A pin payload (workspace/window pin or global pin).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPin {
    pub is_global: bool,
    pub scope: Option<SavedScope>,
    pub folder_id: Option<FolderId>,
    pub profile_id: ProfileId,
    pub title: String,
    pub home_url: String,
    pub current_url: String,
    pub sort_key: String,
}

impl SyncPin {
    #[must_use]
    pub fn from_saved_pin(pin: &SavedPin) -> Self {
        Self {
            is_global: false,
            scope: Some(pin.scope),
            folder_id: pin.folder_id,
            profile_id: pin.profile_id,
            title: pin.title.clone(),
            home_url: pin.home_url.clone(),
            current_url: pin.current_url.clone(),
            sort_key: pin.sort_key.clone(),
        }
    }

    #[must_use]
    pub fn from_saved_global_pin(pin: &SavedGlobalPin) -> Self {
        Self {
            is_global: true,
            scope: None,
            folder_id: None,
            profile_id: pin.profile_id,
            title: pin.title.clone(),
            home_url: pin.home_url.clone(),
            current_url: pin.current_url.clone(),
            sort_key: pin.sort_key.clone(),
        }
    }
}

impl sealed::Sealed for SyncPin {}
impl SyncableTierA for SyncPin {
    fn artifact_kind(&self) -> DataArtifactKind {
        if self.is_global {
            DataArtifactKind::GlobalPin
        } else {
            DataArtifactKind::Pin
        }
    }
}

/// Syncable Tier-A pinned folder payload (depth <= 2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFolder {
    pub scope: SavedScope,
    pub parent_folder_id: Option<FolderId>,
    pub title: String,
    pub kind: FolderKind,
    pub collapsed: bool,
    pub sort_key: String,
}

impl SyncFolder {
    #[must_use]
    pub fn from_saved_folder(folder: &SavedFolder) -> Self {
        Self {
            scope: folder.scope,
            parent_folder_id: folder.parent_folder_id,
            title: folder.title.clone(),
            kind: folder.kind,
            collapsed: folder.collapsed,
            sort_key: folder.sort_key.clone(),
        }
    }
}

impl sealed::Sealed for SyncFolder {}
impl SyncableTierA for SyncFolder {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::Folder
    }
}

/// Syncable Tier-A workspace definition (`docs/sync.md` §2).
///
/// Hyprland `desktop_mapping` (display/slot) is **intentionally omitted** at the
/// type level because monitor layouts are strictly device-local (Tier C).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncWorkspace {
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    pub assigned_profile_id: Option<ProfileId>,
    pub project_link: Option<ProjectLink>,
    pub cleanup_override: Option<CleanupPolicy>,
    pub sort_key: String,
}

impl SyncWorkspace {
    /// Convert from a [`SavedWorkspace`], stripping device-local `desktop_mapping`.
    #[must_use]
    pub fn from_saved_workspace(ws: &SavedWorkspace) -> Self {
        Self {
            name: ws.name.clone(),
            icon: ws.icon.clone(),
            assigned_profile_id: ws.assigned_profile_id,
            project_link: ws.project_link.clone(),
            cleanup_override: ws.cleanup_override.clone(),
            sort_key: ws.sort_key.clone(),
        }
    }
}

impl sealed::Sealed for SyncWorkspace {}
impl SyncableTierA for SyncWorkspace {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::Workspace
    }
}

/// Syncable Tier-A profile definition (omits local OS storage paths).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProfile {
    pub name: String,
    pub is_default: bool,
    pub sort_key: String,
}

impl SyncProfile {
    #[must_use]
    pub fn from_saved_profile(profile: &SavedProfile) -> Self {
        Self {
            name: profile.name.clone(),
            is_default: profile.is_default,
            sort_key: profile.sort_key.clone(),
        }
    }
}

impl sealed::Sealed for SyncProfile {}
impl SyncableTierA for SyncProfile {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::ProfileDefinition
    }
}

/// Syncable Tier-A Reading List item (metadata + optional content-addressed `.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReadingItem {
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    pub site: String,
    pub author: Option<String>,
    /// Relative filename inside the reading-list directory (never an absolute host path).
    pub relative_path: String,
    pub content_sha256: String,
    /// Optional previous body hash this edit descends from (for conflict-copy detection).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_content_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_markdown: Option<String>,
    pub status: ReadingStatus,
    /// Scroll progress in basis points (`0..=10000` representing `0.00%..=100.00%`)
    /// for deterministic float-free equality.
    pub scroll_pct_bps: u16,
    pub word_count: u32,
    pub tags: Vec<String>,
    pub saved_at_ms: i64,
}

impl SyncReadingItem {
    /// Convert from a [`ReadingItemRecord`] plus optional Markdown body and base hash.
    #[must_use]
    pub fn from_record(
        rec: &ReadingItemRecord,
        body_markdown: Option<String>,
        base_content_sha256: Option<String>,
    ) -> Self {
        let clamped = rec.scroll_pct.clamp(0.0, 1.0);
        let bps = (clamped * 10_000.0).round() as u16;
        let body_markdown = body_markdown.filter(|b| !b.is_empty());
        let computed_sha = body_markdown
            .as_deref()
            .map(|b| sha256_hex(b.as_bytes()))
            .unwrap_or_else(|| rec.content_sha256.clone());
        let rel_path = std::path::Path::new(&rec.file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&rec.file_path)
            .to_owned();
        Self {
            url: rec.url.clone(),
            canonical_url: rec.canonical_url.clone(),
            title: rec.title.clone(),
            site: rec.site.clone(),
            author: rec.author.clone(),
            relative_path: rel_path,
            content_sha256: computed_sha,
            base_content_sha256,
            body_markdown,
            status: rec.status,
            scroll_pct_bps: bps,
            word_count: rec.word_count,
            tags: rec.tags.clone(),
            saved_at_ms: rec.saved_at_ms,
        }
    }

    #[must_use]
    pub fn to_record(
        &self,
        id: Ulid,
        hlc_ts: HlcTimestamp,
        deleted_at: Option<HlcTimestamp>,
    ) -> ReadingItemRecord {
        ReadingItemRecord {
            id,
            url: self.url.clone(),
            canonical_url: self.canonical_url.clone(),
            title: self.title.clone(),
            site: self.site.clone(),
            author: self.author.clone(),
            file_path: self.relative_path.clone(),
            content_sha256: self.content_sha256.clone(),
            status: self.status,
            scroll_pct: f32::from(self.scroll_pct_bps) / 10_000.0,
            word_count: self.word_count,
            tags: self.tags.clone(),
            saved_at_ms: self.saved_at_ms,
            hlc_ts,
            deleted_at,
        }
    }
}

impl sealed::Sealed for SyncReadingItem {}
impl SyncableTierA for SyncReadingItem {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::ReadingListItem
    }
}

/// Syncable Tier-A owner-only Markdown note payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncNote {
    pub scope_kind: NoteScopeKind,
    pub canonical_url: Option<String>,
    pub pin_id: Option<PinId>,
    pub workspace_id: Option<WorkspaceId>,
    pub relative_path: String,
    pub title: String,
    pub content_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_content_sha256: Option<String>,
    pub body_markdown: String,
    pub updated_at_ms: i64,
}

impl SyncNote {
    #[must_use]
    pub fn from_record(
        rec: &NoteMetaRecord,
        body_markdown: String,
        base_content_sha256: Option<String>,
    ) -> Self {
        let computed_sha = sha256_hex(body_markdown.as_bytes());
        let rel_path = std::path::Path::new(&rec.file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&rec.file_path)
            .to_owned();
        Self {
            scope_kind: rec.scope_kind,
            canonical_url: rec.canonical_url.clone(),
            pin_id: rec.pin_id,
            workspace_id: rec.workspace_id,
            relative_path: rel_path,
            title: rec.title.clone(),
            content_sha256: computed_sha,
            base_content_sha256,
            body_markdown,
            updated_at_ms: rec.updated_at_ms,
        }
    }

    #[must_use]
    pub fn to_record(
        &self,
        id: Ulid,
        hlc_ts: HlcTimestamp,
        deleted_at: Option<HlcTimestamp>,
    ) -> NoteMetaRecord {
        NoteMetaRecord {
            id,
            scope_kind: self.scope_kind,
            canonical_url: self.canonical_url.clone(),
            pin_id: self.pin_id,
            workspace_id: self.workspace_id,
            file_path: self.relative_path.clone(),
            title: self.title.clone(),
            content_sha256: self.content_sha256.clone(),
            updated_at_ms: self.updated_at_ms,
            hlc_ts,
            deleted_at,
        }
    }
}

impl sealed::Sealed for SyncNote {}
impl SyncableTierA for SyncNote {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::Note
    }
}

/// Single open tab advertised in a device's `"Other devices"` tab snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabEntry {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub is_pinned: bool,
    #[serde(default)]
    pub is_active: bool,
    /// Must ALWAYS be `false`; checked by [`TrustBoundaryFirewall`].
    #[serde(default)]
    pub is_private: bool,
    /// Must ALWAYS be `false`; checked by [`TrustBoundaryFirewall`].
    #[serde(default)]
    pub has_active_loans_or_grants: bool,
}

/// Atomic per-device snapshot of ordinary open tabs (`docs/sync.md` §3.5).
///
/// Replaced atomically per `device_id` — NEVER merged into another machine's
/// live tab strip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTabSnapshot {
    pub device_id: DeviceId,
    pub device_name: String,
    pub updated_at_ms: u64,
    pub tabs: Vec<OpenTabEntry>,
}

impl sealed::Sealed for DeviceTabSnapshot {}
impl SyncableTierA for DeviceTabSnapshot {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::OpenTabSnapshot
    }
}

/// Cleaned ordinary visit entry (opt-in `history` category).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHistoryVisit {
    pub profile_id: ProfileId,
    pub workspace_id: Option<WorkspaceId>,
    pub url: String,
    pub host: String,
    pub title: String,
    pub excerpt: String,
    pub visited_at_ms: i64,
    /// Must ALWAYS be `false`; checked by [`TrustBoundaryFirewall`].
    #[serde(default)]
    pub is_private: bool,
}

impl SyncHistoryVisit {
    #[must_use]
    pub fn from_record(rec: &VisitedHistoryRecord) -> Self {
        Self {
            profile_id: rec.profile_id,
            workspace_id: rec.workspace_id,
            url: rec.url.clone(),
            host: rec.host.clone(),
            title: rec.title.clone(),
            excerpt: rec.excerpt.clone(),
            visited_at_ms: rec.visited_at_ms,
            is_private: false,
        }
    }

    #[must_use]
    pub fn to_record(
        &self,
        id: Ulid,
        hlc_ts: HlcTimestamp,
        deleted_at: Option<HlcTimestamp>,
    ) -> VisitedHistoryRecord {
        VisitedHistoryRecord {
            id,
            profile_id: self.profile_id,
            workspace_id: self.workspace_id,
            url: self.url.clone(),
            host: self.host.clone(),
            title: self.title.clone(),
            excerpt: self.excerpt.clone(),
            visited_at_ms: self.visited_at_ms,
            hlc_ts,
            deleted_at,
        }
    }
}

impl sealed::Sealed for SyncHistoryVisit {}
impl SyncableTierA for SyncHistoryVisit {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::CleanedHistory
    }
}

/// Syncable per-host Shield override payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncShieldOverride {
    pub host: String,
    pub mode: ShieldMode,
    pub allowed_hosts: Vec<String>,
}

impl SyncShieldOverride {
    #[must_use]
    pub fn from_record(rec: &ShieldOverrideRecord) -> Self {
        Self {
            host: rec.host.clone(),
            mode: rec.mode,
            allowed_hosts: rec.allowed_hosts.clone(),
        }
    }

    #[must_use]
    pub fn to_record(
        &self,
        id: Ulid,
        hlc_ts: HlcTimestamp,
        deleted_at: Option<HlcTimestamp>,
    ) -> ShieldOverrideRecord {
        ShieldOverrideRecord {
            id,
            host: self.host.clone(),
            mode: self.mode,
            allowed_hosts: self.allowed_hosts.clone(),
            hlc_ts,
            deleted_at,
        }
    }
}

impl sealed::Sealed for SyncShieldOverride {}
impl SyncableTierA for SyncShieldOverride {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::ShieldOverride
    }
}

/// Syncable site routing rule payload (non-secret workspace/profile routing).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRoutingRule {
    pub pattern: String,
    pub target_workspace: Option<String>,
    pub target_profile: Option<String>,
    pub priority: i32,
    pub enabled: bool,
}

impl sealed::Sealed for SyncRoutingRule {}
impl SyncableTierA for SyncRoutingRule {
    fn artifact_kind(&self) -> DataArtifactKind {
        DataArtifactKind::RoutingRule
    }
}

/// Tagged union of all vetted Tier-A sync operation payloads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op_type", rename_all = "snake_case")]
pub enum SyncPayload {
    UpsertBookmark(SyncBookmark),
    UpsertPin(SyncPin),
    UpsertFolder(SyncFolder),
    UpsertWorkspace(SyncWorkspace),
    UpsertProfile(SyncProfile),
    UpsertReadingItem(SyncReadingItem),
    UpsertNote(SyncNote),
    ReplaceOpenTabs(DeviceTabSnapshot),
    UpsertHistory(SyncHistoryVisit),
    UpsertShieldOverride(SyncShieldOverride),
    UpsertRoutingRule(SyncRoutingRule),
    /// Fine-grained per-field LWW update against an existing or concurrent entity.
    PatchEntityFields {
        fields: BTreeMap<String, serde_json::Value>,
    },
    /// Delete-wins soft-delete tombstone stamped with the op's [`HlcTimestamp`].
    Tombstone {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl sealed::Sealed for SyncPayload {}
impl SyncableTierA for SyncPayload {
    fn artifact_kind(&self) -> DataArtifactKind {
        match self {
            Self::UpsertBookmark(v) => v.artifact_kind(),
            Self::UpsertPin(v) => v.artifact_kind(),
            Self::UpsertFolder(v) => v.artifact_kind(),
            Self::UpsertWorkspace(v) => v.artifact_kind(),
            Self::UpsertProfile(v) => v.artifact_kind(),
            Self::UpsertReadingItem(v) => v.artifact_kind(),
            Self::UpsertNote(v) => v.artifact_kind(),
            Self::ReplaceOpenTabs(v) => v.artifact_kind(),
            Self::UpsertHistory(v) => v.artifact_kind(),
            Self::UpsertShieldOverride(v) => v.artifact_kind(),
            Self::UpsertRoutingRule(v) => v.artifact_kind(),
            Self::PatchEntityFields { .. } | Self::Tombstone { .. } => {
                DataArtifactKind::NonSecretPreference
            }
        }
    }
}

impl SyncPayload {
    /// Expected [`SyncCategory`] for typed upsert payloads, or `None` for
    /// category-polymorphic payloads (`PatchEntityFields`, `Tombstone`).
    #[must_use]
    pub const fn expected_category(&self) -> Option<SyncCategory> {
        match self {
            Self::UpsertBookmark(_) => Some(SyncCategory::Bookmarks),
            Self::UpsertPin(_) | Self::UpsertFolder(_) => Some(SyncCategory::PinsAndFolders),
            Self::UpsertWorkspace(_) | Self::UpsertProfile(_) => Some(SyncCategory::Workspaces),
            Self::UpsertReadingItem(_) => Some(SyncCategory::ReadingList),
            Self::UpsertNote(_) => Some(SyncCategory::Notes),
            Self::ReplaceOpenTabs(_) => Some(SyncCategory::OpenTabs),
            Self::UpsertHistory(_) => Some(SyncCategory::History),
            Self::UpsertShieldOverride(_) => Some(SyncCategory::ShieldOverrides),
            Self::UpsertRoutingRule(_) => Some(SyncCategory::RoutingRules),
            Self::PatchEntityFields { .. } | Self::Tombstone { .. } => None,
        }
    }

    /// Extract per-field LWW map from an upsert or patch payload.
    pub fn to_field_map(&self) -> Result<Option<BTreeMap<String, serde_json::Value>>, SyncError> {
        let value = match self {
            Self::UpsertBookmark(v) => serde_json::to_value(v)?,
            Self::UpsertPin(v) => serde_json::to_value(v)?,
            Self::UpsertFolder(v) => serde_json::to_value(v)?,
            Self::UpsertWorkspace(v) => serde_json::to_value(v)?,
            Self::UpsertProfile(v) => serde_json::to_value(v)?,
            Self::UpsertReadingItem(v) => serde_json::to_value(v)?,
            Self::UpsertNote(v) => serde_json::to_value(v)?,
            Self::UpsertHistory(v) => serde_json::to_value(v)?,
            Self::UpsertShieldOverride(v) => serde_json::to_value(v)?,
            Self::UpsertRoutingRule(v) => serde_json::to_value(v)?,
            Self::PatchEntityFields { fields } => return Ok(Some(fields.clone())),
            Self::ReplaceOpenTabs(_) | Self::Tombstone { .. } => return Ok(None),
        };
        let serde_json::Value::Object(obj) = value else {
            return Err(SyncError::InvalidOp(
                "expected JSON object for upsert payload".to_owned(),
            ));
        };
        let mut map = BTreeMap::new();
        for (k, v) in obj {
            // Track entity subtype for Pin vs Folder or Workspace vs Profile.
            map.insert(k, v);
        }
        let subtype = match self {
            Self::UpsertPin(_) => Some("pin"),
            Self::UpsertFolder(_) => Some("folder"),
            Self::UpsertWorkspace(_) => Some("workspace"),
            Self::UpsertProfile(_) => Some("profile"),
            _ => None,
        };
        if let Some(tag) = subtype {
            map.insert(
                "__entity_kind".to_owned(),
                serde_json::Value::String(tag.to_owned()),
            );
        }
        Ok(Some(map))
    }
}

/// Versioned append-only sync operation envelope keyed by `(device_id, seq)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncOp {
    pub schema_version: u32,
    pub device_id: DeviceId,
    pub seq: u64,
    pub hlc: HlcTimestamp,
    pub category: SyncCategory,
    pub entity_id: String,
    pub payload: SyncPayload,
}

impl SyncOp {
    /// Construct and immediately validate a [`SyncOp`] through the
    /// [`TrustBoundaryFirewall`].
    pub fn new_checked(
        device_id: DeviceId,
        seq: u64,
        hlc: HlcTimestamp,
        category: SyncCategory,
        entity_id: impl Into<String>,
        payload: SyncPayload,
    ) -> Result<Self, SyncError> {
        if let Some(expected) = payload.expected_category()
            && expected != category
        {
            return Err(SyncError::InvalidOp(format!(
                "payload expects category {expected:?}, got {category:?}"
            )));
        }
        let op = Self {
            schema_version: SYNC_SCHEMA_VERSION,
            device_id,
            seq,
            hlc,
            category,
            entity_id: entity_id.into(),
            payload,
        };
        op.validate()?;
        Ok(op)
    }

    /// Unique op key `(device_id, seq)`.
    #[must_use]
    pub fn key(&self) -> OpKey {
        OpKey {
            device_id: self.device_id.clone(),
            seq: self.seq,
        }
    }

    /// Target entity key `(category, entity_id)`.
    #[must_use]
    pub fn entity_key(&self) -> EntityKey {
        EntityKey {
            category: self.category,
            entity_id: self.entity_id.clone(),
        }
    }

    /// Validate schema version, category consistency, and Tier-C/Tier-B firewall rules.
    pub fn validate(&self) -> Result<(), SyncError> {
        if self.schema_version != SYNC_SCHEMA_VERSION {
            return Err(SyncError::InvalidOp(format!(
                "unsupported sync op schema_version {} (expected {SYNC_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if let Some(expected) = self.payload.expected_category()
            && expected != self.category
        {
            return Err(SyncError::InvalidOp(format!(
                "payload expects category {expected:?}, got {:?}",
                self.category
            )));
        }
        TrustBoundaryFirewall::validate_sync_op(self)
    }
}
