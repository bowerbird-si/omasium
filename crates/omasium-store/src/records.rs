//! Sync-ready domain records (bookmarks, reading list, owner-only notes metadata,
//! Shield overrides, downloads, visited history, and FTS5 search hits).

use crate::hlc::HlcTimestamp;
use omasium_core::{PinId, ProfileId, Ulid, WorkspaceId};
use serde::{Deserialize, Serialize};

/// Saved flat bookmark record (`bookmarks` table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkRecord {
    pub id: Ulid,
    pub profile_id: ProfileId,
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    pub path_tags: String,
    pub sort_key: String,
    pub created_at_ms: i64,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Reading List item lifecycle status (`docs/reader.md` §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingStatus {
    Unread,
    Reading,
    Archived,
}

impl ReadingStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Reading => "reading",
            Self::Archived => "archived",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unread" => Some(Self::Unread),
            "reading" => Some(Self::Reading),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

/// Reading List metadata record (`reading_list` table + `reading_fts`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingItemRecord {
    pub id: Ulid,
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    pub site: String,
    pub author: Option<String>,
    pub file_path: String,
    pub content_sha256: String,
    pub status: ReadingStatus,
    pub scroll_pct: f32,
    pub word_count: u32,
    pub tags: Vec<String>,
    pub saved_at_ms: i64,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Scope of an owner-only Markdown note (`docs/right-panel.md` §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteScopeKind {
    Page,
    Workspace,
}

impl NoteScopeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Workspace => "workspace",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "page" => Some(Self::Page),
            "workspace" => Some(Self::Workspace),
            _ => None,
        }
    }
}

/// Owner-only Markdown note metadata record (`notes_meta` table + `notes_fts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteMetaRecord {
    pub id: Ulid,
    pub scope_kind: NoteScopeKind,
    pub canonical_url: Option<String>,
    pub pin_id: Option<PinId>,
    pub workspace_id: Option<WorkspaceId>,
    pub file_path: String,
    pub title: String,
    pub content_sha256: String,
    pub updated_at_ms: i64,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Per-host Shield posture (`docs/shield.md` §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldMode {
    Off,
    Standard,
    Strict,
}

impl ShieldMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::Strict => "strict",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "standard" => Some(Self::Standard),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }
}

/// Per-host Shield override record (`shield_overrides` table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldOverrideRecord {
    pub id: Ulid,
    pub host: String,
    pub mode: ShieldMode,
    pub allowed_hosts: Vec<String>,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Download transfer state (`docs/downloads-media.md` §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    InProgress,
    Paused,
    Completed,
    Cancelled,
    Failed,
}

impl DownloadState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "in_progress" => Some(Self::InProgress),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "cancelled" => Some(Self::Cancelled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Non-private download archive record (`downloads` table).
///
/// Private-window downloads MUST NEVER be inserted here (`docs/downloads-media.md` §1.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: Ulid,
    pub profile_id: ProfileId,
    pub url: String,
    pub target_path: String,
    pub filename: String,
    pub mime_type: Option<String>,
    pub total_bytes: Option<i64>,
    pub received_bytes: i64,
    pub state: DownloadState,
    pub started_at_ms: i64,
    pub completed_at_ms: Option<i64>,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Cleaned ordinary visit record (`visited_history` + `visited_fts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisitedHistoryRecord {
    pub id: Ulid,
    pub profile_id: ProfileId,
    pub workspace_id: Option<WorkspaceId>,
    pub url: String,
    pub host: String,
    pub title: String,
    pub excerpt: String,
    pub visited_at_ms: i64,
    pub hlc_ts: HlcTimestamp,
    pub deleted_at: Option<HlcTimestamp>,
}

/// Persisted per-profile per-origin site permission decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SitePermissionDecision {
    Allow,
    Deny,
}

impl SitePermissionDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// Persisted site permission entry (`site_permissions` table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SitePermissionRecord {
    pub profile_id: String,
    pub origin: String,
    pub permission: String,
    pub decision: SitePermissionDecision,
    pub updated_at_ms: i64,
}

/// Ranked FTS5 search hit returned from `visited_fts`, `reading_fts`, or `notes_fts`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: Ulid,
    pub title: String,
    pub url_or_scope: String,
    pub rank: f64,
}
