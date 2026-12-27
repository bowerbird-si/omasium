//! Tab organization primitives (`docs/organization.md`):
//! - Pins with independent `home_url` and `current_url` + `reset_pin`
//! - Pinned Folders with hard depth cap `<= 2`, collapse/expand, and cold metadata restore
//! - Profile-bound bounded Global Pins
//! - Manual Quick Stash + atomic undoable organization transactions (`undo`)

use crate::id::{BatchId, FolderId, PinId, ProfileId, TabId, WindowId, WorkspaceId};
use crate::lifecycle::ProtectionReason;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

/// Hard maximum nesting depth for Pinned Folders (`docs/organization.md` §2).
///
/// Depth 1 = top-level folder, depth 2 = child folder inside a top-level folder.
pub const MAX_FOLDER_DEPTH: u8 = 2;

/// Default upper bound on Global Pin tiles across workspaces (`docs/organization.md` §6).
pub const DEFAULT_GLOBAL_PINS_MAX: usize = 6;

/// Ownership scope for Pins and Pinned Folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OrgScope {
    /// Shared across all windows viewing the named workspace.
    Workspace(WorkspaceId),
    /// Window-local persistent pins/folders for plain (non-workspace) windows.
    Window(WindowId),
}

impl fmt::Display for OrgScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(id) => write!(f, "workspace({id})"),
            Self::Window(id) => write!(f, "window({id})"),
        }
    }
}

/// Kind of Pinned Folder (`docs/organization.md` §6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderKind {
    #[default]
    Pinned,
    Stashed,
    Dynamic,
}

/// Collapsible folder in the vertical rail (hard depth cap `<= 2`).
///
/// - [`FolderKind::Pinned`]: pinned section folder holding persistent [`PinId`]s.
/// - [`FolderKind::Dynamic`]: open-tabs group folder holding live/cold [`TabId`]s.
/// - [`FolderKind::Stashed`]: collapsed quick-stash folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub scope: OrgScope,
    pub parent_folder_id: Option<FolderId>,
    pub title: String,
    pub kind: FolderKind,
    pub collapsed: bool,
    pub child_folders: Vec<FolderId>,
    pub pins: Vec<PinId>,
    #[serde(default)]
    pub tabs: Vec<TabId>,
}

/// Persistent pin inside a workspace/window or Pinned Folder.
///
/// Remembers `home_url` and `current_url` independently. When `tab_id` is
/// `None`, the pin is zero-RAM cold metadata (`T5`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub id: PinId,
    pub scope: OrgScope,
    pub folder_id: Option<FolderId>,
    pub title: String,
    pub home_url: String,
    pub current_url: String,
    pub profile_id: ProfileId,
    pub tab_id: Option<TabId>,
}

impl Pin {
    /// Whether this pin currently consumes zero Chromium views (cold metadata).
    #[must_use]
    pub const fn is_cold(&self) -> bool {
        self.tab_id.is_none()
    }

    /// Whether the pin has navigated away from its saved `home_url`.
    #[must_use]
    pub fn has_drifted(&self) -> bool {
        self.current_url != self.home_url
    }
}

/// Profile-bound Global Pin reachable across every workspace (`docs/organization.md` §1).
///
/// Switching workspaces never changes a Global Pin's bound `profile_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalPin {
    pub id: PinId,
    pub profile_id: ProfileId,
    pub title: String,
    pub home_url: String,
    pub current_url: String,
    pub tab_id: Option<TabId>,
}

impl GlobalPin {
    #[must_use]
    pub const fn is_cold(&self) -> bool {
        self.tab_id.is_none()
    }

    #[must_use]
    pub fn has_drifted(&self) -> bool {
        self.current_url != self.home_url
    }
}

/// Tab cleanup mode (`docs/organization.md` §3). Default is [`CleanupMode::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CleanupMode {
    /// Never auto-archive or auto-stash ordinary tabs (default).
    #[default]
    Off,
    /// Sweep eligible idle ordinary tabs into a dated collapsed folder.
    StashToFolder,
    /// Move eligible idle ordinary tabs into the searchable local Archive view.
    Archive,
}

/// Configurable cleanup policy (manual by default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPolicy {
    pub mode: CleanupMode,
    pub after: Option<Duration>,
    pub protect_splits: bool,
}

impl Default for CleanupPolicy {
    fn default() -> Self {
        Self {
            mode: CleanupMode::Off,
            after: Some(Duration::from_secs(24 * 3600)),
            protect_splits: true,
        }
    }
}

/// Specification for restoring a cold pin (`0 MiB` metadata, no engine view).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdPinSpec {
    pub title: String,
    pub home_url: String,
    pub current_url: Option<String>,
    pub profile_id: ProfileId,
}

/// Specification for restoring a cold Pinned Folder hierarchy (depth `<= 2`,
/// zero engine views created).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdFolderRestoreSpec {
    pub title: String,
    pub kind: FolderKind,
    pub collapsed: bool,
    pub pins: Vec<ColdPinSpec>,
    pub child_folders: Vec<ColdFolderRestoreSpec>,
}

/// Result of restoring a cold folder tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdFolderRestoreResult {
    pub root_folder_id: FolderId,
    pub all_folder_ids: Vec<FolderId>,
    pub created_pin_ids: Vec<PinId>,
}

/// Result of a manual [`crate::BrowserState::quick_stash`] invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashOutcome {
    pub batch_id: BatchId,
    pub folder_id: FolderId,
    pub stashed_tabs: Vec<TabId>,
    pub skipped_protected: Vec<(TabId, Vec<ProtectionReason>)>,
}

