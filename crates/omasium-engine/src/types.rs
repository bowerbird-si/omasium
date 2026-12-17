//! Typed public engine contract types with zero CEF or native handle leakage.

use crate::ulid::{Ulid, UlidError};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// Stable ULID-backed browser profile identity shared between `omasium-engine`
/// and `omasium-core`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProfileId(Ulid);

impl ProfileId {
    #[must_use]
    pub const fn from_ulid(ulid: Ulid) -> Self {
        Self(ulid)
    }

    #[must_use]
    pub const fn as_ulid(self) -> Ulid {
        self.0
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "prof_{}", self.0)
    }
}

impl fmt::Debug for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProfileId({})", self.0)
    }
}

impl FromStr for ProfileId {
    type Err = UlidError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let raw = s.strip_prefix("prof_").unwrap_or(s);
        Ulid::from_str(raw).map(Self)
    }
}

/// Opaque engine-allocated request context handle (one per persistent profile,
/// one ephemeral context per private session, or one isolated external worker).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextId(u64);

impl ContextId {
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ContextId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ctx_{}", self.0)
    }
}

/// Opaque engine-allocated live view (browser instance) handle.
///
/// Separate from `TabId`: hibernated (`T4`) and cold (`T5`) tabs hold no
/// `ViewId`, and waking them allocates a fresh `ViewId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ViewId(u64);

impl ViewId {
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ViewId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "view_{}", self.0)
    }
}

/// Strictly monotonic committed document identity.
///
/// Every committed main-frame navigation allocates a fresh `DocumentId`, even
/// when the URL is unchanged (e.g. reload or same-URL navigation), so stale
/// input and delayed navigation updates are rejected reliably.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DocumentId(u64);

impl DocumentId {
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DocumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "doc_{}", self.0)
    }
}

/// Isolation boundary and storage lifetime for an engine request context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextKind {
    /// Persistent human profile backed by a dedicated per-profile storage key.
    Persistent { storage_key: String },
    /// Ephemeral private session with no persistent cookies or cache.
    Private,
    /// Separately confined disposable worker context for external automation.
    ExternalWorker,
}

/// Specification used to create an engine request context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSpec {
    pub profile_id: ProfileId,
    pub kind: ContextKind,
}

/// Logical viewport geometry and device pixel scale for an off-screen view.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportGeometry {
    pub width_logical: u32,
    pub height_logical: u32,
    pub scale_factor: f32,
}

impl Default for ViewportGeometry {
    fn default() -> Self {
        Self {
            width_logical: 1280,
            height_logical: 800,
            scale_factor: 1.0,
        }
    }
}

/// Specification used to create a new live engine view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateViewSpec {
    pub context_id: ContextId,
    pub initial_url: Option<String>,
    pub geometry: ViewportGeometry,
    pub initially_hidden: bool,
}

/// Web page lifecycle target for `Page.setWebLifecycleState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebLifecycleState {
    Active,
    Frozen,
}

/// Close strategy for a live browser view (`docs/memory.md` §2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseMode {
    /// Cooperative `CloseBrowser(false)` — allows `beforeunload` checks and
    /// background cancellation. Required for routine hibernation.
    Cooperative,
    /// Forced `CloseBrowser(true)` — bypasses `beforeunload`. Reserved for
    /// explicit destructive teardown, never routine reclamation.
    Forced,
}

/// Typed lifecycle operations dispatched from `omasium-core` to an [`crate::Engine`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum TabLifecycleOp {
    /// Reveal the view (`WasHidden(false)`) and resume frame presentation.
    Show,
    /// Hide the view (`WasHidden(true)`) and retire presentation surfaces.
    Hide,
    /// Grant or revoke page keyboard focus independently of visibility.
    SetFocus(bool),
    /// Request `Page.setWebLifecycleState` (`frozen` or `active`) guarded by an
    /// activity revision so stale background freeze commands are rejected.
    SetWebLifecycleState {
        state: WebLifecycleState,
        expected_revision: u64,
    },
    /// Request browser closure (`CloseBrowser(false)` for cooperative close or
    /// `CloseBrowser(true)` for forced teardown), guarded by activity revision.
    Close {
        mode: CloseMode,
        expected_revision: u64,
    },
    /// Adjust off-screen paint cadence (Hz) for visible unfocused views.
    SetFrameRate(u32),
    /// Update logical viewport geometry and scale factor.
    Resize(ViewportGeometry),
}

/// Classification of a committed main-frame navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NavigationKind {
    Initial,
    Standard,
    Reload,
    SameUrl,
    HistoryTraversal,
    Redirect,
}

/// Committed main-frame navigation event emitted by the engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationCommit {
    pub view_id: ViewId,
    pub document_id: DocumentId,
    pub url: String,
    pub title: String,
    pub kind: NavigationKind,
    pub is_main_frame: bool,
    pub has_post_data: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub http_status: Option<u16>,
}

