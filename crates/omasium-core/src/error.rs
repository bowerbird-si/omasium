//! Typed error enum for `omasium-core` state transitions and invariants.

use crate::id::{BatchId, FolderId, PinId, ProfileId, SplitPairId, TabId, WindowId, WorkspaceId};
use crate::lifecycle::ProtectionReason;
use omasium_engine::EngineError;
use thiserror::Error;

/// Errors returned by [`crate::BrowserState`] operations.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CoreError {
    #[error("duplicate browser identity {0}")]
    DuplicateId(String),
    #[error("unknown window {0}")]
    UnknownWindow(WindowId),
    #[error("unknown tab {0}")]
    UnknownTab(TabId),
    #[error("unknown profile {0}")]
    UnknownProfile(ProfileId),
    #[error("unknown profile name '{0}'")]
    UnknownProfileName(String),
    #[error("unknown workspace {0}")]
    UnknownWorkspace(WorkspaceId),
    #[error("unknown pin {0}")]
    UnknownPin(PinId),
    #[error("unknown folder {0}")]
    UnknownFolder(FolderId),
    #[error("unknown split pair {0}")]
    UnknownSplitPair(SplitPairId),
    #[error("unknown organization batch {0}")]
    UnknownBatch(BatchId),
    #[error("duplicate profile name '{0}'")]
    DuplicateProfileName(String),
    #[error("duplicate workspace name '{0}'")]
    DuplicateWorkspaceName(String),
    #[error("invalid name: {0}")]
    InvalidName(String),
    #[error("cannot delete the default Main profile")]
    CannotDeleteDefaultProfile,
    #[error("cannot delete profile {profile_id}: still referenced by {tab_count} open tab(s)")]
    ProfileInUse {
        profile_id: ProfileId,
        tab_count: usize,
    },
    #[error("pinned folder depth cap exceeded (maximum depth is {max_depth})")]
    FolderDepthExceeded { max_depth: u8 },
    #[error("moving folder {folder_id} under {target_parent_id} would create a cycle")]
    FolderCycle {
        folder_id: FolderId,
        target_parent_id: FolderId,
    },
    #[error("scope mismatch: expected {expected}, got {actual}")]
    ScopeMismatch { expected: String, actual: String },
    #[error("global pin limit reached (maximum {max})")]
    GlobalPinLimitReached { max: usize },
    #[error("cannot split tab {0} with itself")]
    CannotSplitSameTab(TabId),
    #[error("tab {0} is already part of a split pair")]
    AlreadyInSplit(TabId),
    #[error("window {0} does not currently display a split")]
    WindowNotSplit(WindowId),
    #[error("window {0} already displays a 2-pane split (hard cap is 2 panes)")]
    WindowAlreadySplit(WindowId),
    #[error("window {0} has no active tab to split with")]
    WindowEmpty(WindowId),
    #[error("tab {tab_id} does not belong to window {window_id}")]
    TabNotInWindow { tab_id: TabId, window_id: WindowId },
    #[error(
        "cannot move tab {tab_id} across private/ordinary window boundary into {target_window_id}"
    )]
    PrivacyBoundaryViolation {
        tab_id: TabId,
        target_window_id: WindowId,
    },
    #[error("cannot stash tabs from private window {0}")]
    PrivateWindowCannotStash(WindowId),
    #[error("tab {tab_id} is protected from this operation: {reasons:?}")]
    TabProtected {
        tab_id: TabId,
        reasons: Vec<ProtectionReason>,
    },
    #[error("tab {0} is not currently live")]
    TabNotLive(TabId),
    #[error("no organization transaction available to undo")]
    NothingToUndo,
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
}
