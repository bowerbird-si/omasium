//! Pure-Rust, headless-testable browser state machine for Omasium.
//!
//! Owns windows, ordered tabs, MRU focus order, `opener_tab_id` parent
//! tracking, profiles (`Main` default + named profiles + ephemeral private),
//! optional named workspaces & project links, Pins, Pinned Folders (depth <= 2),
//! Global Pins, bounded 2-pane splits (`ContentSlot`), Quick Stash with atomic
//! undo, and the tiered `T0`–`T5` RAM lifecycle controller.

pub mod clock;
pub mod error;
pub mod id;
pub mod lifecycle;
pub mod organization;
pub mod profile;
pub mod split;
pub mod state;
pub mod tab;
pub mod window;

pub use clock::{Clock, FakeClock, SystemClock};
pub use error::CoreError;
pub use id::{
    BatchId, FolderId, PinId, ProfileId, SplitPairId, TabId, Ulid, UlidError, UlidGenerator,
    WindowId, WorkspaceId,
};
pub use lifecycle::{
    HibernateRecord, LifecycleTickReport, MemoryPolicy, PendingLifecycleOp, ProtectionReason,
    TabLifecycleState, TabLifecycleTier,
};
pub use organization::{
    BatchOutcome, CleanupMode, CleanupPolicy, ColdFolderRestoreResult, ColdFolderRestoreSpec,
    ColdPinSpec, DEFAULT_GLOBAL_PINS_MAX, Folder, FolderKind, GlobalPin, MAX_FOLDER_DEPTH,
    OrgBatchStep, OrgOp, OrgScope, OrgTransaction, Pin, StashOutcome,
};
pub use profile::{
    DEFAULT_PROFILE_NAME, DesktopMapping, Profile, ProfileKind, ProjectLink, Workspace,
};
pub use split::{
    AttachMode, ContentSlot, DEFAULT_SPLIT_RATIO, MAX_SPLIT_RATIO, MIN_SPLIT_RATIO, SplitAxis,
    SplitOptions, SplitPair, SplitPane, clamp_split_ratio,
};
pub use state::{BrowserConfig, BrowserState, EventProcessReport, OpenTabOptions};
pub use tab::Tab;
pub use window::{MruCycleState, RailEntry, Window, WindowKind};