/// Reason a renderer process exited unexpectedly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RendererExitReason {
    Crashed,
    Killed,
    Oom,
    AbnormalTermination,
}

/// Response to a pending `BeforeUnloadRequested` prompt (`docs/memory.md` §2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BeforeUnloadDecision {
    /// Cancel a background `beforeunload` dialog via `Continue(false, "")` and
    /// mark the tab protected.
    CancelAndProtect,
    /// Proceed with closing the view.
    Proceed,
}

/// High-level typed page input events bound to a specific [`DocumentId`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    KeyPress { key: String },
    TextInsert { text: String },
    PointerClick { x: i32, y: i32 },
    Scroll { delta_x: i32, delta_y: i32 },
}

/// Engine capability flags reported independently of session permissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineCapabilities {
    pub supports_web_lifecycle_freeze: bool,
    pub supports_cooperative_close: bool,
    pub supports_accessibility_tree: bool,
    pub supports_accelerated_surfaces: bool,
    pub supports_isolated_workers: bool,
}

impl Default for EngineCapabilities {
    fn default() -> Self {
        Self {
            supports_web_lifecycle_freeze: true,
            supports_cooperative_close: true,
            supports_accessibility_tree: true,
            supports_accelerated_surfaces: true,
            supports_isolated_workers: true,
        }
    }
}

/// Typed asynchronous events produced by an engine implementation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum EngineEvent {
    ViewCreated {
        view_id: ViewId,
        context_id: ContextId,
    },
    NavigationStarted {
        view_id: ViewId,
        url: String,
    },
    NavigationCommitted(NavigationCommit),
    NavigationFailed {
        view_id: ViewId,
        url: String,
        error_code: i32,
        reason: String,
    },
    TitleChanged {
        view_id: ViewId,
        document_id: DocumentId,
        title: String,
    },
    LoadingStateChanged {
        view_id: ViewId,
        document_id: Option<DocumentId>,
        is_loading: bool,
    },
    VisibilityChanged {
        view_id: ViewId,
        hidden: bool,
    },
    WebLifecycleStateChanged {
        view_id: ViewId,
        document_id: Option<DocumentId>,
        state: WebLifecycleState,
        revision: u64,
    },
    LifecycleOpRejectedStale {
        view_id: ViewId,
        op: TabLifecycleOp,
        current_revision: u64,
    },
    BeforeUnloadRequested {
        view_id: ViewId,
        document_id: Option<DocumentId>,
        is_reload: bool,
    },
    BeforeUnloadCancelled {
        view_id: ViewId,
        document_id: Option<DocumentId>,
    },
    ViewClosing {
        view_id: ViewId,
    },
    ViewClosed {
        view_id: ViewId,
    },
    RendererExited {
        view_id: ViewId,
        document_id: Option<DocumentId>,
        reason: RendererExitReason,
    },
    HostCrashed {
        incarnation: u64,
        affected_views: Vec<ViewId>,
    },
    MediaActivityChanged {
        view_id: ViewId,
        audible: bool,
        webrtc_active: bool,
        pip_active: bool,
    },
    DownloadStateChanged {
        view_id: ViewId,
        download_id: u64,
        active: bool,
    },
    DraftHintChanged {
        view_id: ViewId,
        document_id: DocumentId,
        possibly_dirty: bool,
    },
}

/// Errors returned synchronously by [`crate::Engine`] methods.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EngineError {
    #[error("unknown engine context {0}")]
    UnknownContext(ContextId),
    #[error("context {context_id} still has {active_views} active view(s)")]
    ContextHasActiveViews {
        context_id: ContextId,
        active_views: usize,
    },
    #[error("unknown engine view {0}")]
    UnknownView(ViewId),
    #[error("view {0} is already closing")]
    ViewAlreadyClosing(ViewId),
    #[error("view {0} is already closed")]
    ViewClosed(ViewId),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("stale document for view {view_id}: expected {expected}, current is {actual:?}")]
    StaleDocument {
        view_id: ViewId,
        expected: DocumentId,
        actual: Option<DocumentId>,
    },
    #[error(
        "stale activity revision for view {view_id}: command had {command_revision}, current is {current_revision}"
    )]
    StaleActivityRevision {
        view_id: ViewId,
        command_revision: u64,
        current_revision: u64,
    },
    #[error("invalid lifecycle transition for view {view_id}: {reason}")]
    InvalidLifecycleTransition { view_id: ViewId, reason: String },
    #[error("no pending beforeunload prompt for view {0}")]
    NoPendingBeforeUnload(ViewId),
    #[error("cannot traverse history for view {view_id}: {direction} unavailable")]
    HistoryUnavailable {
        view_id: ViewId,
        direction: &'static str,
    },
    #[error("unsupported engine operation: {0}")]
    Unsupported(String),
    #[error("engine unavailable: {0}")]
    EngineUnavailable(String),
    #[error("engine error: {0}")]
    Internal(String),
}
