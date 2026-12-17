//! Ordered session snapshot types and restoration summaries.
//!
//! Strictly excludes Private windows/tabs, active loans, and active grants.

use crate::hlc::HlcTimestamp;
use omasium_core::{
    BrowserState, CleanupPolicy, DesktopMapping, FolderId, FolderKind, PinId, ProfileId,
    ProjectLink, SplitAxis, SplitPairId, SplitPane, TabId, WindowId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Persisted human profile snapshot row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedProfile {
    pub id: ProfileId,
    pub name: String,
    pub storage_key: Option<String>,
    pub is_default: bool,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted named workspace snapshot row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWorkspace {
    pub id: WorkspaceId,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    pub assigned_profile_id: Option<ProfileId>,
    pub project_link: Option<ProjectLink>,
    pub desktop_mapping: Option<DesktopMapping>,
    pub cleanup_override: Option<CleanupPolicy>,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted ordinary or detached window snapshot row (Private windows excluded).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub id: WindowId,
    pub is_detached: bool,
    pub source_window_id: Option<WindowId>,
    pub workspace_id: Option<WorkspaceId>,
    pub rail_folded: bool,
    pub is_focused: bool,
    pub active_slot_kind: String,
    pub active_tab_id: Option<TabId>,
    pub active_split_pair_id: Option<SplitPairId>,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted ordinary tab snapshot row (Private tabs, loans, and grants excluded).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    pub id: TabId,
    pub window_id: WindowId,
    pub profile_id: ProfileId,
    pub opener_tab_id: Option<TabId>,
    pub pin_id: Option<PinId>,
    pub global_pin_id: Option<PinId>,
    pub split_pair_id: Option<SplitPairId>,
    pub folder_id: Option<FolderId>,
    pub url: String,
    pub home_url: Option<String>,
    pub title: String,
    pub zoom: f32,
    pub scroll_y: f32,
    pub sort_key: String,
    pub mru_rank: usize,
    pub hlc_ts: HlcTimestamp,
}

/// Scope classification for persisted folders and pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedScope {
    Workspace(WorkspaceId),
    Window(WindowId),
}

/// Persisted Pinned Folder snapshot row (depth <= 2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFolder {
    pub id: FolderId,
    pub scope: SavedScope,
    pub parent_folder_id: Option<FolderId>,
    pub title: String,
    pub kind: FolderKind,
    pub collapsed: bool,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted Pin snapshot row (preserves independent `home_url` and `current_url`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPin {
    pub id: PinId,
    pub scope: SavedScope,
    pub folder_id: Option<FolderId>,
    pub profile_id: ProfileId,
    pub title: String,
    pub home_url: String,
    pub current_url: String,
    pub tab_id: Option<TabId>,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted Global Pin snapshot row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedGlobalPin {
    pub id: PinId,
    pub profile_id: ProfileId,
    pub title: String,
    pub home_url: String,
    pub current_url: String,
    pub tab_id: Option<TabId>,
    pub sort_key: String,
    pub hlc_ts: HlcTimestamp,
}

/// Persisted bounded 2-pane split pair snapshot row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSplitPair {
    pub id: SplitPairId,
    pub window_id: WindowId,
    pub axis: SplitAxis,
    pub ratio: f32,
    pub primary_tab_id: TabId,
    pub secondary_tab_id: TabId,
    pub last_focused: SplitPane,
    pub pinned: bool,
    pub hlc_ts: HlcTimestamp,
}

/// Complete ordered non-private session snapshot loaded from SQLite.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub profiles: Vec<SavedProfile>,
    pub workspaces: Vec<SavedWorkspace>,
    pub windows: Vec<SavedWindow>,
    pub tabs: Vec<SavedTab>,
    pub folders: Vec<SavedFolder>,
    pub pins: Vec<SavedPin>,
    pub global_pins: Vec<SavedGlobalPin>,
    pub split_pairs: Vec<SavedSplitPair>,
}

/// Summary returned after atomically saving a session snapshot to SQLite.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub profiles_saved: usize,
    pub workspaces_saved: usize,
    pub windows_saved: usize,
    pub tabs_saved: usize,
    pub folders_saved: usize,
    pub pins_saved: usize,
    pub global_pins_saved: usize,
    pub split_pairs_saved: usize,
    pub excluded_private_windows: usize,
    pub excluded_private_tabs: usize,
    pub excluded_loans_and_grants: usize,
}

/// Split pair restored or staged during [`crate::Store::restore_browser_state`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RestoredSplitPair {
    pub saved_pair_id: SplitPairId,
    pub restored_pair_id: Option<SplitPairId>,
    pub window_id: WindowId,
    pub axis: SplitAxis,
    pub ratio: f32,
    pub primary_tab_id: TabId,
    pub secondary_tab_id: TabId,
    pub last_focused: SplitPane,
    pub pinned: bool,
}

/// Result of restoring a persisted [`SessionSnapshot`] into a fresh [`BrowserState`].
#[derive(Debug)]
pub struct RestoredSession {
    pub state: BrowserState,
    pub profile_id_map: BTreeMap<ProfileId, ProfileId>,
    pub workspace_id_map: BTreeMap<WorkspaceId, WorkspaceId>,
    pub window_id_map: BTreeMap<WindowId, WindowId>,
    pub tab_id_map: BTreeMap<TabId, TabId>,
    pub folder_id_map: BTreeMap<FolderId, FolderId>,
    pub pin_id_map: BTreeMap<PinId, PinId>,
    pub split_pairs: Vec<RestoredSplitPair>,
}