/// Individual operation inside an atomic, undoable organization batch
/// (`organization.apply` / `organization.undo`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrgOp {
    CreateFolder {
        scope: OrgScope,
        parent_folder_id: Option<FolderId>,
        title: String,
        kind: FolderKind,
        collapsed: bool,
    },
    RenameFolder {
        folder_id: FolderId,
        new_title: String,
    },
    MoveFolder {
        folder_id: FolderId,
        new_parent: Option<FolderId>,
    },
    ReorderFolder {
        folder_id: FolderId,
        new_index: usize,
    },
    ToggleFolder {
        folder_id: FolderId,
        collapsed: bool,
    },
    DeleteFolder {
        folder_id: FolderId,
    },
    MoveTabToFolder {
        tab_id: TabId,
        target_folder: Option<FolderId>,
    },
    AddPin {
        scope: OrgScope,
        folder_id: Option<FolderId>,
        title: String,
        home_url: String,
        profile_id: ProfileId,
    },
    RemovePin {
        pin_id: PinId,
    },
    MovePin {
        pin_id: PinId,
        target_folder: Option<FolderId>,
    },
    PinTab {
        tab_id: TabId,
        folder_id: Option<FolderId>,
    },
    UnpinTab {
        pin_id: PinId,
    },
    ReorderTab {
        window_id: WindowId,
        tab_id: TabId,
        new_index: usize,
    },
    QuickStash {
        window_id: WindowId,
        label: Option<String>,
    },
}

/// High-level batch step supporting intra-batch string references (`ref_name`)
/// so a single atomic `organization.apply` transaction can create folders and
/// immediately move tabs or nest/reorder folders inside them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrgBatchStep {
    CreateFolder {
        scope: OrgScope,
        parent_folder_id: Option<FolderId>,
        parent_ref: Option<String>,
        title: String,
        kind: FolderKind,
        collapsed: bool,
        ref_name: Option<String>,
    },
    RenameFolder {
        folder_id: Option<FolderId>,
        folder_ref: Option<String>,
        new_title: String,
    },
    MoveFolder {
        folder_id: Option<FolderId>,
        folder_ref: Option<String>,
        new_parent: Option<FolderId>,
        new_parent_ref: Option<String>,
    },
    ReorderFolder {
        folder_id: Option<FolderId>,
        folder_ref: Option<String>,
        new_index: usize,
    },
    ToggleFolder {
        folder_id: Option<FolderId>,
        folder_ref: Option<String>,
        collapsed: bool,
    },
    MoveTabToFolder {
        tab_id: TabId,
        target_folder: Option<FolderId>,
        target_folder_ref: Option<String>,
    },
    ReorderTab {
        window_id: WindowId,
        tab_id: TabId,
        new_index: usize,
    },
    Raw(OrgOp),
}

/// Outcome of applying (or dry-running) an atomic organization batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    /// Assigned transaction ID (`None` when `dry_run = true`).
    pub batch_id: Option<BatchId>,
    pub dry_run: bool,
    pub created_folders: Vec<FolderId>,
    pub created_pins: Vec<PinId>,
    pub stashed_tabs: Vec<TabId>,
    pub skipped_protected: Vec<(TabId, Vec<ProtectionReason>)>,
}

/// Snapshot of a stashed tab used to restore it cleanly on atomic undo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StashedTabRestore {
    pub tab_id: TabId,
    pub original_index: usize,
    pub profile_id: ProfileId,
    pub opener_tab_id: Option<TabId>,
    pub current_url: String,
    pub title: String,
    pub pin_id: PinId,
}

/// Exact inverse step stored in an [`OrgTransaction`] for scoped atomic undo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InverseOrgOp {
    RemoveCreatedFolder {
        folder_id: FolderId,
    },
    RestoreFolderTitle {
        folder_id: FolderId,
        old_title: String,
    },
    RestoreFolderParent {
        folder_id: FolderId,
        old_parent: Option<FolderId>,
        old_index: usize,
    },
    RestoreFolderOrder {
        folder_id: FolderId,
        scope: OrgScope,
        parent: Option<FolderId>,
        old_index: usize,
    },
    RestoreFolderCollapsed {
        folder_id: FolderId,
        old_collapsed: bool,
    },
    RestoreDeletedFolder {
        folders: Vec<(Folder, usize)>,
        pins: Vec<(Pin, usize)>,
    },
    RestoreTabFolder {
        tab_id: TabId,
        old_folder: Option<FolderId>,
        old_folder_index: Option<usize>,
        old_pin: Option<(Pin, usize)>,
        created_pin_id: Option<PinId>,
    },
    RemoveCreatedPin {
        pin_id: PinId,
    },
    RestoreRemovedPin {
        pin: Pin,
        old_index: usize,
    },
    RestorePinFolder {
        pin_id: PinId,
        old_folder: Option<FolderId>,
        old_index: usize,
    },
    UndoPinTab {
        pin_id: PinId,
        tab_id: TabId,
    },
    UndoUnpinTab {
        pin: Pin,
        old_index: usize,
        tab_id: Option<TabId>,
    },
    RestoreTabOrder {
        window_id: WindowId,
        tab_id: TabId,
        old_index: usize,
    },
    UndoQuickStash {
        window_id: WindowId,
        folder_id: FolderId,
        entries: Vec<StashedTabRestore>,
    },
}

/// Recorded atomic organization transaction held in the bounded undo log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrgTransaction {
    pub batch_id: BatchId,
    pub label: String,
    pub created_at_ms: u64,
    pub(crate) inverse_ops: Vec<InverseOrgOp>,
}

impl OrgTransaction {
    /// Number of recorded inverse steps in this transaction.
    #[must_use]
    pub fn op_count(&self) -> usize {
        self.inverse_ops.len()
    }
}
