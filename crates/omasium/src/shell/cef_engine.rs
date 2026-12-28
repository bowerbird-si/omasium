//! Live `omasium-core::BrowserState` + `omasium-engine::Engine` +
//! `omasium-store::Store` controller for the GPUI multi-tab browser shell
//! (`BWB-1495`).
//!
//! Pure Rust with zero GPUI or `libcef` handles so every multi-tab transition,
//! `opener_tab_id` focus return, MRU cycle, reopen stack, E4 hide/retire effect
//! sequence, and SQLite persistence round-trip is deterministically unit tested.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_GLOBAL_VIEW_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GLOBAL_AUX_VIEW_ID: AtomicU64 = AtomicU64::new(1 << 40);
use std::time::{Duration, Instant};

use omasium::Route;
use omasium_config::{MemoryConfig, ReadingListConfig, WorkspaceConfig};
use omasium_core::{
    AttachMode, BrowserConfig, BrowserState, ContentSlot, CoreError, DesktopMapping, Folder,
    FolderId, FolderKind, MruCycleState, OpenTabOptions, OrgScope, Pin, PinId, ProfileId,
    ProjectLink, RailEntry, SplitAxis, SplitOptions, SplitPane, SystemClock, Tab, TabId,
    TabLifecycleTier, Ulid, UlidGenerator, WindowId, WorkspaceId,
};
use omasium_engine::{
    BeforeUnloadDecision, CloseMode, ContextId, ContextKind, ContextSpec, CreateViewSpec,
    DocumentId, Engine, EngineCapabilities, EngineError, EngineEvent, InputEvent, NavigationCommit,
    NavigationKind, RendererExitReason, TabLifecycleOp, ViewId, WebLifecycleState,
};
use omasium_extract::ExtractResult;
use omasium_library::{
    AddBookmarkInput, BookmarkFilter, BookmarkLibrary, BookmarkToggleOutcome, LibraryError,
    NetscapeExportOptions, NetscapeImportOutcome, NetscapeParseOptions, ReadingDocument,
    ReadingListEntry, ReadingListFilter, ReadingListManager, SaveReadingRequest,
    collect_pinned_folders_from_state,
};
use omasium_ram::{
    BrowserMemoryStatus, LinuxMemorySource, MemoryPreset, RamEngine, RamPolicy, RamPolicyOverrides,
    RamTickReport, SystemMemorySource, TabMemoryExplanation, bytes_to_mib,
};
use omasium_store::{
    BookmarkRecord, DownloadRecord, DownloadState, NoteMetaRecord, ReadingItemRecord,
    ReadingStatus, ShieldMode as StoreShieldMode, ShieldOverrideRecord, SitePermissionDecision,
    SitePermissionRecord, Store, VisitedHistoryRecord,
};

use super::host_protocol::{
    CHILD_VIEW_BASE, HelperExtensionEvent, HostCommand, POPUP_VIEW_BASE, ShieldBlockedEntry,
    ShieldMode as WireShieldMode,
};
use super::origin::{canonical_url, host_from_url, tab_display_label};

/// Maximum entries retained in the per-window `Ctrl+Shift+T` recently-closed tab stack.
pub const MAX_CLOSED_TAB_STACK: usize = 32;

/// Return type of [`ShellController::apply_organization_steps`].
pub type OrgBatchApplyResult = (
    omasium_core::BatchOutcome,
    std::collections::BTreeMap<String, FolderId>,
    Vec<EngineEffect>,
);

/// Duration the transient Top Bar Download Pill lingers after completion (`docs/downloads-media.md` §1).
#[allow(dead_code)]
pub const DOWNLOAD_PILL_LINGER: Duration = Duration::from_secs(15);

/// Built-in GPUI pages plus navigable local (`omasium://`) and web (`http(s)://`) documents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Start,
    About,
    SurfaceTest,
    Web(Route),
}

impl Page {
    #[must_use]
    pub fn address(&self) -> &str {
        match self {
            Self::Start => "omasium://start",
            Self::About => "omasium://about",
            Self::SurfaceTest => "omasium://surface-test",
            Self::Web(route) => route.url(),
        }
    }

    #[must_use]
    pub fn default_title(&self) -> &str {
        match self {
            Self::Start => "Start",
            Self::About => "About Omasium",
            Self::SurfaceTest => "GPU Surface Test",
            Self::Web(Route::Journal) => "Journal",
            Self::Web(Route::Draft) => "Draft",
            Self::Web(Route::Geometry) => "Geometry",
            Self::Web(Route::Controls) => "Controls",
            Self::Web(Route::Web(url)) => url.as_str(),
        }
    }

    #[must_use]
    pub fn is_web(&self) -> bool {
        matches!(self, Self::Web(_))
    }

    /// Resolve user input from the address bar or CLI into a navigable [`Page`].
    #[must_use]
    pub fn resolve(text: &str) -> Option<Self> {
        Self::resolve_with_search(text, "https://duckduckgo.com/?q={query}")
    }

    pub fn resolve_with_search(text: &str, template: &str) -> Option<Self> {
        let trimmed = text.trim();
        for builtin in [Self::Start, Self::About, Self::SurfaceTest] {
            let address = builtin.address();
            if trimmed == address || address.strip_suffix('/') == Some(trimmed) {
                return Some(builtin);
            }
        }
        Route::from_input_with_search(trimmed, template).map(Self::Web)
    }

    /// Parse an already-validated URL (from `BrowserState` or persisted session) into a [`Page`].
    #[must_use]
    pub fn from_stored_url(url: &str) -> Self {
        let trimmed = url.trim();
        for builtin in [Self::Start, Self::About, Self::SurfaceTest] {
            let address = builtin.address();
            if trimmed == address || address.strip_suffix('/') == Some(trimmed) {
                return builtin;
            }
        }
        Route::resolve_navigable(trimmed)
            .or_else(|| Route::from_address_input(trimmed))
            .map(Self::Web)
            .unwrap_or(Self::Start)
    }
}

/// Concrete side effects produced by [`ShellEngine`] for the GPUI shell to
/// forward to the single shared `omasium-cef` helper process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEffect {
    CreateCefView {
        view_id: ViewId,
        route: Route,
        initially_hidden: bool,
    },
    NavigateCefView {
        view_id: ViewId,
        route: Route,
    },
    ReloadCefView {
        view_id: ViewId,
    },
    StopCefView {
        view_id: ViewId,
    },
    BackCefView {
        view_id: ViewId,
    },
    ForwardCefView {
        view_id: ViewId,
    },
    /// Hide or show a CEF view (`WasHidden`). Setting `hidden = true` MUST
    /// immediately retire the view's owned Vulkan GPU slot pool (Phase 3 E4).
    SetHidden {
        view_id: ViewId,
        hidden: bool,
    },
    SetFocus {
        view_id: ViewId,
        focused: bool,
    },
    /// Freeze or thaw a live CEF tab via CDP `Page.setWebLifecycleState` (Phase 3 E1;
    /// NEVER emits synthetic `Memory.simulatePressureNotification`).
    SetWebLifecycleState {
        view_id: ViewId,
        frozen: bool,
    },
    /// Answer an in-flight JavaScript `beforeunload` dialog on `view_id`.
    RespondBeforeUnload {
        view_id: ViewId,
        allow: bool,
    },
    CloseCefView {
        view_id: ViewId,
        forced: bool,
    },
}

/// Live cross-window tab payload transferred without closing or recreating the
/// backing `omasium-cef` browser view (`Wave C`).
#[derive(Clone, Debug)]
pub struct DetachedTabTransfer {
    pub tab_id: TabId,
    pub profile_id: ProfileId,
    pub url: String,
    pub title: String,
    pub view_id: Option<ViewId>,
    pub document_id: Option<DocumentId>,
    pub is_private: bool,
    pub profile_name: String,
    pub profile_storage_key: Option<String>,
    pub shield: Option<ViewShieldSnapshot>,
    pub audio: Option<ViewAudioState>,
    pub nav: Option<ViewNavState>,
}

#[derive(Clone, Debug)]
struct ViewEntry {
    context_id: ContextId,
    page: Page,
    cef_backed: bool,
    hidden: bool,
    focused: bool,
    activity_revision: u64,
    last_document_id: Option<DocumentId>,
}

/// Live [`omasium_engine::Engine`] implementation translating `BrowserState`
/// operations into typed [`EngineEffect`]s for the shared `omasium-cef` helper.
#[derive(Clone, Debug)]
pub struct ShellEngine {
    next_context_id: u64,
    next_view_id: u64,
    next_document_id: u64,
    contexts: BTreeMap<ContextId, ContextSpec>,
    views: BTreeMap<ViewId, ViewEntry>,
    effects: Vec<EngineEffect>,
    events: Vec<EngineEvent>,
    /// When `true` (live `omasium-cef` host attached), `SetWebLifecycleState` and
    /// `CloseMode::Cooperative` wait for real helper acknowledgements instead of
    /// committing optimistically.
    live_ack_mode: bool,
    /// View currently being detached live to another window (suppresses `CloseCefView`).
    detached_view_skip_close: Option<ViewId>,
    /// Pre-existing live CEF view being adopted by this window (suppresses `CreateCefView`).
    adopted_view_pending: Option<(ViewId, Option<DocumentId>)>,
}

impl Default for ShellEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellEngine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_context_id: 1,
            next_view_id: 1,
            next_document_id: 1,
            contexts: BTreeMap::new(),
            views: BTreeMap::new(),
            effects: Vec::new(),
            events: Vec::new(),
            live_ack_mode: false,
            detached_view_skip_close: None,
            adopted_view_pending: None,
        }
    }

    pub fn set_live_ack_mode(&mut self, enabled: bool) {
        self.live_ack_mode = enabled;
    }

    pub fn ack_web_lifecycle_state(&mut self, view_id: ViewId, frozen: bool, ok: bool) {
        let Some(entry) = self.views.get(&view_id) else {
            return;
        };
        if ok {
            self.events.push(EngineEvent::WebLifecycleStateChanged {
                view_id,
                document_id: entry.last_document_id,
                state: if frozen {
                    WebLifecycleState::Frozen
                } else {
                    WebLifecycleState::Active
                },
                revision: entry.activity_revision,
            });
        } else {
            self.events.push(EngineEvent::LifecycleOpRejectedStale {
                view_id,
                op: TabLifecycleOp::SetWebLifecycleState {
                    state: if frozen {
                        WebLifecycleState::Frozen
                    } else {
                        WebLifecycleState::Active
                    },
                    expected_revision: entry.activity_revision,
                },
                current_revision: entry.activity_revision,
            });
        }
    }

    pub fn ack_view_closed(&mut self, view_id: ViewId) -> bool {
        if self.views.remove(&view_id).is_some() {
            self.events.push(EngineEvent::ViewClosed { view_id });
            true
        } else {
            false
        }
    }

    pub fn drain_effects(&mut self) -> Vec<EngineEffect> {
        std::mem::take(&mut self.effects)
    }

    pub fn push_event(&mut self, event: EngineEvent) {
        self.events.push(event);
    }

    #[must_use]
    pub fn page_for_view(&self, view_id: ViewId) -> Option<&Page> {
        self.views.get(&view_id).map(|v| &v.page)
    }

    #[must_use]
    pub fn view_is_private(&self, view_id: ViewId) -> bool {
        self.views
            .get(&view_id)
            .and_then(|entry| self.contexts.get(&entry.context_id))
            .is_some_and(|ctx| ctx.kind == ContextKind::Private)
    }

    pub fn set_view_route_from_cef(&mut self, view_id: ViewId, route: Route, doc: u64) {
        if let Some(entry) = self.views.get_mut(&view_id) {
            entry.page = Page::Web(route);
            entry.cef_backed = true;
            let doc_id = DocumentId::new(doc.max(1));
            entry.last_document_id = Some(doc_id);
            if doc >= self.next_document_id {
                self.next_document_id = doc.saturating_add(1);
            }
        }
    }

    fn alloc_document_id(&mut self) -> DocumentId {
        let id = DocumentId::new(self.next_document_id);
        self.next_document_id = self.next_document_id.saturating_add(1);
        id
    }

    fn emit_native_commit(&mut self, view_id: ViewId, page: &Page, kind: NavigationKind) {
        let doc = self.alloc_document_id();
        if let Some(entry) = self.views.get_mut(&view_id) {
            entry.last_document_id = Some(doc);
        }
        self.events
            .push(EngineEvent::NavigationCommitted(NavigationCommit {
                view_id,
                document_id: doc,
                url: page.address().to_owned(),
                title: page.default_title().to_owned(),
                kind,
                is_main_frame: true,
                has_post_data: false,
                can_go_back: false,
                can_go_forward: false,
                http_status: None,
            }));
    }
}

impl Engine for ShellEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            supports_web_lifecycle_freeze: true,
            supports_cooperative_close: true,
            supports_accessibility_tree: true,
            supports_accelerated_surfaces: true,
            supports_isolated_workers: false,
        }
    }

    fn create_context(&mut self, spec: ContextSpec) -> Result<ContextId, EngineError> {
        let id = ContextId::new(self.next_context_id);
        self.next_context_id = self.next_context_id.saturating_add(1);
        self.contexts.insert(id, spec);
        Ok(id)
    }

    fn destroy_context(&mut self, context_id: ContextId) -> Result<(), EngineError> {
        if !self.contexts.contains_key(&context_id) {
            return Err(EngineError::UnknownContext(context_id));
        }
        let active_views = self
            .views
            .values()
            .filter(|v| v.context_id == context_id)
            .count();
        if active_views > 0 {
            return Err(EngineError::ContextHasActiveViews {
                context_id,
                active_views,
            });
        }
        self.contexts.remove(&context_id);
        Ok(())
    }

    fn create_view(&mut self, spec: CreateViewSpec) -> Result<ViewId, EngineError> {
        if !self.contexts.contains_key(&spec.context_id) {
            return Err(EngineError::UnknownContext(spec.context_id));
        }
        let adopted = self.adopted_view_pending.take();
        let view_id = adopted
            .map(|(vid, _)| vid)
            .unwrap_or_else(|| ViewId::new(NEXT_GLOBAL_VIEW_ID.fetch_add(1, Ordering::Relaxed)));
        if view_id.raw() >= self.next_view_id {
            self.next_view_id = view_id.raw().saturating_add(1);
        }

        let page = match spec.initial_url.as_deref() {
            Some("about:blank") if adopted.is_some() => Page::Web(Route::Web("about:blank".into())),
            Some(url) => Page::from_stored_url(url),
            None => Page::Start,
        };
        let cef_backed = page.is_web();
        let last_document_id = adopted.and_then(|(_, doc)| doc);

        self.views.insert(
            view_id,
            ViewEntry {
                context_id: spec.context_id,
                page: page.clone(),
                cef_backed,
                hidden: spec.initially_hidden,
                focused: false,
                activity_revision: 1,
                last_document_id,
            },
        );
        self.events.push(EngineEvent::ViewCreated {
            view_id,
            context_id: spec.context_id,
        });

        match page {
            Page::Web(route) => {
                if adopted.is_none() {
                    self.effects.push(EngineEffect::CreateCefView {
                        view_id,
                        route,
                        initially_hidden: spec.initially_hidden,
                    });
                }
            }
            ref native => {
                self.emit_native_commit(view_id, native, NavigationKind::Initial);
            }
        }
        Ok(view_id)
    }

    fn navigate(&mut self, view_id: ViewId, url: &str) -> Result<(), EngineError> {
        let page = Page::resolve(url)
            .or_else(|| Route::resolve_navigable(url).map(Page::Web))
            .ok_or_else(|| EngineError::InvalidUrl(url.to_owned()))?;
        let (was_cef, hidden) = {
            let entry = self
                .views
                .get_mut(&view_id)
                .ok_or(EngineError::UnknownView(view_id))?;
            let was_cef = entry.cef_backed;
            entry.page = page.clone();
            entry.cef_backed = page.is_web();
            (was_cef, entry.hidden)
        };
        match page {
            Page::Web(route) => {
                if was_cef {
                    self.effects
                        .push(EngineEffect::NavigateCefView { view_id, route });
                } else {
                    self.effects.push(EngineEffect::CreateCefView {
                        view_id,
                        route,
                        initially_hidden: hidden,
                    });
                }
            }
            ref native => {
                if was_cef {
                    self.effects.push(EngineEffect::CloseCefView {
                        view_id,
                        forced: true,
                    });
                }
                self.emit_native_commit(view_id, native, NavigationKind::Standard);
            }
        }
        Ok(())
    }

    fn reload(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let (cef_backed, page) = {
            let entry = self
                .views
                .get(&view_id)
                .ok_or(EngineError::UnknownView(view_id))?;
            (entry.cef_backed, entry.page.clone())
        };
        if cef_backed {
            self.effects.push(EngineEffect::ReloadCefView { view_id });
        } else {
            self.emit_native_commit(view_id, &page, NavigationKind::Reload);
        }
        Ok(())
    }

    fn go_back(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let entry = self
            .views
            .get(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if entry.cef_backed {
            self.effects.push(EngineEffect::BackCefView { view_id });
        }
        Ok(())
    }

    fn go_forward(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let entry = self
            .views
            .get(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if entry.cef_backed {
            self.effects.push(EngineEffect::ForwardCefView { view_id });
        }
        Ok(())
    }

    fn stop_load(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let entry = self
            .views
            .get(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if entry.cef_backed {
            self.effects.push(EngineEffect::StopCefView { view_id });
        }
        Ok(())
    }

    fn apply_lifecycle_op(
        &mut self,
        view_id: ViewId,
        op: TabLifecycleOp,
    ) -> Result<(), EngineError> {
        let entry = self
            .views
            .get_mut(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        match op {
            TabLifecycleOp::Show => {
                let was_hidden = entry.hidden;
                entry.hidden = false;
                if entry.cef_backed && was_hidden {
                    self.effects.push(EngineEffect::SetHidden {
                        view_id,
                        hidden: false,
                    });
                }
                self.events.push(EngineEvent::VisibilityChanged {
                    view_id,
                    hidden: false,
                });
            }
            TabLifecycleOp::Hide => {
                let was_hidden = entry.hidden;
                entry.hidden = true;
                if entry.cef_backed && !was_hidden {
                    self.effects.push(EngineEffect::SetHidden {
                        view_id,
                        hidden: true,
                    });
                }
                self.events.push(EngineEvent::VisibilityChanged {
                    view_id,
                    hidden: true,
                });
            }
            TabLifecycleOp::SetFocus(focused) => {
                let changed = entry.focused != focused;
                entry.focused = focused;
                if entry.cef_backed && changed {
                    self.effects
                        .push(EngineEffect::SetFocus { view_id, focused });
                }
            }
            TabLifecycleOp::SetWebLifecycleState {
                state,
                expected_revision,
            } => {
                if expected_revision != entry.activity_revision {
                    return Err(EngineError::StaleActivityRevision {
                        view_id,
                        command_revision: expected_revision,
                        current_revision: entry.activity_revision,
                    });
                }
                let frozen = matches!(state, WebLifecycleState::Frozen);
                let cef_backed = entry.cef_backed;
                let last_doc = entry.last_document_id;
                let cur_rev = entry.activity_revision;
                if cef_backed {
                    self.effects
                        .push(EngineEffect::SetWebLifecycleState { view_id, frozen });
                }
                if !self.live_ack_mode || !cef_backed {
                    self.events.push(EngineEvent::WebLifecycleStateChanged {
                        view_id,
                        document_id: last_doc,
                        state: match state {
                            WebLifecycleState::Active => WebLifecycleState::Active,
                            WebLifecycleState::Frozen => WebLifecycleState::Frozen,
                        },
                        revision: cur_rev,
                    });
                }
            }
            TabLifecycleOp::Close {
                mode,
                expected_revision,
            } => {
                if mode == CloseMode::Cooperative && expected_revision != entry.activity_revision {
                    return Err(EngineError::StaleActivityRevision {
                        view_id,
                        command_revision: expected_revision,
                        current_revision: entry.activity_revision,
                    });
                }
                if self.detached_view_skip_close == Some(view_id) {
                    self.detached_view_skip_close = None;
                    self.views.remove(&view_id);
                    self.events.push(EngineEvent::ViewClosed { view_id });
                    return Ok(());
                }
                if self.live_ack_mode && entry.cef_backed && mode == CloseMode::Cooperative {
                    self.effects.push(EngineEffect::CloseCefView {
                        view_id,
                        forced: false,
                    });
                    return Ok(());
                }
                let removed = self.views.remove(&view_id).expect("checked present");
                if removed.cef_backed {
                    self.effects.push(EngineEffect::CloseCefView {
                        view_id,
                        forced: mode == CloseMode::Forced,
                    });
                }
                self.events.push(EngineEvent::ViewClosed { view_id });
            }
            TabLifecycleOp::SetFrameRate(_) | TabLifecycleOp::Resize(_) => {}
        }
        Ok(())
    }

    fn bump_activity_revision(&mut self, view_id: ViewId) -> Result<u64, EngineError> {
        let entry = self
            .views
            .get_mut(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        entry.activity_revision = entry.activity_revision.saturating_add(1);
        Ok(entry.activity_revision)
    }

    fn respond_before_unload(
        &mut self,
        view_id: ViewId,
        decision: BeforeUnloadDecision,
    ) -> Result<(), EngineError> {
        let Some(entry) = self.views.get(&view_id) else {
            return Err(EngineError::UnknownView(view_id));
        };
        let allow = matches!(decision, BeforeUnloadDecision::Proceed);
        if entry.cef_backed {
            self.effects
                .push(EngineEffect::RespondBeforeUnload { view_id, allow });
        }
        if !allow && (!self.live_ack_mode || !entry.cef_backed) {
            let doc = entry.last_document_id;
            self.events.push(EngineEvent::BeforeUnloadCancelled {
                view_id,
                document_id: doc,
            });
        }
        Ok(())
    }

    fn send_input(
        &mut self,
        view_id: ViewId,
        document_id: DocumentId,
        _input: InputEvent,
    ) -> Result<(), EngineError> {
        let entry = self
            .views
            .get(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if entry.last_document_id != Some(document_id) {
            return Err(EngineError::StaleDocument {
                view_id,
                expected: document_id,
                actual: entry.last_document_id,
            });
        }
        Ok(())
    }

    fn drain_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }
}

/// Entry pushed onto the per-window `Ctrl+Shift+T` recently-closed reopen stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedTabEntry {
    pub url: String,
    pub title: String,
    pub profile_id: ProfileId,
    pub opener_tab_id: Option<TabId>,
    pub former_index: usize,
}

/// Bounded LIFO stack of recently closed tabs for `Ctrl+Shift+T`.
#[derive(Clone, Debug, Default)]
pub struct ClosedTabStack {
    entries: Vec<ClosedTabEntry>,
}

impl ClosedTabStack {
    pub fn push(&mut self, entry: ClosedTabEntry) {
        if self.entries.len() >= MAX_CLOSED_TAB_STACK {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    pub fn pop(&mut self) -> Option<ClosedTabEntry> {
        self.entries.pop()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Discover the default XDG SQLite database path for `omasium-store`.
#[must_use]
pub fn default_store_path() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path.join("omasium/omasium.sqlite"));
        }
    }
    env::home_dir().map(|h| h.join(".local/share/omasium/omasium.sqlite"))
}

/// Open the durable SQLite store at the default XDG path, falling back to an
/// isolated in-memory store if disk storage is unavailable.
#[must_use]
pub fn open_default_store() -> Option<Store> {
    if let Some(path) = default_store_path() {
        match Store::open(&path, "local") {
            Ok(store) => return Some(store),
            Err(err) => {
                eprintln!(
                    "omasium: unable to open store at {}: {err}; using in-memory store",
                    path.display()
                );
            }
        }
    }
    Store::open_in_memory("local").ok()
}

/// Maximum recent blocked entries kept per view in [`ShellController`].
const MAX_VIEW_SHIELD_LOG: usize = 256;

/// Live per-view Shield status mirrored from `omasium-cef` for the `About` tab
/// and the top-bar lowered-shield indicator (`docs/shield.md` §3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewShieldSnapshot {
    pub host: String,
    pub mode: WireShieldMode,
    pub blocked_count: u64,
    pub show_lowered_indicator: bool,
    pub recent_blocks: Vec<ShieldBlockedEntry>,
}

/// Live download transfer snapshot tracked across `OnBeforeDownload` / `OnDownloadUpdated`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveDownloadItem {
    pub download_id: u32,
    pub view_id: ViewId,
    pub store_id: Option<Ulid>,
    pub url: String,
    pub original_url: String,
    pub filename: String,
    pub full_path: String,
    pub mime_type: String,
    pub received_bytes: i64,
    pub total_bytes: i64,
    pub percent_complete: i32,
    pub current_speed: i64,
    pub state: DownloadState,
    pub is_private: bool,
    pub origin_xattr_written: bool,
    pub started_at_ms: i64,
}

/// Live per-view navigation capability & loading state mirrored from CEF `Update::Loading`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewNavState {
    pub is_loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// Live per-view audio & media capture status driving the rail speaker glyph and
/// folded-rail Audio Pill (`docs/downloads-media.md` §2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewAudioState {
    pub audible: bool,
    pub muted: bool,
    pub has_video_access: bool,
    pub has_audio_access: bool,
}

/// Snapshot of an active 2-pane split in the current window (`ContentSlot::Split`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActiveSplitInfo {
    pub primary: TabId,
    pub secondary: TabId,
    pub axis: SplitAxis,
    pub ratio: f32,
    pub focused: SplitPane,
}

/// Summary row for a switchable workspace (or the default `"Main"` window) in the
/// Vivaldi-style workspace switcher (`mockups/workspaces.html`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceItem {
    pub index: usize,
    pub workspace_id: Option<WorkspaceId>,
    pub name: String,
    pub icon: Option<String>,
    pub profile: String,
    pub open_tabs: usize,
    pub is_active: bool,
    pub desktop_display: Option<String>,
    pub desktop_slot: Option<u32>,
}

/// Summary of a persistent human browser profile (distinct CEF `RequestContext`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileItem {
    pub id: ProfileId,
    pub name: String,
    pub storage_key: Option<String>,
    pub is_default: bool,
    pub tab_count: usize,
}

/// Drop target for left-rail drag-and-drop tab/pin organization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailDropTarget {
    BeforeTab(TabId),
    IntoFolder(FolderId),
    PinnedZone,
    OpenUnfiledZone,
}

/// Summary of a tab or pinned folder in the active workspace/window scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderSummary {
    pub id: FolderId,
    pub title: String,
    pub kind: FolderKind,
    pub collapsed: bool,
    pub depth: u8,
    pub item_count: usize,
}

#[derive(Clone, Debug)]
struct RecordedVisit {
    canonical_url: String,
    id: Ulid,
    visited_at_ms: i64,
    title: String,
}

/// Single-source-of-truth multi-tab window controller backed by `omasium-core`,
/// `omasium-engine`, `omasium-store`, and `omasium-library`.
pub struct ShellController {
    state: BrowserState,
    engine: ShellEngine,
    window_id: WindowId,
    last_non_private_window_id: Option<WindowId>,
    main_workspace_icon: Option<String>,
    closed_tabs: ClosedTabStack,
    store: Option<Store>,
    persist_session: bool,
    session: Option<(crate::session::Session, u64)>,
    ulids: UlidGenerator,
    bookmark_library: BookmarkLibrary,
    reading_list: ReadingListManager,
    shield_views: BTreeMap<ViewId, ViewShieldSnapshot>,
    live_downloads: BTreeMap<u32, LiveDownloadItem>,
    last_download_completed_at: Option<Instant>,
    download_pill_dismissed: bool,
    view_audio: BTreeMap<ViewId, ViewAudioState>,
    view_nav: BTreeMap<ViewId, ViewNavState>,
    last_recorded_visit: BTreeMap<ViewId, RecordedVisit>,
    next_aux_view_id: u64,
    ram_engine: RamEngine<LinuxMemorySource>,
    memory_config: MemoryConfig,
    machine_ram_mib: u64,
}

impl ShellController {
    /// Create a controller with a single initial page (used when a CLI URL/page
    /// is explicitly supplied or when no prior session exists).
    pub fn new_with_initial_page(page: Page, store: Option<Store>) -> (Self, Vec<EngineEffect>) {
        Self::new_in_profile(page, store, None)
    }

    fn state_for_window(store: Option<&Store>) -> BrowserState {
        let saved = store
            .and_then(|s| s.load_profiles().ok())
            .unwrap_or_default();
        let main = saved.iter().find(|p| p.is_default).map(|p| p.id);
        let mut state = BrowserState::with_main_profile(
            Arc::new(SystemClock::new()),
            BrowserConfig::default(),
            main,
        );
        for p in saved.into_iter().filter(|p| !p.is_default) {
            let _ = state.restore_profile(&p.name, p.id, p.storage_key.as_deref());
        }
        state
    }

    pub fn new_in_profile(
        page: Page,
        store: Option<Store>,
        profile: Option<&omasium_store::SavedProfile>,
    ) -> (Self, Vec<EngineEffect>) {
        let mut state = Self::state_for_window(store.as_ref());
        let profile_override = profile.map(|p| {
            if state.profile(p.id).is_none() {
                state
                    .restore_profile(&p.name, p.id, p.storage_key.as_deref())
                    .expect("validated non-default app profile");
            }
            p.id
        });
        let mut engine = ShellEngine::new();
        let window_id = state
            .create_window(None)
            .expect("creating primary window cannot fail");
        let _ = state.open_tab(
            window_id,
            page.address(),
            OpenTabOptions {
                activate: true,
                profile_override,
                title: Some(page.default_title().to_owned()),
                ..Default::default()
            },
            &mut engine,
        );
        let _ = state.process_engine_events(&mut engine);
        let effects = engine.drain_effects();
        let main_workspace_icon = store
            .as_ref()
            .and_then(|s| s.get_preference("main_workspace_icon").ok().flatten());
        let (ram_engine, memory_config, machine_ram_mib) = init_ram_engine(store.as_ref());
        ram_engine.sync_policy_to_state(&mut state);
        let mut ctrl = Self {
            state,
            engine,
            window_id,
            last_non_private_window_id: Some(window_id),
            main_workspace_icon,
            closed_tabs: ClosedTabStack::default(),
            store,
            persist_session: true,
            session: None,
            ulids: UlidGenerator::independent(),
            bookmark_library: BookmarkLibrary::new(),
            reading_list: ReadingListManager::from_config(&ReadingListConfig::default()),
            shield_views: BTreeMap::new(),
            live_downloads: BTreeMap::new(),
            last_download_completed_at: None,
            download_pill_dismissed: false,
            view_audio: BTreeMap::new(),
            view_nav: BTreeMap::new(),
            last_recorded_visit: BTreeMap::new(),
            next_aux_view_id: 0x4000_0000_0001,
            ram_engine,
            memory_config,
            machine_ram_mib,
        };
        let default_pid = ctrl.state.default_profile_id();
        ctrl.ensure_profile_persisted(default_pid);
        (ctrl, effects)
    }

    /// Create a new window controller adopting an already-live [`DetachedTabTransfer`]
    /// directly as its sole initial tab — preserving Private/profile isolation and
    /// keeping the live `omasium-cef` view alive with zero reload (`Wave C`).
    pub fn new_with_detached_tab(
        transfer: &DetachedTabTransfer,
        store: Option<Store>,
    ) -> (Self, Vec<EngineEffect>) {
        let mut state = Self::state_for_window(store.as_ref());
        let engine = ShellEngine::new();
        let (window_id, store, persist_session) = if transfer.is_private {
            let wid = state
                .create_private_window()
                .expect("creating private window cannot fail");
            (wid, None, false)
        } else {
            let wid = state
                .create_window(None)
                .expect("creating browser window cannot fail");
            (wid, store, true)
        };
        let main_workspace_icon = store
            .as_ref()
            .and_then(|s| s.get_preference("main_workspace_icon").ok().flatten());
        let (ram_engine, memory_config, machine_ram_mib) = init_ram_engine(store.as_ref());
        ram_engine.sync_policy_to_state(&mut state);
        let mut ctrl = Self {
            state,
            engine,
            window_id,
            last_non_private_window_id: (!transfer.is_private).then_some(window_id),
            main_workspace_icon,
            closed_tabs: ClosedTabStack::default(),
            store,
            persist_session,
            session: None,
            ulids: UlidGenerator::independent(),
            bookmark_library: BookmarkLibrary::new(),
            reading_list: ReadingListManager::from_config(&ReadingListConfig::default()),
            shield_views: BTreeMap::new(),
            live_downloads: BTreeMap::new(),
            last_download_completed_at: None,
            download_pill_dismissed: false,
            view_audio: BTreeMap::new(),
            view_nav: BTreeMap::new(),
            last_recorded_visit: BTreeMap::new(),
            next_aux_view_id: 0x4000_0000_0001,
            ram_engine,
            memory_config,
            machine_ram_mib,
        };
        if !transfer.is_private {
            let default_pid = ctrl.state.default_profile_id();
            ctrl.ensure_profile_persisted(default_pid);
        }
        let effects = match ctrl.attach_detached_tab(transfer) {
            Ok((_, fx)) => fx,
            Err(_) => Vec::new(),
        };
        (ctrl, effects)
    }

    /// Enable or disable acknowledgement-driven live CEF lifecycle transitions
    /// (set to `true` once attached to a live `omasium-cef` helper).
    pub fn set_live_lifecycle_ack_mode(&mut self, enabled: bool) {
        self.engine.set_live_ack_mode(enabled);
    }

    /// Commit or reject a pending CDP `Page.setWebLifecycleState` transition once
    /// `omasium-cef` emits [`HelperExtensionEvent::WebLifecycleStateApplied`].
    pub fn on_web_lifecycle_state_applied(
        &mut self,
        view_id: ViewId,
        frozen: bool,
        ok: bool,
    ) -> Vec<EngineEffect> {
        self.engine.ack_web_lifecycle_state(view_id, frozen, ok);
        let _ = self.state.process_engine_events(&mut self.engine);
        self.engine.drain_effects()
    }

    /// Commit a pending cooperative view close once `omasium-cef` emits
    /// [`HelperMessage::ViewClosed`].
    pub fn on_cef_view_closed_ack(&mut self, view_id: ViewId) -> Vec<EngineEffect> {
        if self.engine.ack_view_closed(view_id) {
            let _ = self.state.process_engine_events(&mut self.engine);
        }
        self.engine.drain_effects()
    }

    /// Abort a pending hibernation close and protect the tab as `ActiveDraft` when
    /// `omasium-cef` reports [`HelperExtensionEvent::BeforeUnloadCancelled`].
    pub fn on_before_unload_cancelled(&mut self, view_id: ViewId) -> Vec<EngineEffect> {
        let doc = self
            .state
            .tab_by_view(view_id)
            .and_then(|t| t.current_document_id);
        self.engine.push_event(EngineEvent::BeforeUnloadCancelled {
            view_id,
            document_id: doc,
        });
        let _ = self.state.process_engine_events(&mut self.engine);
        self.engine.drain_effects()
    }

    /// Handle [`HelperExtensionEvent::BeforeUnloadRequested`]. Returns `true` when
    /// the view is undergoing cooperative RAM hibernation and MUST be cancelled
    /// automatically without prompting the user.
    #[must_use]
    pub fn on_before_unload_requested(&mut self, view_id: ViewId, is_reload: bool) -> bool {
        let tab_info = self.state.tab_by_view(view_id).map(|t| {
            (
                t.current_document_id,
                matches!(
                    t.lifecycle.pending,
                    Some(omasium_core::PendingLifecycleOp::ClosingForHibernation { .. })
                ),
            )
        });
        let (doc, is_hibernating) = tab_info.unwrap_or((None, false));
        self.engine.push_event(EngineEvent::BeforeUnloadRequested {
            view_id,
            document_id: doc,
            is_reload,
        });
        let _ = self.state.process_engine_events(&mut self.engine);
        is_hibernating
    }

    /// Dispatch a human or automatic [`BeforeUnloadDecision`] to `omasium-cef`.
    pub fn respond_before_unload(&mut self, view_id: ViewId, allow: bool) -> Vec<EngineEffect> {
        let decision = if allow {
            BeforeUnloadDecision::Proceed
        } else {
            BeforeUnloadDecision::CancelAndProtect
        };
        let _ = self.engine.respond_before_unload(view_id, decision);
        let _ = self.state.process_engine_events(&mut self.engine);
        self.engine.drain_effects()
    }

    /// Switch to the named workspace (case-insensitive) if it exists in this window.
    pub fn activate_workspace_by_name(&mut self, name: &str) -> Option<Vec<EngineEffect>> {
        let target = name.trim();
        if target.is_empty() {
            return None;
        }
        let idx = self
            .workspace_items()
            .into_iter()
            .find(|item| item.name.eq_ignore_ascii_case(target))
            .map(|item| item.index)?;
        Some(self.switch_to_workspace_index(idx))
    }

    /// Detach `tab_id` for live cross-window transfer WITHOUT closing its backing
    /// `omasium-cef` view (zero reload, preserving DOM/scroll/forms/Private/profile).
    pub fn detach_tab_live(
        &mut self,
        tab_id: TabId,
    ) -> Result<(DetachedTabTransfer, Vec<EngineEffect>), CoreError> {
        if self.tab_count() <= 1 {
            return Err(CoreError::UnknownTab(tab_id));
        }
        self.take_for_promotion(tab_id)
    }

    /// The caller closes the source window only after successful adoption.
    pub fn take_for_promotion(
        &mut self,
        tab_id: TabId,
    ) -> Result<(DetachedTabTransfer, Vec<EngineEffect>), CoreError> {
        let tab = self
            .state
            .tab(tab_id)
            .cloned()
            .ok_or(CoreError::UnknownTab(tab_id))?;
        let (profile_name, profile_storage_key) = if tab.is_private {
            ("Private".to_owned(), None)
        } else {
            let prof = self.state.profile(tab.profile_id);
            let name = prof.map_or_else(|| "Main".to_owned(), |p| p.name.clone());
            let key = prof
                .filter(|p| !p.is_default)
                .and_then(|p| p.storage_key.clone());
            (name, key)
        };
        let shield = tab.view_id.and_then(|vid| self.shield_views.remove(&vid));
        let audio = tab.view_id.and_then(|vid| self.view_audio.remove(&vid));
        let nav = tab.view_id.and_then(|vid| self.view_nav.remove(&vid));
        let transfer = DetachedTabTransfer {
            tab_id,
            profile_id: tab.profile_id,
            url: tab.current_url.clone(),
            title: tab.title.clone(),
            view_id: tab.view_id,
            document_id: tab.current_document_id,
            is_private: tab.is_private,
            profile_name,
            profile_storage_key,
            shield,
            audio,
            nav,
        };
        if let Some(vid) = tab.view_id {
            self.engine.detached_view_skip_close = Some(vid);
        }
        let close_res = self.state.close_tab(tab_id, &mut self.engine);
        self.engine.detached_view_skip_close = None;
        close_res?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok((transfer, self.engine.drain_effects()))
    }

    /// Adopt a live [`DetachedTabTransfer`] into this window without emitting
    /// `CreateCefView` (reusing its existing `ViewId`, profile, and Private isolation).
    pub fn attach_detached_tab(
        &mut self,
        transfer: &DetachedTabTransfer,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        let mut effects = Vec::new();
        if transfer.is_private && !self.is_private_workspace_active() {
            effects.extend(self.switch_or_create_private_workspace(None));
        }
        let profile_override = if transfer.is_private {
            None
        } else if transfer.profile_name.eq_ignore_ascii_case("Main")
            && transfer.profile_storage_key.is_none()
        {
            Some(self.state.default_profile_id())
        } else {
            let existing = self
                .state
                .profiles()
                .into_iter()
                .find(|p| {
                    p.name.eq_ignore_ascii_case(&transfer.profile_name)
                        || (transfer.profile_storage_key.is_some()
                            && p.storage_key == transfer.profile_storage_key)
                })
                .map(|p| p.id);
            if let Some(pid) = existing {
                Some(pid)
            } else {
                Some(self.state.restore_profile(
                    &transfer.profile_name,
                    transfer.profile_id,
                    transfer.profile_storage_key.as_deref(),
                )?)
            }
        };

        let page = Page::from_stored_url(&transfer.url);
        if page.is_web()
            && let Some(vid) = transfer.view_id
        {
            self.engine.adopted_view_pending = Some((vid, transfer.document_id));
        }
        let open_res = self.state.open_tab_with_id(
            self.window_id,
            transfer.url.clone(),
            OpenTabOptions {
                opener_tab_id: None,
                profile_override,
                activate: true,
                title: Some(transfer.title.clone()),
                cold: false,
            },
            &mut self.engine,
            Some(transfer.tab_id),
        );
        self.engine.adopted_view_pending = None;
        let tab_id = open_res?;
        let _ = self.state.process_engine_events(&mut self.engine);
        if let Some(vid) = transfer.view_id {
            if let Some(ref shield) = transfer.shield {
                self.shield_views.insert(vid, shield.clone());
            }
            if let Some(audio) = transfer.audio {
                self.view_audio.insert(vid, audio);
            }
            if let Some(nav) = transfer.nav {
                self.view_nav.insert(vid, nav);
            }
        }
        effects.extend(self.engine.drain_effects());
        Ok((tab_id, effects))
    }

    /// Create an ephemeral Private window controller (never persists session or downloads).
    #[allow(dead_code)]
    pub fn new_private_with_initial_page(page: Page) -> (Self, Vec<EngineEffect>) {
        let mut state = BrowserState::new();
        let mut engine = ShellEngine::new();
        let window_id = state
            .create_private_window()
            .expect("creating private window cannot fail");
        let _ = state.open_tab(
            window_id,
            page.address(),
            OpenTabOptions {
                activate: true,
                title: Some(page.default_title().to_owned()),
                ..Default::default()
            },
            &mut engine,
        );
        let _ = state.process_engine_events(&mut engine);
        let effects = engine.drain_effects();
        let (ram_engine, memory_config, machine_ram_mib) = init_ram_engine(None);
        ram_engine.sync_policy_to_state(&mut state);
        let ctrl = Self {
            state,
            engine,
            window_id,
            last_non_private_window_id: None,
            main_workspace_icon: None,
            closed_tabs: ClosedTabStack::default(),
            store: None,
            persist_session: false,
            session: None,
            ulids: UlidGenerator::independent(),
            bookmark_library: BookmarkLibrary::new(),
            reading_list: ReadingListManager::from_config(&ReadingListConfig::default()),
            shield_views: BTreeMap::new(),
            live_downloads: BTreeMap::new(),
            last_download_completed_at: None,
            download_pill_dismissed: false,
            view_audio: BTreeMap::new(),
            view_nav: BTreeMap::new(),
            last_recorded_visit: BTreeMap::new(),
            next_aux_view_id: 0x4000_0000_0001,
            ram_engine,
            memory_config,
            machine_ram_mib,
        };
        (ctrl, effects)
    }

    /// Create a controller that restores an ordinary saved session from `store`
    /// when `allow_restore` is true and a saved window with tabs exists, keeping
    /// background tabs zero-RAM `T5: Cold` until clicked!
    #[cfg(test)]
    pub fn new_restoring_or_default(
        default_page: Page,
        store: Option<Store>,
        allow_restore: bool,
    ) -> (Self, Vec<EngineEffect>) {
        let snapshot = if allow_restore {
            store
                .as_ref()
                .and_then(|store| store.load_session_snapshot().ok())
        } else {
            None
        };
        Self::new_from_snapshot(default_page, store, snapshot.as_ref())
    }

    pub fn new_from_snapshot(
        default_page: Page,
        store: Option<Store>,
        snapshot: Option<&omasium_store::SessionSnapshot>,
    ) -> (Self, Vec<EngineEffect>) {
        if let Some(snap) = snapshot
            && !snap.windows.is_empty()
        {
            let mut engine = ShellEngine::new();
            if let Ok(restored) = Store::restore_snapshot(
                snap,
                Arc::new(SystemClock::new()),
                BrowserConfig::default(),
                Some(&mut engine),
            ) && let Some(win_id) = restored
                .state
                .focused_window_id()
                .or_else(|| restored.state.windows().first().map(|w| w.id))
            {
                let mut state = restored.state;
                let _ = state.process_engine_events(&mut engine);
                // Ensure the restored window has an active visible tab.
                if state.window(win_id).and_then(|w| w.focused_tab()).is_none()
                    && let Some(first_tab) =
                        state.window(win_id).and_then(|w| w.tabs.first().copied())
                {
                    let _ = state.activate_tab(first_tab, &mut engine);
                    let _ = state.process_engine_events(&mut engine);
                }
                let mut effects = engine.drain_effects();
                let main_workspace_icon = store
                    .as_ref()
                    .and_then(|s| s.get_preference("main_workspace_icon").ok().flatten());
                let (ram_engine, memory_config, machine_ram_mib) = init_ram_engine(store.as_ref());
                ram_engine.sync_policy_to_state(&mut state);
                let mut ctrl = Self {
                    state,
                    engine,
                    window_id: win_id,
                    last_non_private_window_id: Some(win_id),
                    main_workspace_icon,
                    closed_tabs: ClosedTabStack::default(),
                    store,
                    persist_session: true,
                    session: None,
                    ulids: UlidGenerator::independent(),
                    bookmark_library: BookmarkLibrary::new(),
                    reading_list: ReadingListManager::from_config(&ReadingListConfig::default()),
                    shield_views: BTreeMap::new(),
                    live_downloads: BTreeMap::new(),
                    last_download_completed_at: None,
                    download_pill_dismissed: false,
                    view_audio: BTreeMap::new(),
                    view_nav: BTreeMap::new(),
                    last_recorded_visit: BTreeMap::new(),
                    next_aux_view_id: 0x4000_0000_0001,
                    ram_engine,
                    memory_config,
                    machine_ram_mib,
                };
                let default_pid = ctrl.state.default_profile_id();
                ctrl.ensure_profile_persisted(default_pid);
                if ctrl.active_tab_id().is_none()
                    && let Ok((_, fx)) = ctrl.open_new_tab(default_page.clone(), None, true)
                {
                    effects.extend(fx);
                }
                return (ctrl, effects);
            }
        }
        Self::new_with_initial_page(default_page, store)
    }

    #[must_use]
    pub fn state(&self) -> &BrowserState {
        &self.state
    }

    #[must_use]
    pub fn store(&self) -> Option<&Store> {
        self.store.as_ref()
    }

    #[must_use]
    pub fn store_mut(&mut self) -> Option<&mut Store> {
        self.store.as_mut()
    }

    #[must_use]
    pub const fn window_id(&self) -> WindowId {
        self.window_id
    }

    #[must_use]
    pub fn view_is_private(&self, view_id: ViewId) -> bool {
        self.engine.view_is_private(view_id)
            || self
                .state
                .tab_by_view(view_id)
                .is_some_and(|t| t.is_private)
    }

    #[must_use]
    pub fn any_private_tabs_open(&self) -> bool {
        self.state.tabs().into_iter().any(|t| t.is_private)
    }

    #[cfg(test)]
    #[must_use]
    pub fn closed_tabs(&self) -> &ClosedTabStack {
        &self.closed_tabs
    }

    #[must_use]
    pub fn rail_folded(&self) -> bool {
        self.state
            .window(self.window_id)
            .is_some_and(|w| w.rail_folded)
    }

    pub fn set_rail_folded(&mut self, folded: bool) {
        let _ = self.state.set_window_rail_folded(self.window_id, folded);
    }

    pub fn toggle_rail_folded(&mut self) -> bool {
        let next = !self.rail_folded();
        self.set_rail_folded(next);
        next
    }

    #[must_use]
    pub fn active_tab_id(&self) -> Option<TabId> {
        self.state
            .window(self.window_id)
            .and_then(|w| w.focused_tab())
    }

    #[must_use]
    pub fn active_tab(&self) -> Option<&Tab> {
        let id = self.active_tab_id()?;
        self.state.tab(id)
    }

    #[must_use]
    pub fn active_view_id(&self) -> Option<ViewId> {
        self.active_tab().and_then(|t| t.view_id)
    }

    #[must_use]
    pub fn active_page(&self) -> Page {
        if let Some(vid) = self.active_view_id()
            && let Some(page) = self.engine.page_for_view(vid)
        {
            return page.clone();
        }
        self.active_tab()
            .map(|t| Page::from_stored_url(&t.current_url))
            .unwrap_or(Page::Start)
    }

    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.state
            .window(self.window_id)
            .map_or(0, |w| w.tabs.len())
    }

    #[must_use]
    pub fn rail_entries(&self) -> Vec<RailEntry> {
        self.state
            .visible_rail_entries(self.window_id)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn pin(&self, pin_id: PinId) -> Option<&Pin> {
        self.state.pin(pin_id)
    }

    #[must_use]
    pub fn tab(&self, tab_id: TabId) -> Option<&Tab> {
        self.state.tab(tab_id)
    }

    #[must_use]
    pub fn tab_by_view(&self, view_id: ViewId) -> Option<&Tab> {
        self.state.tab_by_view(view_id)
    }

    #[must_use]
    pub fn folder(&self, folder_id: FolderId) -> Option<&Folder> {
        self.state.folder(folder_id)
    }

    #[must_use]
    pub fn split_pair(
        &self,
        pair_id: omasium_core::SplitPairId,
    ) -> Option<&omasium_core::SplitPair> {
        self.state.split_pair(pair_id)
    }

    /// Synchronize configured Lua workspaces (`config.workspaces`) into `BrowserState`
    /// without duplicating any workspace already restored from the session snapshot.
    pub fn sync_configured_workspaces(&mut self, configured: &[WorkspaceConfig]) {
        for ws in configured {
            let assigned_profile_id = ws.profile.as_deref().and_then(|prof_name| {
                if let Some(existing) = self.state.profile_by_name(prof_name) {
                    Some(existing.id)
                } else {
                    self.state.create_profile(prof_name).ok()
                }
            });
            let project_link = ws.project.as_ref().map(|p| ProjectLink {
                git_repo: p.repo.clone(),
                t3_project: p.t3.clone(),
                dev_machine: p.dev_machine.clone(),
            });
            let desktop_mapping = ws.desktop.as_ref().map(|d| DesktopMapping {
                display: d.display.clone(),
                slot: d.slot,
            });
            if let Some(id) = self.state.workspace_by_name(&ws.name).map(|w| w.id) {
                // Keep open tabs bound to their original profile. Template pins
                // only seed a newly created workspace so deletions stay deleted.
                let _ = self.state.assign_workspace_profile(id, assigned_profile_id);
                let _ = self.state.set_workspace_project_link(id, project_link);
                let _ = self
                    .state
                    .set_workspace_desktop_mapping(id, desktop_mapping);
                continue;
            }
            if let Ok(ws_id) = self.state.create_workspace(
                ws.name.clone(),
                assigned_profile_id,
                project_link,
                desktop_mapping,
            ) {
                let pin_profile =
                    assigned_profile_id.unwrap_or_else(|| self.state.default_profile_id());
                for pin in &ws.pins {
                    let _ = self.state.add_pin(
                        OrgScope::Workspace(ws_id),
                        None,
                        pin.title.clone(),
                        pin.url.clone(),
                        pin_profile,
                    );
                }
            }
        }
    }

    /// Ordered workspace list (`0` = default `"Main"` window, `1..` = named workspaces)
    /// for the Vivaldi-style workspace switcher dropdown and `Alt+1..9` shortcuts.
    #[must_use]
    pub fn workspace_items(&self) -> Vec<WorkspaceItem> {
        let active_is_private = self.is_private_workspace_active();
        let active_ws_id = self
            .state
            .window(self.window_id)
            .and_then(|w| w.workspace_id);
        let default_win_tabs = self
            .state
            .windows()
            .into_iter()
            .find(|w| w.workspace_id.is_none() && w.private_profile_id.is_none())
            .map_or(0, |w| w.tabs.len());
        let default_profile = self
            .state
            .profile(self.state.default_profile_id())
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Main".to_owned());

        let mut items = vec![WorkspaceItem {
            index: 0,
            workspace_id: None,
            name: default_profile.clone(),
            icon: self.main_workspace_icon.clone(),
            profile: default_profile.clone(),
            open_tabs: default_win_tabs,
            is_active: !active_is_private && active_ws_id.is_none(),
            desktop_display: None,
            desktop_slot: None,
        }];

        for ws in self.state.workspaces() {
            let profile = ws
                .assigned_profile_id
                .and_then(|pid| self.state.profile(pid))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| default_profile.clone());
            let open_tabs = self
                .state
                .windows()
                .into_iter()
                .find(|w| w.workspace_id == Some(ws.id))
                .map_or(0, |w| w.tabs.len());
            items.push(WorkspaceItem {
                index: items.len(),
                workspace_id: Some(ws.id),
                name: ws.name.clone(),
                icon: ws.icon.clone(),
                profile,
                open_tabs,
                is_active: !active_is_private && active_ws_id == Some(ws.id),
                desktop_display: ws.desktop_mapping.as_ref().and_then(|d| d.display.clone()),
                desktop_slot: ws.desktop_mapping.as_ref().and_then(|d| d.slot),
            });
        }
        items
    }

    /// True when the active window is an ephemeral Private workspace.
    #[must_use]
    pub fn is_private_workspace_active(&self) -> bool {
        self.state
            .window(self.window_id)
            .is_some_and(|w| w.is_private())
    }

    /// Number of open tabs in the ephemeral Private workspace (0 when no private session is active).
    #[must_use]
    pub fn private_workspace_tab_count(&self) -> usize {
        self.state
            .windows()
            .into_iter()
            .find(|w| w.is_private())
            .map_or(0, |w| w.tabs.len())
    }

    /// Active 2-pane split layout for the current window, if any.
    #[must_use]
    pub fn active_split(&self) -> Option<ActiveSplitInfo> {
        let win = self.state.window(self.window_id)?;
        let Some(ContentSlot::Split {
            primary,
            secondary,
            axis,
            ratio,
            focused,
            ..
        }) = win.slot
        else {
            return None;
        };
        Some(ActiveSplitInfo {
            primary,
            secondary,
            axis,
            ratio,
            focused,
        })
    }

    /// All currently visible tab IDs in the active window (1 tab normally, 2 tabs when split).
    #[must_use]
    pub fn visible_tab_ids(&self) -> Vec<TabId> {
        match self.active_split() {
            Some(split) => vec![split.primary, split.secondary],
            None => self.active_tab_id().into_iter().collect(),
        }
    }

    /// True when `view_id` belongs to a currently visible tab (active tab or split sibling).
    #[must_use]
    pub fn is_view_visible(&self, view_id: ViewId) -> bool {
        self.visible_tab_ids()
            .into_iter()
            .any(|tid| self.state.tab(tid).and_then(|t| t.view_id) == Some(view_id))
    }

    fn hide_all_visible_views_in_active_window(&mut self) {
        let vids: Vec<ViewId> = self
            .visible_tab_ids()
            .into_iter()
            .filter_map(|tid| self.state.tab(tid).and_then(|t| t.view_id))
            .collect();
        for vid in vids {
            let _ = self.engine.apply_lifecycle_op(vid, TabLifecycleOp::Hide);
            let _ = self
                .engine
                .apply_lifecycle_op(vid, TabLifecycleOp::SetFocus(false));
        }
    }

    fn show_all_visible_views_in_active_window(&mut self) {
        let active_tid = self.active_tab_id();
        let visible_tids = self.visible_tab_ids();
        for tid in visible_tids {
            let has_view = self.state.tab(tid).and_then(|t| t.view_id).is_some();
            if !has_view {
                let _ = self.state.wake_tab(tid, &mut self.engine);
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            if let Some(vid) = self.state.tab(tid).and_then(|t| t.view_id) {
                let _ = self.engine.apply_lifecycle_op(vid, TabLifecycleOp::Show);
                let _ = self
                    .engine
                    .apply_lifecycle_op(vid, TabLifecycleOp::SetFocus(Some(tid) == active_tid));
            }
        }
    }

    /// Switch the active workspace within this window to `index` (`0` = default `"Main"`,
    /// `1..` = configured/created named workspaces), retiring the previous workspace's
    /// visible CEF view(s) and activating the target workspace's active tab(s).
    pub fn switch_to_workspace_index(&mut self, index: usize) -> Vec<EngineEffect> {
        let items = self.workspace_items();
        let Some(target) = items.get(index) else {
            return Vec::new();
        };
        if target.is_active {
            return Vec::new();
        }
        let target_ws_id = target.workspace_id;
        let target_win_id = if let Some(existing) = self
            .state
            .windows()
            .into_iter()
            .find(|w| w.workspace_id == target_ws_id && w.private_profile_id.is_none())
            .map(|w| w.id)
        {
            existing
        } else {
            match self.state.create_window(target_ws_id) {
                Ok(id) => id,
                Err(_) => return Vec::new(),
            }
        };
        if target_win_id == self.window_id {
            return Vec::new();
        }

        // Preserve rail fold state across workspace switch for spatial calm.
        let was_folded = self.rail_folded();
        self.hide_all_visible_views_in_active_window();

        self.window_id = target_win_id;
        self.last_non_private_window_id = Some(target_win_id);
        let _ = self.state.set_window_rail_folded(target_win_id, was_folded);
        let _ = self.state.focus_window(target_win_id, &mut self.engine);
        let _ = self.state.process_engine_events(&mut self.engine);

        if self.tab_count() == 0 {
            let _ = self.state.open_tab(
                target_win_id,
                Page::Start.address(),
                OpenTabOptions {
                    activate: true,
                    title: Some(Page::Start.default_title().to_owned()),
                    ..Default::default()
                },
                &mut self.engine,
            );
            let _ = self.state.process_engine_events(&mut self.engine);
        } else if let Some(active_tid) = self.active_tab_id() {
            let _ = self.state.activate_tab(active_tid, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
            self.show_all_visible_views_in_active_window();
        }
        self.engine.drain_effects()
    }

    /// Enter (or lazily create) the ephemeral Private workspace, optionally opening `initial_page`
    /// inside an isolated incognito profile that writes zero history, session, or download records.
    pub fn switch_or_create_private_workspace(
        &mut self,
        initial_page: Option<Page>,
    ) -> Vec<EngineEffect> {
        let was_private = self.is_private_workspace_active();
        if !was_private {
            self.last_non_private_window_id = Some(self.window_id);
        }
        let priv_win_id = if let Some(existing) = self
            .state
            .windows()
            .into_iter()
            .find(|w| w.is_private())
            .map(|w| w.id)
        {
            existing
        } else {
            match self.state.create_private_window() {
                Ok(id) => id,
                Err(_) => return Vec::new(),
            }
        };

        let was_folded = self.rail_folded();
        if priv_win_id != self.window_id {
            self.hide_all_visible_views_in_active_window();
            self.window_id = priv_win_id;
            let _ = self.state.set_window_rail_folded(priv_win_id, was_folded);
            let _ = self.state.focus_window(priv_win_id, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
        }

        if let Some(page) = initial_page {
            let opener = self.active_tab_id();
            let _ = self.state.open_tab(
                priv_win_id,
                page.address(),
                OpenTabOptions {
                    opener_tab_id: opener,
                    activate: true,
                    title: Some(page.default_title().to_owned()),
                    ..Default::default()
                },
                &mut self.engine,
            );
            let _ = self.state.process_engine_events(&mut self.engine);
        } else if self.tab_count() == 0 {
            let _ = self.state.open_tab(
                priv_win_id,
                Page::Start.address(),
                OpenTabOptions {
                    activate: true,
                    title: Some(Page::Start.default_title().to_owned()),
                    ..Default::default()
                },
                &mut self.engine,
            );
            let _ = self.state.process_engine_events(&mut self.engine);
        } else if !was_private {
            if let Some(active_tid) = self.active_tab_id() {
                let _ = self.state.activate_tab(active_tid, &mut self.engine);
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            self.show_all_visible_views_in_active_window();
        }
        self.engine.drain_effects()
    }

    /// Close every tab in the ephemeral Private workspace, purge its ephemeral private profile,
    /// and return cleanly to the previous non-private workspace.
    pub fn end_private_workspace(&mut self) -> (Vec<TabId>, Vec<EngineEffect>) {
        let Some(priv_win_id) = self
            .state
            .windows()
            .into_iter()
            .find(|w| w.is_private())
            .map(|w| w.id)
        else {
            return (Vec::new(), Vec::new());
        };
        let was_folded = self.rail_folded();
        let closed_tabs: Vec<TabId> = self
            .state
            .window(priv_win_id)
            .map(|w| w.tabs.clone())
            .unwrap_or_default();
        let _ = self.state.close_window(priv_win_id, &mut self.engine);
        let _ = self.state.process_engine_events(&mut self.engine);

        if self.window_id == priv_win_id {
            let target_win_id = self
                .last_non_private_window_id
                .filter(|&id| self.state.window(id).is_some_and(|w| !w.is_private()))
                .or_else(|| {
                    self.state
                        .windows()
                        .into_iter()
                        .find(|w| !w.is_private())
                        .map(|w| w.id)
                })
                .unwrap_or_else(|| {
                    self.state
                        .create_window(None)
                        .expect("creating fallback primary window cannot fail")
                });
            self.window_id = target_win_id;
            self.last_non_private_window_id = Some(target_win_id);
            let _ = self.state.set_window_rail_folded(target_win_id, was_folded);
            let _ = self.state.focus_window(target_win_id, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
            if self.tab_count() == 0 {
                let _ = self.state.open_tab(
                    target_win_id,
                    Page::Start.address(),
                    OpenTabOptions {
                        activate: true,
                        title: Some(Page::Start.default_title().to_owned()),
                        ..Default::default()
                    },
                    &mut self.engine,
                );
                let _ = self.state.process_engine_events(&mut self.engine);
            } else {
                self.show_all_visible_views_in_active_window();
            }
        }
        (closed_tabs, self.engine.drain_effects())
    }

    /// Transfer an existing live non-private tab cleanly to another workspace without reloading
    /// its backing CEF view (`omasium-core::BrowserState::attach_tab`).
    pub fn move_tab_to_workspace(
        &mut self,
        tab_id: TabId,
        target_workspace_index: usize,
    ) -> Result<(String, Vec<EngineEffect>), CoreError> {
        let Some(tab) = self.state.tab(tab_id) else {
            return Err(CoreError::UnknownTab(tab_id));
        };
        if tab.is_private || self.is_private_workspace_active() {
            return Err(CoreError::PrivacyBoundaryViolation {
                tab_id,
                target_window_id: self.window_id,
            });
        }
        let items = self.workspace_items();
        let Some(target) = items.get(target_workspace_index) else {
            return Err(CoreError::UnknownWindow(self.window_id));
        };
        if target.is_active {
            return Ok((target.name.clone(), Vec::new()));
        }
        let target_name = target.name.clone();
        let target_ws_id = target.workspace_id;
        let target_win_id = if let Some(existing) = self
            .state
            .windows()
            .into_iter()
            .find(|w| w.workspace_id == target_ws_id && w.private_profile_id.is_none())
            .map(|w| w.id)
        {
            existing
        } else {
            self.state.create_window(target_ws_id)?
        };
        if target_win_id == self.window_id {
            return Ok((target_name, Vec::new()));
        }

        // If the moved tab is part of an active split in the source workspace, cleanly unsplit first.
        if let Some(split) = self.active_split()
            && (split.primary == tab_id || split.secondary == tab_id)
        {
            let keep_pane = if split.primary == tab_id {
                SplitPane::Secondary
            } else {
                SplitPane::Primary
            };
            let _ = self
                .state
                .focus_split_pane(self.window_id, keep_pane, &mut self.engine);
            let _ = self.state.unsplit(self.window_id, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
        }

        let moved_view_id = self.state.tab(tab_id).and_then(|t| t.view_id);
        self.state
            .attach_tab(tab_id, target_win_id, AttachMode::AsTab, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);

        // Keep the user in the source workspace: hide the transferred view and keep the source valid.
        if let Some(vid) = moved_view_id {
            let _ = self.engine.apply_lifecycle_op(vid, TabLifecycleOp::Hide);
            let _ = self
                .engine
                .apply_lifecycle_op(vid, TabLifecycleOp::SetFocus(false));
        }
        let _ = self.state.focus_window(self.window_id, &mut self.engine);
        let _ = self.state.process_engine_events(&mut self.engine);
        if self.tab_count() == 0 {
            let _ = self.state.open_tab(
                self.window_id,
                Page::Start.address(),
                OpenTabOptions {
                    activate: true,
                    title: Some(Page::Start.default_title().to_owned()),
                    ..Default::default()
                },
                &mut self.engine,
            );
            let _ = self.state.process_engine_events(&mut self.engine);
        } else {
            if let Some(active_tid) = self.active_tab_id() {
                let _ = self.state.activate_tab(active_tid, &mut self.engine);
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            self.show_all_visible_views_in_active_window();
        }
        self.save_session_snapshot();
        Ok((target_name, self.engine.drain_effects()))
    }

    /// Create a new named workspace with an optional semantic icon slug, persist it to
    /// `omasium-store`, and switch to it immediately with a clean initial tab.
    pub fn create_and_activate_workspace_with_icon(
        &mut self,
        raw_name: &str,
        icon: Option<String>,
    ) -> Result<(WorkspaceId, String, Vec<EngineEffect>), CoreError> {
        let trimmed = raw_name.trim();
        let ws_id = self
            .state
            .create_workspace(trimmed.to_owned(), None, None, None)?;
        if let Some(slug) = icon.filter(|s| !s.trim().is_empty() && s != "layers") {
            let _ = self.state.set_workspace_icon(ws_id, Some(slug));
        }
        let created_name = self
            .state
            .workspace(ws_id)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| trimmed.to_owned());
        let target_idx = self
            .workspace_items()
            .iter()
            .position(|it| it.workspace_id == Some(ws_id))
            .unwrap_or(0);
        let effects = self.switch_to_workspace_index(target_idx);
        self.save_session_snapshot();
        Ok((ws_id, created_name, effects))
    }

    /// Create a new named workspace, persist it to `omasium-store`, and switch to it immediately
    /// with a clean initial tab.
    #[cfg(test)]
    pub fn create_and_activate_workspace(
        &mut self,
        raw_name: &str,
    ) -> Result<(WorkspaceId, String, Vec<EngineEffect>), CoreError> {
        self.create_and_activate_workspace_with_icon(raw_name, None)
    }

    /// Active workspace icon slug (`None` = default `Icon::Workspace`).
    #[must_use]
    pub fn active_workspace_icon(&self) -> Option<String> {
        if self.is_private_workspace_active() {
            return None;
        }
        if let Some(ws_id) = self
            .state
            .window(self.window_id)
            .and_then(|w| w.workspace_id)
        {
            return self.state.workspace(ws_id).and_then(|w| w.icon.clone());
        }
        self.main_workspace_icon.clone()
    }

    /// Update the chosen icon slug for workspace `index` (`0` = Main, `1..` = named workspaces)
    /// and persist it cleanly to SQLite.
    pub fn set_workspace_icon_by_index(
        &mut self,
        index: usize,
        icon: Option<String>,
    ) -> Result<(), CoreError> {
        let normalized = icon
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "layers");
        let items = self.workspace_items();
        let Some(item) = items.get(index) else {
            return Err(CoreError::UnknownWindow(self.window_id));
        };
        if let Some(ws_id) = item.workspace_id {
            self.state.set_workspace_icon(ws_id, normalized)?;
            self.save_session_snapshot();
        } else {
            self.main_workspace_icon = normalized.clone();
            let now_ms = self.state.now_wall_ms() as i64;
            if let Some(store) = &mut self.store {
                let _ = store.set_preference("main_workspace_icon", normalized.as_deref(), now_ms);
            }
        }
        Ok(())
    }

    /// Active organization scope for the current window (`Workspace` or `Window`).
    #[must_use]
    pub fn active_org_scope(&self) -> OrgScope {
        self.state
            .window(self.window_id)
            .and_then(|w| w.workspace_id)
            .map(OrgScope::Workspace)
            .unwrap_or(OrgScope::Window(self.window_id))
    }

    /// Depth-ordered list of folders in the active workspace/window scope (empty in Private mode).
    #[must_use]
    pub fn folders_in_active_scope(&self) -> Vec<FolderSummary> {
        if self.is_private_workspace_active() {
            return Vec::new();
        }
        let scope = self.active_org_scope();
        let mut out = Vec::new();
        for folder in self.state.top_level_folders(scope) {
            let count = folder.pins.len() + folder.tabs.len();
            out.push(FolderSummary {
                id: folder.id,
                title: folder.title.clone(),
                kind: folder.kind,
                collapsed: folder.collapsed,
                depth: 1,
                item_count: count,
            });
            for &child_id in &folder.child_folders {
                if let Some(child) = self.state.folder(child_id) {
                    out.push(FolderSummary {
                        id: child.id,
                        title: child.title.clone(),
                        kind: child.kind,
                        collapsed: child.collapsed,
                        depth: 2,
                        item_count: child.pins.len() + child.tabs.len(),
                    });
                }
            }
        }
        out
    }

    /// Create a tab-group (`pinned = false`) or pinned (`pinned = true`) folder in the active scope.
    pub fn create_folder_in_active_scope(
        &mut self,
        raw_title: &str,
        parent: Option<FolderId>,
        pinned: bool,
    ) -> Result<FolderId, CoreError> {
        if self.is_private_workspace_active() {
            return Err(CoreError::PrivateWindowCannotStash(self.window_id));
        }
        let scope = self.active_org_scope();
        let kind = if let Some(pid) = parent {
            self.state.folder(pid).map(|f| f.kind).unwrap_or(if pinned {
                FolderKind::Pinned
            } else {
                FolderKind::Dynamic
            })
        } else if pinned {
            FolderKind::Pinned
        } else {
            FolderKind::Dynamic
        };
        let fid = self
            .state
            .create_folder(scope, parent, raw_title, kind, false)?;
        self.save_session_snapshot();
        Ok(fid)
    }

    /// Create a new folder and immediately move `tab_id` into it.
    pub fn create_folder_with_tab(
        &mut self,
        raw_title: &str,
        tab_id: TabId,
        pinned: bool,
    ) -> Result<FolderId, CoreError> {
        let fid = self.create_folder_in_active_scope(raw_title, None, pinned)?;
        self.state.move_tab_to_folder(tab_id, Some(fid))?;
        self.save_session_snapshot();
        Ok(fid)
    }

    /// Create a folder in a specific ordinary [`OrgScope`] and persist session snapshot.
    pub fn create_folder_in_scope(
        &mut self,
        scope: OrgScope,
        parent: Option<FolderId>,
        raw_title: &str,
        kind: FolderKind,
        collapsed: bool,
    ) -> Result<FolderId, CoreError> {
        let fid = self
            .state
            .create_folder(scope, parent, raw_title, kind, collapsed)?;
        self.save_session_snapshot();
        Ok(fid)
    }

    /// Rename an existing tab or pinned folder.
    pub fn rename_folder(&mut self, folder_id: FolderId, new_title: &str) -> Result<(), CoreError> {
        self.state.rename_folder(folder_id, new_title)?;
        self.save_session_snapshot();
        Ok(())
    }

    /// Move a folder under `new_parent` (`None` = top-level), enforcing depth <= 2 and acyclicity.
    pub fn move_folder(
        &mut self,
        folder_id: FolderId,
        new_parent: Option<FolderId>,
    ) -> Result<(), CoreError> {
        self.state.move_folder(folder_id, new_parent)?;
        self.save_session_snapshot();
        Ok(())
    }

    /// Reorder a folder within its parent folder (depth 2) or top-level scope (depth 1).
    pub fn reorder_folder(
        &mut self,
        folder_id: FolderId,
        new_index: usize,
    ) -> Result<usize, CoreError> {
        let idx = self.state.reorder_folder(folder_id, new_index)?;
        self.save_session_snapshot();
        Ok(idx)
    }

    /// Toggle a folder's collapsed state and persist session snapshot.
    pub fn toggle_folder(&mut self, folder_id: FolderId) -> Result<bool, CoreError> {
        let collapsed = self.state.toggle_folder(folder_id)?;
        self.save_session_snapshot();
        Ok(collapsed)
    }

    /// Set a folder's collapsed state explicitly and persist session snapshot.
    pub fn set_folder_collapsed(
        &mut self,
        folder_id: FolderId,
        collapsed: bool,
    ) -> Result<(), CoreError> {
        self.state.set_folder_collapsed(folder_id, collapsed)?;
        self.save_session_snapshot();
        Ok(())
    }

    /// Atomically validate and apply (or dry-run) an organization batch, saving session snapshot
    /// when `dry_run == false`.
    pub fn apply_organization_steps(
        &mut self,
        label: &str,
        steps: &[omasium_core::OrgBatchStep],
        dry_run: bool,
    ) -> Result<OrgBatchApplyResult, CoreError> {
        let (outcome, refs) =
            self.state
                .apply_organization_steps(label, steps, dry_run, Some(&mut self.engine))?;
        let _ = self.state.process_engine_events(&mut self.engine);
        let effects = self.engine.drain_effects();
        if !dry_run {
            self.save_session_snapshot();
        }
        Ok((outcome, refs, effects))
    }

    /// Undo a recorded atomic organization batch (by ID or latest) and persist session snapshot.
    pub fn undo_organization_batch(
        &mut self,
        batch_id: Option<omasium_core::BatchId>,
    ) -> Result<omasium_core::BatchId, CoreError> {
        let undone = match batch_id {
            Some(bid) => {
                self.state.undo_organization(bid)?;
                bid
            }
            None => self.state.undo_last_organization()?,
        };
        self.save_session_snapshot();
        Ok(undone)
    }

    /// Pin or unpin a folder (seamlessly converting grouped tabs <-> persistent pins).
    pub fn set_folder_pinned(
        &mut self,
        folder_id: FolderId,
        pinned: bool,
    ) -> Result<(), CoreError> {
        self.state.set_folder_pinned(folder_id, pinned)?;
        self.save_session_snapshot();
        Ok(())
    }

    pub fn reorder_tab(&mut self, tab: TabId, index: usize) -> Result<(), CoreError> {
        self.state.reorder_tab(self.window_id, tab, index)?;
        self.save_session_snapshot();
        Ok(())
    }

    pub fn reorder_tab_in_window(
        &mut self,
        window_id: WindowId,
        tab: TabId,
        index: usize,
    ) -> Result<usize, CoreError> {
        self.state.reorder_tab(window_id, tab, index)?;
        self.save_session_snapshot();
        Ok(self
            .state
            .window(window_id)
            .and_then(|w| w.tab_index(tab))
            .unwrap_or(0))
    }

    /// Move an open tab into `target_folder` (or back to ungrouped tabs when `None`).
    pub fn move_tab_to_folder(
        &mut self,
        tab_id: TabId,
        target_folder: Option<FolderId>,
    ) -> Result<(), CoreError> {
        self.state.move_tab_to_folder(tab_id, target_folder)?;
        if let Some(fid) = target_folder {
            let _ = self.state.set_folder_collapsed(fid, false);
        }
        self.save_session_snapshot();
        Ok(())
    }

    /// Move a persistent pin into `target_folder` (or back to top-level pins when `None`).
    pub fn move_pin_to_folder(
        &mut self,
        pin_id: PinId,
        target_folder: Option<FolderId>,
    ) -> Result<(), CoreError> {
        self.state.move_pin(pin_id, target_folder)?;
        if let Some(fid) = target_folder {
            let _ = self.state.set_folder_collapsed(fid, false);
        }
        self.save_session_snapshot();
        Ok(())
    }

    /// Open a new tab directly inside `folder_id` (pinned if folder is pinned, grouped otherwise).
    pub fn open_tab_in_folder(
        &mut self,
        folder_id: FolderId,
        page: Page,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        let opener = self.active_tab_id();
        let (tab_id, effects) = self.open_new_tab(page, opener, true)?;
        self.state.move_tab_to_folder(tab_id, Some(folder_id))?;
        let _ = self.state.set_folder_collapsed(folder_id, false);
        self.save_session_snapshot();
        Ok((tab_id, effects))
    }

    /// Dissolve a folder without closing any live tabs.
    pub fn ungroup_folder(&mut self, folder_id: FolderId) -> Result<(), CoreError> {
        self.state.ungroup_folder(folder_id)?;
        self.save_session_snapshot();
        Ok(())
    }

    /// Delete a folder (unlinking any live tabs back to ungrouped tabs).
    pub fn delete_folder(&mut self, folder_id: FolderId) -> Result<(), CoreError> {
        self.state.delete_folder(folder_id)?;
        self.save_session_snapshot();
        Ok(())
    }

    /// Reset all pins inside `folder_id` back to their saved `home_url`.
    pub fn reset_folder_pins(
        &mut self,
        folder_id: FolderId,
    ) -> Result<(usize, Vec<EngineEffect>), CoreError> {
        let reset = self
            .state
            .reset_folder_pins(folder_id, Some(&mut self.engine))?;
        let _ = self.state.process_engine_events(&mut self.engine);
        self.save_session_snapshot();
        Ok((reset.len(), self.engine.drain_effects()))
    }

    #[must_use]
    pub fn view_nav_state(&self, view_id: ViewId) -> ViewNavState {
        self.view_nav.get(&view_id).copied().unwrap_or_default()
    }

    #[must_use]
    pub fn active_nav_state(&self) -> ViewNavState {
        let Some(tab) = self.active_tab() else {
            return ViewNavState::default();
        };
        if let Some(vid) = tab.view_id
            && let Some(nav) = self.view_nav.get(&vid)
        {
            return *nav;
        }
        ViewNavState {
            is_loading: tab.is_loading,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
        }
    }

    #[must_use]
    pub fn mru_cycle(&self) -> Option<&MruCycleState> {
        self.state
            .window(self.window_id)
            .and_then(|w| w.mru_cycle.as_ref())
    }

    /// Quiet label for the top-left workspace/profile chip (`Main`, workspace name, or `Private`).
    #[must_use]
    pub fn workspace_chip_label(&self) -> String {
        if self.is_private_workspace_active() {
            return "Private".into();
        }
        if let Some(ws_id) = self
            .state
            .window(self.window_id)
            .and_then(|w| w.workspace_id)
            && let Some(ws) = self.state.workspace(ws_id)
        {
            return ws.name.clone();
        }
        self.active_profile_name()
    }

    /// Name of the active tab's actual profile (defaults to `"Main"`).
    #[must_use]
    pub fn active_profile_name(&self) -> String {
        let pid = self
            .active_tab()
            .map(|t| t.profile_id)
            .unwrap_or_else(|| self.state.default_profile_id());
        self.state
            .profile(pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Main".into())
    }

    /// Allocate a process-wide non-colliding auxiliary `ViewId` (used for offscreen DevTools views).
    pub fn allocate_auxiliary_view_id(&mut self) -> ViewId {
        let id = ViewId::new(NEXT_GLOBAL_AUX_VIEW_ID.fetch_add(1, Ordering::Relaxed));
        self.next_aux_view_id = id.raw().saturating_add(1);
        id
    }

    /// Active workspace's `WorkspaceId` (or `None` when on default `"Main"` / Private window).
    #[must_use]
    pub fn active_workspace_id(&self) -> Option<WorkspaceId> {
        self.state.window(self.window_id)?.workspace_id
    }

    /// Optional persistent CEF storage key (`Some("studio-...")` for non-default profiles,
    /// `None` for the default `Main` profile or Private views).
    #[must_use]
    pub fn view_profile_storage_key(&self, view_id: ViewId) -> Option<String> {
        if self.engine.view_is_private(view_id) {
            return None;
        }
        let tab = self.state.tab_by_view(view_id)?;
        let profile = self.state.profile(tab.profile_id)?;
        (!profile.is_default)
            .then(|| profile.storage_key.clone())
            .flatten()
    }

    /// Current navigable web [`Route`] for `view_id`, used to rehydrate surviving views
    /// cleanly whenever `omasium-cef` restarts or switches render mode (e.g. Vulkan -> Software).
    #[must_use]
    pub fn view_current_route(&self, view_id: ViewId) -> Option<Route> {
        let tab = self.state.tab_by_view(view_id)?;
        match Page::from_stored_url(&tab.current_url) {
            Page::Web(route) => Some(route),
            _ => None,
        }
    }

    /// Return `(profile_id_str, profile_name, is_private)` for `view_id`.
    #[must_use]
    pub fn profile_info_for_view(&self, view_id: ViewId) -> (String, String, bool) {
        if self.engine.view_is_private(view_id) {
            return ("private".to_owned(), "Private".to_owned(), true);
        }
        let pid = self
            .state
            .tab_by_view(view_id)
            .map(|t| t.profile_id)
            .unwrap_or_else(|| self.state.default_profile_id());
        let name = self
            .state
            .profile(pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Main".to_owned());
        (pid.as_ulid().to_string(), name, false)
    }

    /// Active tab's `ProfileId` (falling back to the default `Main` profile).
    #[must_use]
    pub fn active_profile_id(&self) -> ProfileId {
        self.active_tab()
            .map(|t| t.profile_id)
            .unwrap_or_else(|| self.state.default_profile_id())
    }

    /// Profile explicitly assigned to the active workspace (or `None` when inheriting `Main`).
    #[must_use]
    pub fn active_workspace_assigned_profile_id(&self) -> Option<ProfileId> {
        let ws_id = self.state.window(self.window_id)?.workspace_id?;
        self.state.workspace(ws_id)?.assigned_profile_id
    }

    /// All human browser profiles in creation order, with live open-tab counts.
    #[must_use]
    pub fn profiles(&self) -> Vec<ProfileItem> {
        self.state
            .profiles()
            .into_iter()
            .map(|p| {
                let tab_count = self
                    .state
                    .windows()
                    .iter()
                    .flat_map(|w| w.tabs.iter())
                    .filter(|&&tid| self.state.tab(tid).is_some_and(|t| t.profile_id == p.id))
                    .count();
                ProfileItem {
                    id: p.id,
                    name: p.name.clone(),
                    storage_key: p.storage_key.clone(),
                    is_default: p.is_default,
                    tab_count,
                }
            })
            .collect()
    }

    /// Create a new persistent isolated human profile (e.g. `"Work"`, `"Studio"`).
    pub fn create_profile(&mut self, name: &str) -> Result<ProfileId, String> {
        let pid = self
            .state
            .create_profile(name.trim().to_owned())
            .map_err(|e| e.to_string())?;
        self.ensure_profile_persisted(pid);
        self.save_session_snapshot();
        Ok(pid)
    }

    /// Assign an existing profile (or `None` to inherit `Main`) to the active workspace.
    /// Affects all newly opened tabs in this workspace while preserving existing tabs' profiles.
    pub fn assign_active_workspace_profile(
        &mut self,
        profile_id: Option<ProfileId>,
    ) -> Result<String, String> {
        let ws_id = self
            .state
            .window(self.window_id)
            .and_then(|w| w.workspace_id)
            .ok_or_else(|| {
                "Create or switch to a named workspace to assign a separate profile".to_owned()
            })?;
        self.state
            .assign_workspace_profile(ws_id, profile_id)
            .map_err(|e| e.to_string())?;
        if let Some(pid) = profile_id {
            self.ensure_profile_persisted(pid);
        }
        self.save_session_snapshot();
        let label = profile_id
            .and_then(|pid| self.state.profile(pid).map(|p| p.name.clone()))
            .unwrap_or_else(|| "Main".to_owned());
        Ok(label)
    }

    /// Create a new named workspace with optional icon and profile assignment, then switch to it.
    #[allow(dead_code)]
    pub fn create_and_activate_workspace_with_profile(
        &mut self,
        raw_name: &str,
        icon: Option<String>,
        profile_id: Option<ProfileId>,
    ) -> Result<(WorkspaceId, String, Vec<EngineEffect>), CoreError> {
        let (ws_id, created_name, mut effects) =
            self.create_and_activate_workspace_with_icon(raw_name, icon)?;
        if let Some(pid) = profile_id {
            self.state.assign_workspace_profile(ws_id, Some(pid))?;
            self.ensure_profile_persisted(pid);
            self.save_session_snapshot();
            effects.extend(self.engine.drain_effects());
        }
        Ok((ws_id, created_name, effects))
    }

    /// Handle a left-rail drag-and-drop operation for a dragged open tab.
    pub fn handle_rail_tab_drop(
        &mut self,
        dragged_tab_id: TabId,
        target: RailDropTarget,
    ) -> Result<Vec<EngineEffect>, String> {
        if self.state.tab(dragged_tab_id).is_none() {
            return Err("tab no longer exists".into());
        }
        match target {
            RailDropTarget::BeforeTab(target_tab_id) => {
                if dragged_tab_id == target_tab_id {
                    return Ok(Vec::new());
                }
                let target_folder = self.state.tab(target_tab_id).and_then(|t| t.folder_id);
                let current_folder = self.state.tab(dragged_tab_id).and_then(|t| t.folder_id);
                if current_folder != target_folder {
                    let _ = self.state.move_tab_to_folder(dragged_tab_id, target_folder);
                }
                if let Some(target_idx) = self
                    .state
                    .window(self.window_id)
                    .and_then(|w| w.tab_index(target_tab_id))
                {
                    self.state
                        .reorder_tab(self.window_id, dragged_tab_id, target_idx)
                        .map_err(|e| e.to_string())?;
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
            RailDropTarget::IntoFolder(folder_id) => {
                let kind = self
                    .state
                    .folder(folder_id)
                    .map(|f| f.kind)
                    .ok_or_else(|| "folder not found".to_owned())?;
                if kind == FolderKind::Pinned {
                    if self.is_private_workspace_active() {
                        return Err("Cannot pin tabs in an ephemeral Private workspace".into());
                    }
                    let _pin_id = self
                        .state
                        .pin_tab(dragged_tab_id, Some(folder_id))
                        .map_err(|e| e.to_string())?;
                } else {
                    self.state
                        .move_tab_to_folder(dragged_tab_id, Some(folder_id))
                        .map_err(|e| e.to_string())?;
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
            RailDropTarget::PinnedZone => {
                if self.is_private_workspace_active() {
                    return Err("Cannot pin tabs in an ephemeral Private workspace".into());
                }
                if let Some(pin_id) = self.state.tab(dragged_tab_id).and_then(|t| t.pin_id) {
                    let _ = self.move_pin_to_folder(pin_id, None);
                } else {
                    self.state
                        .pin_tab(dragged_tab_id, None)
                        .map_err(|e| e.to_string())?;
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
            RailDropTarget::OpenUnfiledZone => {
                if let Some(pin_id) = self.state.tab(dragged_tab_id).and_then(|t| t.pin_id) {
                    self.state.unpin(pin_id).map_err(|e| e.to_string())?;
                }
                if self
                    .state
                    .tab(dragged_tab_id)
                    .and_then(|t| t.folder_id)
                    .is_some()
                {
                    self.state
                        .move_tab_to_folder(dragged_tab_id, None)
                        .map_err(|e| e.to_string())?;
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
        }
    }

    /// Handle a left-rail drag-and-drop operation for a dragged pinned item.
    pub fn handle_rail_pin_drop(
        &mut self,
        dragged_pin_id: PinId,
        target: RailDropTarget,
    ) -> Result<Vec<EngineEffect>, String> {
        if self.state.pin(dragged_pin_id).is_none() {
            return Err("pin no longer exists".into());
        }
        match target {
            RailDropTarget::IntoFolder(folder_id) => {
                let kind = self
                    .state
                    .folder(folder_id)
                    .map(|f| f.kind)
                    .ok_or_else(|| "folder not found".to_owned())?;
                if kind == FolderKind::Pinned {
                    self.move_pin_to_folder(dragged_pin_id, Some(folder_id))
                        .map_err(|e| e.to_string())?;
                } else if let Some(tid) = self.state.pin(dragged_pin_id).and_then(|p| p.tab_id) {
                    self.state
                        .unpin(dragged_pin_id)
                        .map_err(|e| e.to_string())?;
                    self.state
                        .move_tab_to_folder(tid, Some(folder_id))
                        .map_err(|e| e.to_string())?;
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
            RailDropTarget::PinnedZone => {
                self.move_pin_to_folder(dragged_pin_id, None)
                    .map_err(|e| e.to_string())?;
                self.save_session_snapshot();
                Ok(Vec::new())
            }
            RailDropTarget::OpenUnfiledZone | RailDropTarget::BeforeTab(_) => {
                let tab_id = self.state.pin(dragged_pin_id).and_then(|p| p.tab_id);
                self.state
                    .unpin(dragged_pin_id)
                    .map_err(|e| e.to_string())?;
                if let (RailDropTarget::BeforeTab(target_tid), Some(tid)) = (target, tab_id) {
                    let target_folder = self.state.tab(target_tid).and_then(|t| t.folder_id);
                    let _ = self.state.move_tab_to_folder(tid, target_folder);
                    if let Some(target_idx) = self
                        .state
                        .window(self.window_id)
                        .and_then(|w| w.tab_index(target_tid))
                    {
                        let _ = self.state.reorder_tab(self.window_id, tid, target_idx);
                    }
                }
                self.save_session_snapshot();
                Ok(Vec::new())
            }
        }
    }

    /// Look up a persisted site permission decision for `view_id` + `origin` + `permission`.
    /// Private views never read or write persisted decisions.
    #[must_use]
    pub fn site_permission_for_view(
        &self,
        view_id: ViewId,
        origin: &str,
        permission: &str,
    ) -> Option<SitePermissionDecision> {
        let (profile_id, _, is_private) = self.profile_info_for_view(view_id);
        if is_private {
            return None;
        }
        self.store
            .as_ref()?
            .get_site_permission(&profile_id, origin, permission)
            .ok()
            .flatten()
    }

    /// Persist a site permission decision (ignored for Private views).
    pub fn record_site_permission(
        &mut self,
        profile_id: &str,
        origin: &str,
        permission: &str,
        decision: SitePermissionDecision,
        is_private: bool,
    ) {
        if is_private || profile_id == "private" {
            return;
        }
        let now_ms = current_wall_ms_i64();
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_site_permission(profile_id, origin, permission, decision, now_ms);
        }
    }

    /// Revoke a saved site permission decision so the site prompts again next time.
    pub fn revoke_site_permission(&mut self, profile_id: &str, origin: &str, permission: &str) {
        if let Some(store) = self.store.as_mut() {
            let _ = store.delete_site_permission(profile_id, origin, permission);
        }
    }

    /// List persisted site permissions for the active tab's `(profile_id, origin)`.
    #[must_use]
    pub fn site_permissions_for_active_origin(
        &self,
    ) -> (String, Option<String>, Vec<SitePermissionRecord>) {
        if self.is_private_workspace_active() {
            return ("private".to_owned(), None, Vec::new());
        }
        let pid = self.active_profile_id().as_ulid().to_string();
        let origin = self
            .active_tab()
            .and_then(|t| origin_from_url(&t.current_url));
        let Some(ref origin_str) = origin else {
            return (pid, None, Vec::new());
        };
        let records = self
            .store
            .as_ref()
            .and_then(|s| s.list_site_permissions(&pid, Some(origin_str)).ok())
            .unwrap_or_default();
        (pid, origin, records)
    }

    /// Look up saved per-host zoom level (`0.0` = 100%) for the given `(view_id, url)`.
    #[must_use]
    pub fn saved_zoom_for_view_url(&self, view_id: ViewId, url: &str) -> Option<f64> {
        let (profile_id, _, is_private) = self.profile_info_for_view(view_id);
        if is_private {
            return None;
        }
        let host = host_from_url(url);
        if host.is_empty() {
            return None;
        }
        self.store
            .as_ref()?
            .get_site_zoom(&profile_id, &host)
            .ok()
            .flatten()
    }

    /// Persist per-host zoom level for the active view (skipped in Private windows).
    pub fn save_zoom_for_view(&mut self, view_id: ViewId, url: &str, zoom_level: f64) {
        let (profile_id, _, is_private) = self.profile_info_for_view(view_id);
        if is_private {
            return;
        }
        let host = host_from_url(url);
        if host.is_empty() {
            return;
        }
        let now_ms = current_wall_ms_i64();
        if let Some(store) = self.store.as_mut() {
            let _ = store.set_site_zoom(&profile_id, &host, zoom_level, now_ms);
        }
    }

    /// 1-based ordinal for a `ViewId` (used for Phase 1/2 log compatibility: `"tab 1"`).
    #[must_use]
    pub fn tab_number_for_view(&self, view_id: ViewId) -> usize {
        let Some(tab_id) = self.state.tab_by_view(view_id).map(|t| t.id) else {
            return 1;
        };
        self.state
            .window(self.window_id)
            .and_then(|w| w.tab_index(tab_id))
            .map_or(1, |idx| idx + 1)
    }

    /// Open a new tab (`Ctrl+T` or centered `+`), recording `opener_tab_id`.
    pub fn open_new_tab(
        &mut self,
        page: Page,
        opener_tab_id: Option<TabId>,
        activate: bool,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        self.open_new_tab_in_profile(page, opener_tab_id, None, activate)
    }

    /// Open a new tab targeting an explicit profile override (used by routing rules
    /// and multi-profile launches).
    pub fn open_new_tab_in_profile(
        &mut self,
        page: Page,
        opener_tab_id: Option<TabId>,
        profile_override: Option<ProfileId>,
        activate: bool,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        let tab_id = self.state.open_tab(
            self.window_id,
            page.address(),
            OpenTabOptions {
                opener_tab_id,
                profile_override,
                activate,
                title: Some(page.default_title().to_owned()),
                ..Default::default()
            },
            &mut self.engine,
        )?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok((tab_id, self.engine.drain_effects()))
    }

    /// Adopt a Chromium-created child. Never issue CreateView or Navigate here:
    /// the original request may carry a body and a live window.opener.
    pub fn adopt_browser_child(
        &mut self,
        opener: ViewId,
        child: ViewId,
        target: &str,
        background: bool,
    ) -> Option<(TabId, Vec<EngineEffect>)> {
        if child.raw() < CHILD_VIEW_BASE
            || self.engine.views.contains_key(&child)
            || !self.is_view_visible(opener)
            || !(target == "about:blank" || omasium::is_valid_http_url(target))
        {
            return None;
        }
        let parent = self.tab_by_view(opener)?;
        let (tab_id, profile_id) = (parent.id, parent.profile_id);
        self.engine.adopted_view_pending = Some((child, None));
        let opened = self.open_new_tab_in_profile(
            Page::Web(Route::Web(target.to_owned())),
            Some(tab_id),
            Some(profile_id),
            !background,
        );
        self.engine.adopted_view_pending = None;
        opened.ok()
    }

    /// Switch focus to `tab_id`, retiring hidden GPU pools via `SetHidden(true)` and
    /// waking `T3: Frozen` tabs instantaneously via `Page.setWebLifecycleState("active")`.
    pub fn activate_tab(&mut self, tab_id: TabId) -> Result<Vec<EngineEffect>, CoreError> {
        if self.active_tab_id() == Some(tab_id) {
            return Ok(Vec::new());
        }
        let was_frozen = self
            .state
            .tab(tab_id)
            .is_some_and(|t| t.tier() == TabLifecycleTier::T3Frozen);
        if let Err(err) =
            self.ram_engine
                .wake_and_activate_tab(&mut self.state, tab_id, &mut self.engine)
        {
            match err {
                omasium_ram::RamError::Core(c) => return Err(c),
                omasium_ram::RamError::UnknownTab(id) => return Err(CoreError::UnknownTab(id)),
                omasium_ram::RamError::Engine(e) => return Err(CoreError::Engine(e)),
                omasium_ram::RamError::ForbiddenCdpMethod { .. } => {
                    self.state.activate_tab(tab_id, &mut self.engine)?;
                }
            }
        }
        if was_frozen
            && let Some(vid) = self.state.tab(tab_id).and_then(|t| t.view_id)
            && let Some(rev) = self
                .state
                .tab(tab_id)
                .map(|t| t.lifecycle.activity_revision)
        {
            let _ = self.engine.apply_lifecycle_op(
                vid,
                TabLifecycleOp::SetWebLifecycleState {
                    state: WebLifecycleState::Active,
                    expected_revision: rev,
                },
            );
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Apply `MemoryConfig` from `config.lua` (preserving any user-persisted preset choice).
    pub fn apply_memory_config(&mut self, config: &MemoryConfig) {
        self.memory_config = config.clone();
        let preset = self.ram_engine.policy().preset;
        let policy = RamPolicy::from_config(
            &self.memory_config,
            preset,
            self.machine_ram_mib,
            &RamPolicyOverrides::default(),
        );
        self.ram_engine.set_policy(policy);
        self.ram_engine.sync_policy_to_state(&mut self.state);
    }

    /// Switch the live RAM management preset (`Light | Balanced | Performance`) without
    /// discarding any live tabs, and persist the user's choice in SQLite preferences.
    pub fn set_memory_preset(&mut self, preset: MemoryPreset) {
        let policy = RamPolicy::from_config(
            &self.memory_config,
            preset,
            self.machine_ram_mib,
            &RamPolicyOverrides::default(),
        );
        self.ram_engine.set_policy(policy);
        self.ram_engine.sync_policy_to_state(&mut self.state);
        let now_ms = self.state.now_wall_ms() as i64;
        if let Some(ref mut store) = self.store {
            let slug = match preset {
                MemoryPreset::Light => "light",
                MemoryPreset::Balanced => "balanced",
                MemoryPreset::Performance => "performance",
                MemoryPreset::Custom => "custom",
            };
            let _ = store.set_preference("memory_preset", Some(slug), now_ms);
        }
    }

    /// Current active RAM preset.
    #[allow(dead_code)]
    #[must_use]
    pub fn memory_preset(&self) -> MemoryPreset {
        self.ram_engine.policy().preset
    }

    /// Execute one periodic `omasium-ram` Linux PSI / headroom / freeze-first tick.
    pub fn tick_ram_engine(&mut self) -> (Vec<EngineEffect>, Option<RamTickReport>) {
        match self
            .ram_engine
            .tick_and_process(&mut self.state, &mut self.engine)
        {
            Ok((report, _events)) => {
                let effects = self.engine.drain_effects();
                (effects, Some(report))
            }
            Err(_) => (self.engine.drain_effects(), None),
        }
    }

    /// Immediately freeze eligible unprotected hidden `T2: Hidden` tabs (`T2 -> T3`) via
    /// CDP `Page.setWebLifecycleState("frozen")`, preserving active, split, audible, and
    /// draft-protected tabs untouched.
    pub fn freeze_idle_tabs_now(&mut self) -> (usize, Vec<EngineEffect>) {
        let now = self.state.now_monotonic();
        let candidates: Vec<(TabId, ViewId, u64)> = self
            .state
            .tabs()
            .into_iter()
            .filter_map(|tab| {
                if tab.tier() != TabLifecycleTier::T2Hidden {
                    return None;
                }
                let vid = tab.view_id?;
                let protections = self.ram_engine.tab_protections(&self.state, tab, now);
                if protections.iter().any(|p| {
                    p.blocks_freeze()
                        && !matches!(p, omasium_ram::TabProtection::RecentUserInteraction { .. })
                }) {
                    return None;
                }
                Some((tab.id, vid, tab.lifecycle.activity_revision))
            })
            .collect();

        let mut frozen_count = 0usize;
        for (_tab_id, vid, rev) in candidates {
            if self
                .engine
                .apply_lifecycle_op(
                    vid,
                    TabLifecycleOp::SetWebLifecycleState {
                        state: WebLifecycleState::Frozen,
                        expected_revision: rev,
                    },
                )
                .is_ok()
            {
                frozen_count += 1;
            }
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        (frozen_count, self.engine.drain_effects())
    }

    /// Full browser-wide RAM status snapshot (`PressureLevel`, headroom, `T0`–`T5` counts, tabs).
    #[must_use]
    pub fn memory_status(&self) -> BrowserMemoryStatus {
        self.ram_engine.memory_status(&self.state)
    }

    /// Detailed memory tier & protection explanation for the currently focused tab.
    #[must_use]
    pub fn active_tab_memory_explanation(&self) -> Option<TabMemoryExplanation> {
        let tid = self.active_tab_id()?;
        self.ram_engine.explain_tab_memory(&self.state, tid).ok()
    }

    /// Activate a rail entry by 1-based position (`Ctrl+1`..`Ctrl+9`).
    /// `Ctrl+9` selects the 9th entry or the last entry if fewer than 9 exist.
    pub fn activate_rail_slot(
        &mut self,
        one_based_slot: usize,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        if one_based_slot == 0 {
            return Ok(Vec::new());
        }
        let entries = self.rail_entries();
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let entry = if one_based_slot == 9 {
            entries.get(8).or_else(|| entries.last()).copied()
        } else {
            entries.get(one_based_slot - 1).copied()
        };
        let Some(entry) = entry else {
            return Ok(Vec::new());
        };
        self.activate_rail_entry(entry)
    }

    /// Activate an explicit [`RailEntry`] (Pin, Tab, SplitPair, or Folder).
    pub fn activate_rail_entry(
        &mut self,
        entry: RailEntry,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        match entry {
            RailEntry::Tab(tab_id) => self.activate_tab(tab_id),
            RailEntry::Pin(pin_id) => {
                let _ = self
                    .state
                    .activate_pin(pin_id, self.window_id, &mut self.engine)?;
                let _ = self.state.process_engine_events(&mut self.engine);
                Ok(self.engine.drain_effects())
            }
            RailEntry::SplitPair(pair_id) => {
                if let Some(pair) = self.state.split_pair(pair_id) {
                    let target = match pair.last_focused {
                        SplitPane::Primary => pair.primary,
                        SplitPane::Secondary => pair.secondary,
                    };
                    self.activate_tab(target)
                } else {
                    Ok(Vec::new())
                }
            }
            RailEntry::Folder { folder_id, .. } => {
                let _ = self.state.toggle_folder(folder_id);
                Ok(Vec::new())
            }
        }
    }

    /// Step previous (`forward = false`, `Ctrl+PageUp`) or next (`forward = true`,
    /// `Ctrl+PageDown`) in visible rail order.
    pub fn step_rail_tab(&mut self, forward: bool) -> Result<Vec<EngineEffect>, CoreError> {
        let ordered_tabs: Vec<TabId> = self
            .rail_entries()
            .into_iter()
            .filter_map(|entry| match entry {
                RailEntry::Tab(tid) => Some(tid),
                RailEntry::Pin(pid) => self.state.pin(pid).and_then(|p| p.tab_id),
                RailEntry::SplitPair(pair_id) => {
                    self.state
                        .split_pair(pair_id)
                        .map(|p| match p.last_focused {
                            SplitPane::Primary => p.primary,
                            SplitPane::Secondary => p.secondary,
                        })
                }
                RailEntry::Folder { .. } => None,
            })
            .collect();
        if ordered_tabs.len() <= 1 {
            return Ok(Vec::new());
        }
        let current_idx = self
            .active_tab_id()
            .and_then(|active| ordered_tabs.iter().position(|&id| id == active))
            .unwrap_or(0);
        let len = ordered_tabs.len();
        let next_idx = if forward {
            (current_idx + 1) % len
        } else {
            (current_idx + len - 1) % len
        };
        self.activate_tab(ordered_tabs[next_idx])
    }

    /// Close `tab_id`, push onto the `Ctrl+Shift+T` reopen stack (for non-private tabs),
    /// and return focus via `BrowserState` (`opener_tab_id` -> MRU fallback).
    ///
    /// Returns `(next_active_tab, effects)`. When `next_active_tab` is `None` and
    /// `tab_count() == 0`, the caller should close the window.
    pub fn close_tab(
        &mut self,
        tab_id: TabId,
    ) -> Result<(Option<TabId>, Vec<EngineEffect>), CoreError> {
        if let Some(tab) = self.state.tab(tab_id)
            && !tab.is_private
            && !tab.view_id.is_some_and(|id| id.raw() >= POPUP_VIEW_BASE)
        {
            let former_index = self
                .state
                .window(self.window_id)
                .and_then(|w| w.tab_index(tab_id))
                .unwrap_or(0);
            self.closed_tabs.push(ClosedTabEntry {
                url: tab.current_url.clone(),
                title: tab_display_label(&tab.title, &tab.current_url),
                profile_id: tab.profile_id,
                opener_tab_id: tab.opener_tab_id,
                former_index,
            });
        }
        let next = self.state.close_tab(tab_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok((next, self.engine.drain_effects()))
    }

    /// Reopen the most recently closed tab (`Ctrl+Shift+T`), restoring its prior
    /// URL, title, profile, and approximate rail position.
    pub fn reopen_closed_tab(&mut self) -> Result<Option<(TabId, Vec<EngineEffect>)>, CoreError> {
        let Some(entry) = self.closed_tabs.pop() else {
            return Ok(None);
        };
        let opener = entry
            .opener_tab_id
            .filter(|id| self.state.tab(*id).is_some());
        let tab_id = self.state.open_tab(
            self.window_id,
            entry.url,
            OpenTabOptions {
                opener_tab_id: opener,
                profile_override: Some(entry.profile_id),
                activate: true,
                title: Some(entry.title),
                cold: false,
            },
            &mut self.engine,
        )?;
        let _ = self
            .state
            .reorder_tab(self.window_id, tab_id, entry.former_index);
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(Some((tab_id, self.engine.drain_effects())))
    }

    /// True when the per-window `Ctrl+Shift+T` closed-tab stack has an entry to reopen.
    #[must_use]
    pub fn has_closed_tabs_to_reopen(&self) -> bool {
        !self.is_private_workspace_active() && !self.closed_tabs.is_empty()
    }

    /// Wake a cold, hibernated, or frozen tab into a live hidden background view
    /// without changing the window's active tab or stealing focus.
    pub fn wake_tab_in_background(
        &mut self,
        tab_id: TabId,
    ) -> Result<(ViewId, Vec<EngineEffect>), CoreError> {
        let view_id = self.state.wake_tab(tab_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok((view_id, self.engine.drain_effects()))
    }

    /// Protect (or unprotect) a tab from automatic RAM freezing and hibernation
    /// while an agent is actively controlling it in the background.
    pub fn set_tab_agent_protection(
        &mut self,
        tab_id: TabId,
        grant_key: &str,
        active: bool,
    ) -> Vec<EngineEffect> {
        if active {
            let _ = self
                .state
                .add_tab_grant(tab_id, grant_key, Some(&mut self.engine));
        } else {
            let _ = self.state.remove_tab_grant(tab_id, grant_key);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        self.engine.drain_effects()
    }

    /// Navigate a specific tab to `page` without stealing active tab focus.
    pub fn navigate_tab(
        &mut self,
        tab_id: TabId,
        page: Page,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        // Thaw frozen background views silently before navigating so load starts immediately.
        if self
            .state
            .tab(tab_id)
            .is_some_and(|t| t.tier() == TabLifecycleTier::T3Frozen)
        {
            let _ = self.state.wake_tab(tab_id, &mut self.engine);
        }
        self.state
            .navigate_tab(tab_id, page.address(), &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Navigate the active tab to `page`.
    pub fn navigate_active(&mut self, page: Page) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(tab_id) = self.active_tab_id() else {
            let (_, effects) = self.open_new_tab(page, None, true)?;
            return Ok(effects);
        };
        self.navigate_tab(tab_id, page)
    }

    /// Reload a specific tab without stealing active tab focus (waking a cold/frozen
    /// tab silently in the background if needed).
    pub fn reload_tab(&mut self, tab_id: TabId) -> Result<Vec<EngineEffect>, CoreError> {
        let has_live_unfrozen = self
            .state
            .tab(tab_id)
            .is_some_and(|t| t.view_id.is_some() && t.tier() != TabLifecycleTier::T3Frozen);
        if has_live_unfrozen {
            self.state.reload_tab(tab_id, &mut self.engine)?;
        } else {
            let had_view = self.state.tab(tab_id).and_then(|t| t.view_id).is_some();
            let _ = self.state.wake_tab(tab_id, &mut self.engine)?;
            if had_view {
                self.state.reload_tab(tab_id, &mut self.engine)?;
            }
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Reload the active tab (waking/recreating its view if the CEF host crashed).
    pub fn reload_active(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(tab_id) = self.active_tab_id() else {
            return Ok(Vec::new());
        };
        let has_view = self.state.tab(tab_id).and_then(|t| t.view_id).is_some();
        if has_view {
            self.state.reload_tab(tab_id, &mut self.engine)?;
        } else {
            let _ = self.state.wake_tab(tab_id, &mut self.engine)?;
            self.state.activate_tab(tab_id, &mut self.engine)?;
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Navigate backward in a specific tab's history without stealing active tab focus.
    pub fn go_back_tab(&mut self, tab_id: TabId) -> Result<Vec<EngineEffect>, CoreError> {
        if self
            .state
            .tab(tab_id)
            .is_some_and(|t| t.tier() == TabLifecycleTier::T3Frozen)
        {
            let _ = self.state.wake_tab(tab_id, &mut self.engine);
        }
        self.state.go_back(tab_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    pub fn go_back_active(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(tab_id) = self.active_tab_id() else {
            return Ok(Vec::new());
        };
        let _ = self.state.go_back(tab_id, &mut self.engine);
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Navigate forward in a specific tab's history without stealing active tab focus.
    pub fn go_forward_tab(&mut self, tab_id: TabId) -> Result<Vec<EngineEffect>, CoreError> {
        if self
            .state
            .tab(tab_id)
            .is_some_and(|t| t.tier() == TabLifecycleTier::T3Frozen)
        {
            let _ = self.state.wake_tab(tab_id, &mut self.engine);
        }
        self.state.go_forward(tab_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    pub fn go_forward_active(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(tab_id) = self.active_tab_id() else {
            return Ok(Vec::new());
        };
        let _ = self.state.go_forward(tab_id, &mut self.engine);
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    pub fn stop_load_active(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(vid) = self.active_view_id() else {
            return Ok(Vec::new());
        };
        let _ = self.engine.stop_load(vid);
        if let Some(nav) = self.view_nav.get_mut(&vid) {
            nav.is_loading = false;
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Pin or unpin the active tab in this window's vertical left rail.
    pub fn toggle_pin_active(&mut self) -> Result<bool, CoreError> {
        let Some(tab_id) = self.active_tab_id() else {
            return Ok(false);
        };
        self.toggle_pin_tab(tab_id)
    }

    /// Pin or unpin an explicit tab in this window's vertical left rail.
    pub fn toggle_pin_tab(&mut self, tab_id: TabId) -> Result<bool, CoreError> {
        if let Some(pin_id) = self.state.tab(tab_id).and_then(|t| t.pin_id) {
            let _ = self.state.unpin(pin_id)?;
            Ok(false)
        } else {
            let _ = self.state.pin_tab(tab_id, None)?;
            Ok(true)
        }
    }

    /// Unpin a pinned tab by [`PinId`].
    pub fn unpin_by_id(&mut self, pin_id: PinId) -> Result<Option<TabId>, CoreError> {
        self.state.unpin(pin_id)
    }

    /// Duplicate an existing tab (opening an activated sibling with the same URL and title).
    pub fn duplicate_tab(
        &mut self,
        tab_id: TabId,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        let (url, title, profile_id) = {
            let tab = self
                .state
                .tab(tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            (tab.current_url.clone(), tab.title.clone(), tab.profile_id)
        };
        let new_id = self.state.open_tab(
            self.window_id,
            url,
            OpenTabOptions {
                opener_tab_id: Some(tab_id),
                profile_override: Some(profile_id),
                activate: true,
                title: (!title.is_empty()).then_some(title),
                cold: false,
            },
            &mut self.engine,
        )?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok((new_id, self.engine.drain_effects()))
    }

    /// Number of unpinned tabs in the active workspace other than `keep_tab_id`.
    #[must_use]
    pub fn other_unpinned_tab_count(&self, keep_tab_id: TabId) -> usize {
        self.state
            .window(self.window_id)
            .map(|w| {
                w.tabs
                    .iter()
                    .copied()
                    .filter(|&tid| {
                        tid != keep_tab_id && self.state.tab(tid).is_some_and(|t| !t.is_pinned())
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// Close every unpinned open tab in the active workspace other than `keep_tab_id`,
    /// returning `(closed_tab_ids, engine_effects)` so the shell can clean up Reader/MPRIS state.
    pub fn close_other_tabs_with_ids(
        &mut self,
        keep_tab_id: TabId,
    ) -> Result<(Vec<TabId>, Vec<EngineEffect>), CoreError> {
        let to_close: Vec<TabId> = self
            .state
            .window(self.window_id)
            .map(|w| {
                w.tabs
                    .iter()
                    .copied()
                    .filter(|&tid| {
                        tid != keep_tab_id && self.state.tab(tid).is_some_and(|t| !t.is_pinned())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut closed = Vec::with_capacity(to_close.len());
        let mut effects = Vec::new();
        for tid in to_close {
            if let Ok((_, fx)) = self.close_tab(tid) {
                closed.push(tid);
                effects.extend(fx);
            }
        }
        if self.active_tab_id() != Some(keep_tab_id)
            && self.state.tab(keep_tab_id).is_some()
            && let Ok(fx) = self.activate_tab(keep_tab_id)
        {
            effects.extend(fx);
        }
        Ok((closed, effects))
    }

    /// Close every unpinned open tab in the active workspace other than `keep_tab_id`.
    #[cfg(test)]
    pub fn close_other_tabs(&mut self, keep_tab_id: TabId) -> Result<Vec<EngineEffect>, CoreError> {
        self.close_other_tabs_with_ids(keep_tab_id)
            .map(|(_, effects)| effects)
    }

    /// Open `url` in a new tab paired with the currently active tab in a bounded 2-pane split
    /// (replacing any existing split cleanly so opening a new split link always succeeds).
    pub fn open_url_in_split_view(
        &mut self,
        url: &str,
    ) -> Result<(TabId, Vec<EngineEffect>), CoreError> {
        let mut effects = Vec::new();
        if self.active_split().is_some() {
            let _ = self.state.unsplit(self.window_id, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
            effects.extend(self.engine.drain_effects());
        }
        let primary = self.active_tab_id();
        let page = Page::from_stored_url(url);
        let (secondary, open_fx) = self.open_new_tab(page, primary, true)?;
        effects.extend(open_fx);
        if let Some(primary_id) = primary
            && primary_id != secondary
            && self
                .state
                .split_tabs(
                    self.window_id,
                    primary_id,
                    secondary,
                    SplitOptions::default(),
                    &mut self.engine,
                )
                .is_ok()
        {
            let _ = self.state.process_engine_events(&mut self.engine);
            self.show_all_visible_views_in_active_window();
            effects.extend(self.engine.drain_effects());
        }
        Ok((secondary, effects))
    }

    pub fn restore_pair(
        &mut self,
        pair: omasium_core::SplitPair,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        let fx = self.split_existing_tabs(
            pair.primary,
            pair.secondary,
            SplitOptions {
                axis: pair.axis,
                ratio: pair.ratio,
                focused: pair.last_focused,
            },
        )?;
        if pair.pinned
            && let Some(id) = self.tab(pair.primary).and_then(|t| t.split_pair_id)
        {
            self.state.set_split_pinned(id, true)?;
        }
        Ok(fx)
    }

    /// Pair two specific existing tabs without substituting a focused tab.
    pub fn split_existing_tabs(
        &mut self,
        primary: TabId,
        secondary: TabId,
        options: SplitOptions,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        self.state.split_tabs(
            self.window_id,
            primary,
            secondary,
            options,
            &mut self.engine,
        )?;
        let _ = self.state.process_engine_events(&mut self.engine);
        self.show_all_visible_views_in_active_window();
        Ok(self.engine.drain_effects())
    }

    /// Pair `target_tab_id` with the active tab in a 2-pane split (replacing any prior split
    /// cleanly, or activating `target_tab_id` if no distinct partner tab exists).
    pub fn open_tab_in_split_view(
        &mut self,
        target_tab_id: TabId,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        let mut effects = Vec::new();
        if let Some(split) = self.active_split() {
            if (split.primary == target_tab_id && split.focused == SplitPane::Secondary)
                || (split.secondary == target_tab_id && split.focused == SplitPane::Primary)
            {
                let target_pane = if split.primary == target_tab_id {
                    SplitPane::Primary
                } else {
                    SplitPane::Secondary
                };
                return self.focus_split_pane(target_pane);
            }
            if split.primary == target_tab_id || split.secondary == target_tab_id {
                return Ok(Vec::new());
            }
            let _ = self.state.unsplit(self.window_id, &mut self.engine);
            let _ = self.state.process_engine_events(&mut self.engine);
            effects.extend(self.engine.drain_effects());
        }
        let partner = self
            .active_tab_id()
            .filter(|&id| id != target_tab_id)
            .or_else(|| {
                self.state
                    .window(self.window_id)
                    .and_then(|w| w.tabs.iter().copied().find(|&id| id != target_tab_id))
            });
        if let Some(primary) = partner
            && self
                .state
                .split_tabs(
                    self.window_id,
                    primary,
                    target_tab_id,
                    SplitOptions::default(),
                    &mut self.engine,
                )
                .is_ok()
        {
            let _ = self.state.process_engine_events(&mut self.engine);
            self.show_all_visible_views_in_active_window();
            effects.extend(self.engine.drain_effects());
            return Ok(effects);
        }
        effects.extend(self.activate_tab(target_tab_id)?);
        Ok(effects)
    }

    /// Focus `Primary` or `Secondary` pane of the active 2-pane split.
    pub fn focus_split_pane(&mut self, pane: SplitPane) -> Result<Vec<EngineEffect>, CoreError> {
        self.state
            .focus_split_pane(self.window_id, pane, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// If `tab_id` is the unfocused pane of the active split, switch focus to it cleanly.
    pub fn focus_tab_if_in_active_split(
        &mut self,
        tab_id: TabId,
    ) -> Result<Vec<EngineEffect>, CoreError> {
        let Some(split) = self.active_split() else {
            return Ok(Vec::new());
        };
        if split.primary == tab_id && split.focused != SplitPane::Primary {
            return self.focus_split_pane(SplitPane::Primary);
        }
        if split.secondary == tab_id && split.focused != SplitPane::Secondary {
            return self.focus_split_pane(SplitPane::Secondary);
        }
        Ok(Vec::new())
    }

    /// Update the active split ratio (clamped strictly to `0.25..=0.75`).
    pub fn set_split_ratio(&mut self, ratio: f32) -> Result<f32, CoreError> {
        self.state.set_split_ratio(self.window_id, ratio)
    }

    /// Double-click divider reset to balanced `0.5 / 0.5`.
    pub fn reset_split_ratio(&mut self) -> Result<f32, CoreError> {
        self.state.reset_split_ratio(self.window_id)
    }

    /// Swap left/right (or top/bottom) split panes while preserving focused tab.
    pub fn swap_split_panes(&mut self) -> Result<(), CoreError> {
        self.state.swap_split_panes(self.window_id)
    }

    /// Flip split axis between side-by-side (`Horizontal`) and stacked (`Vertical`).
    pub fn flip_split_axis(&mut self) -> Result<SplitAxis, CoreError> {
        self.state.flip_split_axis(self.window_id)
    }

    /// Exit split view, keeping the focused pane active and retiring its sibling to hidden.
    pub fn unsplit_active(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        self.state.unsplit(self.window_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    /// Begin or step the frozen `Ctrl+Tab` MRU switcher without mutating MRU order yet.
    pub fn begin_or_step_mru(&mut self, forward: bool) -> Option<TabId> {
        if self.mru_cycle().is_some() {
            self.state
                .step_mru_cycle(self.window_id, forward)
                .ok()
                .flatten()
        } else {
            let first = self.state.begin_mru_cycle(self.window_id).ok().flatten();
            if !forward {
                // `begin_mru_cycle` selects index 1 (previous tab); stepping backward
                // wraps cleanly to the oldest tab in the cycle.
                let _ = self.state.step_mru_cycle(self.window_id, false);
                self.state
                    .step_mru_cycle(self.window_id, false)
                    .ok()
                    .flatten()
            } else {
                first
            }
        }
    }

    /// Commit the active `Ctrl+Tab` cycle when `Ctrl` is released.
    pub fn commit_mru(&mut self) -> Result<Vec<EngineEffect>, CoreError> {
        if self.mru_cycle().is_none() {
            return Ok(Vec::new());
        }
        let _ = self
            .state
            .commit_mru_cycle(self.window_id, &mut self.engine)?;
        let _ = self.state.process_engine_events(&mut self.engine);
        Ok(self.engine.drain_effects())
    }

    pub fn cancel_mru(&mut self) {
        let _ = self.state.cancel_mru_cycle(self.window_id);
    }

    // -------------------------------------------------------------------------
    // Live CEF Event Ingestion into `BrowserState` + `omasium-store`
    // -------------------------------------------------------------------------

    pub fn on_cef_committed(&mut self, view_id: ViewId, doc: u64, route: &Route) {
        self.engine
            .set_view_route_from_cef(view_id, route.clone(), doc);
        let url = route.url().to_owned();
        let title = tab_display_label("", &url);
        let nav = self.view_nav_state(view_id);
        let (back, forward, core_doc) = self
            .state
            .tab_by_view(view_id)
            .map(|t| {
                let next_doc = t
                    .current_document_id
                    .map_or(doc.max(1), |cur| cur.raw().saturating_add(1).max(doc));
                (
                    nav.can_go_back || t.can_go_back,
                    nav.can_go_forward || t.can_go_forward,
                    next_doc,
                )
            })
            .unwrap_or((nav.can_go_back, nav.can_go_forward, doc.max(1)));
        self.engine
            .push_event(EngineEvent::NavigationCommitted(NavigationCommit {
                view_id,
                document_id: DocumentId::new(core_doc),
                url: url.clone(),
                title: title.clone(),
                kind: NavigationKind::Standard,
                is_main_frame: true,
                has_post_data: false,
                can_go_back: back,
                can_go_forward: forward,
                http_status: None,
            }));
        let _ = self.state.process_engine_events(&mut self.engine);
        self.last_recorded_visit.remove(&view_id);
        self.record_visit_for_view(view_id, &url, &title);
    }

    pub fn on_cef_address(&mut self, view_id: ViewId, doc: u64, route: &Route) {
        self.engine
            .set_view_route_from_cef(view_id, route.clone(), doc);
        let url = route.url().to_owned();
        let nav = self.view_nav_state(view_id);
        let (title, back, forward, next_doc) = self
            .state
            .tab_by_view(view_id)
            .map(|t| {
                let d = t
                    .current_document_id
                    .map_or(doc.max(1), |cur| cur.raw().max(doc).saturating_add(1));
                (
                    t.title.clone(),
                    nav.can_go_back || t.can_go_back,
                    nav.can_go_forward || t.can_go_forward,
                    d,
                )
            })
            .unwrap_or_else(|| {
                (
                    tab_display_label("", &url),
                    nav.can_go_back,
                    nav.can_go_forward,
                    doc.max(1),
                )
            });
        self.engine
            .push_event(EngineEvent::NavigationCommitted(NavigationCommit {
                view_id,
                document_id: DocumentId::new(next_doc),
                url: url.clone(),
                title: title.clone(),
                kind: NavigationKind::SameUrl,
                is_main_frame: true,
                has_post_data: false,
                can_go_back: back,
                can_go_forward: forward,
                http_status: None,
            }));
        let _ = self.state.process_engine_events(&mut self.engine);
        self.record_visit_for_view(view_id, &url, &title);
    }

    pub fn on_cef_title(&mut self, view_id: ViewId, doc: u64, title: &str) {
        let doc_id = self
            .state
            .tab_by_view(view_id)
            .and_then(|t| t.current_document_id)
            .unwrap_or_else(|| DocumentId::new(doc.max(1)));
        self.engine.push_event(EngineEvent::TitleChanged {
            view_id,
            document_id: doc_id,
            title: title.to_owned(),
        });
        let _ = self.state.process_engine_events(&mut self.engine);
        if let Some(url) = self
            .state
            .tab_by_view(view_id)
            .map(|t| t.current_url.clone())
        {
            self.record_visit_for_view(view_id, &url, title);
        }
    }

    #[allow(dead_code)]
    pub fn on_cef_loading(&mut self, view_id: ViewId, busy: bool) {
        let prev = self.view_nav.get(&view_id).copied().unwrap_or_default();
        self.on_cef_loading_state(view_id, busy, prev.can_go_back, prev.can_go_forward);
    }

    pub fn on_cef_loading_state(
        &mut self,
        view_id: ViewId,
        busy: bool,
        can_go_back: bool,
        can_go_forward: bool,
    ) {
        self.view_nav.insert(
            view_id,
            ViewNavState {
                is_loading: busy,
                can_go_back,
                can_go_forward,
            },
        );
        let doc_id = self
            .state
            .tab_by_view(view_id)
            .and_then(|t| t.current_document_id);
        self.engine.push_event(EngineEvent::LoadingStateChanged {
            view_id,
            document_id: doc_id,
            is_loading: busy,
        });
        let _ = self.state.process_engine_events(&mut self.engine);
    }

    pub fn on_cef_renderer_exited(&mut self, view_id: ViewId) {
        let doc_id = self
            .state
            .tab_by_view(view_id)
            .and_then(|t| t.current_document_id);
        self.engine.push_event(EngineEvent::RendererExited {
            view_id,
            document_id: doc_id,
            reason: RendererExitReason::Crashed,
        });
        let _ = self.state.process_engine_events(&mut self.engine);
    }

    pub fn on_cef_host_disconnected(&mut self, affected_views: Vec<ViewId>) {
        for &vid in &affected_views {
            self.engine.views.remove(&vid);
            self.view_nav.remove(&vid);
        }
        self.engine.push_event(EngineEvent::HostCrashed {
            incarnation: 1,
            affected_views,
        });
        let _ = self.state.process_engine_events(&mut self.engine);
    }

    // -------------------------------------------------------------------------
    // `omasium-store` Persistence, Archive & Right Panel Metadata
    // -------------------------------------------------------------------------

    pub fn set_session_owner(&mut self, session: Option<crate::session::Session>, key: u64) {
        self.persist_session &= session.is_some() && self.store.is_some();
        if self.persist_session {
            self.session = session.map(|s| (s, key));
        }
    }

    pub fn save_session_snapshot(&mut self) {
        if !self.persist_session {
            return;
        }
        // A popup cannot complete its handshake after restart. Snapshot the
        // normal close transition on a copy, preserving the opener and its split.
        let mut filtered = None;
        for (&vid, _) in self.engine.views.range(ViewId::new(POPUP_VIEW_BASE)..) {
            if let Some(tab) = self.state.tab_by_view(vid) {
                let (state, engine) =
                    filtered.get_or_insert_with(|| (self.state.clone(), self.engine.clone()));
                let _ = state.close_tab(tab.id, engine);
            }
        }
        let state = filtered.as_ref().map_or(&self.state, |(state, _)| state);
        if let Some((owner, key)) = &self.session {
            owner.publish(*key, state);
        } else if let Some(store) = &mut self.store
            && let Err(e) = store.save_session_snapshot(state)
        {
            eprintln!("omasium: cannot save session: {e}");
        }
    }

    fn ensure_profile_persisted(&mut self, profile_id: ProfileId) {
        let Some(prof) = self.state.profile(profile_id).cloned() else {
            return;
        };
        if prof.kind != omasium_core::ProfileKind::Human {
            return;
        }
        let now_ms = self.state.now_wall_ms();
        let Some(store) = &mut self.store else {
            return;
        };
        let hlc = store.next_hlc(now_ms).to_canonical_string();
        let _ = store.connection().execute(
            "INSERT OR IGNORE INTO profiles (id, name, kind, storage_key, is_default, sort_key, hlc_ts, deleted_at)
             VALUES (?1, ?2, 'human', ?3, ?4, '0000000000000000', ?5, NULL)",
            (
                prof.id.as_ulid().to_string(),
                prof.name,
                prof.storage_key,
                i64::from(prof.is_default),
                hlc,
            ),
        );
    }

    fn record_visit_for_view(&mut self, view_id: ViewId, raw_url: &str, title: &str) {
        let Some(tab) = self.state.tab_by_view(view_id) else {
            return;
        };
        if tab.is_private || view_id.raw() >= POPUP_VIEW_BASE {
            return;
        }
        let cleaned = canonical_url(raw_url);
        if cleaned.is_empty()
            || cleaned == "omasium://start"
            || cleaned == "omasium://about"
            || cleaned == "omasium://surface-test"
        {
            return;
        }
        let profile_id = tab.profile_id;
        let workspace_id = self
            .state
            .window(tab.window_id)
            .and_then(|w| w.workspace_id);
        let now_ms = self.state.now_wall_ms();
        let trimmed_title = title.trim();

        // Update the existing visit row in-place when the same `(view_id, canonical_url)`
        // fires commit -> address -> title in sequence instead of minting duplicate ULIDs.
        let (id, visited_at_ms, resolved_title) = if let Some(prev) =
            self.last_recorded_visit.get(&view_id)
            && prev.canonical_url == cleaned
        {
            let next_title = if !trimmed_title.is_empty() {
                trimmed_title.to_owned()
            } else {
                prev.title.clone()
            };
            (prev.id, prev.visited_at_ms, next_title)
        } else {
            let id = self.ulids.generate(now_ms);
            (id, now_ms as i64, trimmed_title.to_owned())
        };

        self.last_recorded_visit.insert(
            view_id,
            RecordedVisit {
                canonical_url: cleaned.clone(),
                id,
                visited_at_ms,
                title: resolved_title.clone(),
            },
        );

        self.ensure_profile_persisted(profile_id);
        let Some(store) = &mut self.store else {
            return;
        };
        let rec = VisitedHistoryRecord {
            id,
            profile_id,
            workspace_id,
            host: host_from_url(&cleaned),
            url: cleaned,
            title: resolved_title,
            excerpt: String::new(),
            visited_at_ms,
            hlc_ts: store.next_hlc(now_ms),
            deleted_at: None,
        };
        let _ = store.upsert_visited_history(&rec);
    }

    /// Save or unsave the active tab's canonical URL in `omasium-store` bookmarks (`Ctrl+D`),
    /// delegating `http(s)://` URLs through `omasium-library::BookmarkLibrary`.
    pub fn toggle_bookmark_active(&mut self) -> bool {
        let Some(tab) = self.active_tab().cloned() else {
            return false;
        };
        if tab.is_private {
            return false;
        }
        let canon = canonical_url(&tab.current_url);
        if canon.is_empty() {
            return false;
        }
        let now_ms = self.state.now_wall_ms();
        self.ensure_profile_persisted(tab.profile_id);
        let Some(store) = &mut self.store else {
            return false;
        };

        if tab.current_url.starts_with("http://") || tab.current_url.starts_with("https://") {
            let input = AddBookmarkInput::new(
                tab.profile_id,
                tab.current_url.clone(),
                tab_display_label(&tab.title, &tab.current_url),
                now_ms as i64,
            );
            return matches!(
                self.bookmark_library.toggle_bookmark(store, input),
                Ok(BookmarkToggleOutcome::Saved(_))
            );
        }

        if let Ok(existing) = store.list_bookmarks()
            && let Some(found) = existing
                .into_iter()
                .find(|b| b.profile_id == tab.profile_id && b.canonical_url == canon)
        {
            let _ = store.soft_delete_bookmark(found.id, now_ms);
            return false;
        }
        let id = self.ulids.generate(now_ms);
        let rec = BookmarkRecord {
            id,
            profile_id: tab.profile_id,
            url: tab.current_url.clone(),
            canonical_url: canon,
            title: tab_display_label(&tab.title, &tab.current_url),
            path_tags: String::new(),
            sort_key: format!("{now_ms:016}"),
            created_at_ms: now_ms as i64,
            hlc_ts: store.next_hlc(now_ms),
            deleted_at: None,
        };
        store.upsert_bookmark(&rec).is_ok()
    }

    #[must_use]
    pub fn is_active_bookmarked(&self) -> bool {
        self.active_bookmark_record().is_some()
    }

    /// Return the saved [`BookmarkRecord`] for the active tab, if bookmarked.
    #[must_use]
    pub fn active_bookmark_record(&self) -> Option<BookmarkRecord> {
        let tab = self.active_tab()?;
        let canon = canonical_url(&tab.current_url);
        let store = self.store.as_ref()?;
        store
            .list_bookmarks()
            .ok()?
            .into_iter()
            .find(|b| b.profile_id == tab.profile_id && b.canonical_url == canon)
    }

    /// Sorted list of all bookmark folders (union of persisted empty folders and bookmark `path_tags`).
    #[must_use]
    pub fn bookmark_folders(&self) -> Vec<String> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        let mut folders = std::collections::BTreeSet::new();
        if let Ok(explicit) = store.list_bookmark_folders() {
            for path in explicit {
                let norm = omasium_library::normalize_path_tag_str(&path);
                if !norm.is_empty() {
                    folders.insert(norm);
                }
            }
        }
        for bm in self.saved_bookmarks() {
            let (path_tag, _) = omasium_library::decode_path_tags(&bm.path_tags);
            if !path_tag.is_empty() {
                folders.insert(path_tag);
            }
        }
        folders.into_iter().collect()
    }

    /// Create and persist a bookmark folder (supports slash-nested paths like `"dev/rust"`).
    pub fn create_bookmark_folder(&mut self, raw_path: &str) -> Result<String, String> {
        let norm = omasium_library::normalize_path_tag_str(raw_path);
        if norm.is_empty() {
            return Err("Folder name cannot be empty".into());
        }
        let now_ms = self.state.now_wall_ms() as i64;
        let Some(store) = &mut self.store else {
            return Err("Bookmark store unavailable".into());
        };
        store
            .create_bookmark_folder(&norm, now_ms)
            .map_err(|e| e.to_string())?;
        Ok(norm)
    }

    /// Delete a bookmark folder and safely move any bookmarks inside it back to Unfiled (root).
    pub fn delete_bookmark_folder(&mut self, folder_path: &str) -> Result<usize, String> {
        let profile = self.active_profile_id();
        let norm = omasium_library::normalize_path_tag_str(folder_path);
        if norm.is_empty() {
            return Ok(0);
        }
        let now_ms = self.state.now_wall_ms();
        let Some(store) = &mut self.store else {
            return Err("Bookmark store unavailable".into());
        };
        let _ = store.delete_bookmark_folder(&norm);
        let mut moved = 0usize;
        if let Ok(bms) = store.list_bookmarks() {
            for mut bm in bms.into_iter().filter(|bm| bm.profile_id == profile) {
                let (path_tag, extra_tags) = omasium_library::decode_path_tags(&bm.path_tags);
                let matches = path_tag == norm
                    || path_tag
                        .strip_prefix(&norm)
                        .is_some_and(|rest| rest.starts_with('/'));
                if matches {
                    bm.path_tags = omasium_library::encode_path_tags("", &extra_tags);
                    bm.hlc_ts = store.next_hlc(now_ms);
                    if store.upsert_bookmark(&bm).is_ok() {
                        moved += 1;
                    }
                }
            }
        }
        Ok(moved)
    }

    /// Move an existing saved bookmark into `folder` (`None` = Unfiled/root), preserving extra tags.
    pub fn move_bookmark_to_folder(
        &mut self,
        bookmark_id: Ulid,
        folder: Option<&str>,
    ) -> Result<(), String> {
        let profile = self.active_profile_id();
        let norm_folder = folder
            .map(omasium_library::normalize_path_tag_str)
            .filter(|s| !s.is_empty());
        let now_ms = self.state.now_wall_ms();
        let Some(store) = &mut self.store else {
            return Err("Bookmark store unavailable".into());
        };
        if let Some(ref f) = norm_folder {
            let _ = store.create_bookmark_folder(f, now_ms as i64);
        }
        let Some(mut bm) = store
            .list_bookmarks()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|b| b.id == bookmark_id && b.profile_id == profile)
        else {
            return Err("Bookmark not found".into());
        };
        let (_, extra_tags) = omasium_library::decode_path_tags(&bm.path_tags);
        bm.path_tags =
            omasium_library::encode_path_tags(norm_folder.as_deref().unwrap_or(""), &extra_tags);
        bm.hlc_ts = store.next_hlc(now_ms);
        store.upsert_bookmark(&bm).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Save (or move if already saved) the active page into `folder` (`None` = Unfiled).
    pub fn save_active_bookmark_in_folder(&mut self, folder: Option<&str>) -> bool {
        let Some(tab) = self.active_tab().cloned() else {
            return false;
        };
        if tab.is_private {
            return false;
        }
        let canon = canonical_url(&tab.current_url);
        if canon.is_empty() {
            return false;
        }
        let norm_folder = folder
            .map(omasium_library::normalize_path_tag_str)
            .filter(|s| !s.is_empty());
        let now_ms = self.state.now_wall_ms();
        self.ensure_profile_persisted(tab.profile_id);
        let Some(store) = &mut self.store else {
            return false;
        };
        if let Some(ref f) = norm_folder {
            let _ = store.create_bookmark_folder(f, now_ms as i64);
        }
        if let Ok(existing) = store.list_bookmarks()
            && let Some(mut found) = existing
                .into_iter()
                .find(|b| b.profile_id == tab.profile_id && b.canonical_url == canon)
        {
            let (_, extra_tags) = omasium_library::decode_path_tags(&found.path_tags);
            found.path_tags = omasium_library::encode_path_tags(
                norm_folder.as_deref().unwrap_or(""),
                &extra_tags,
            );
            found.hlc_ts = store.next_hlc(now_ms);
            return store.upsert_bookmark(&found).is_ok();
        }
        let id = self.ulids.generate(now_ms);
        let rec = BookmarkRecord {
            id,
            profile_id: tab.profile_id,
            url: tab.current_url.clone(),
            canonical_url: canon,
            title: tab_display_label(&tab.title, &tab.current_url),
            path_tags: norm_folder.unwrap_or_default(),
            sort_key: format!("{now_ms:016}"),
            created_at_ms: now_ms as i64,
            hlc_ts: store.next_hlc(now_ms),
            deleted_at: None,
        };
        store.upsert_bookmark(&rec).is_ok()
    }

    /// True if the active page (or its bound pin) has a saved owner-only note in
    /// `omasium-store`, driving the quiet reserved `•` dot on top-right `◨`.
    #[must_use]
    pub fn active_has_note(&self) -> bool {
        let Some(tab) = self.active_tab() else {
            return false;
        };
        let canon = canonical_url(&tab.current_url);
        let pin_id = tab.pin_id.or(tab.global_pin_id);
        let Some(store) = &self.store else {
            return false;
        };
        store
            .list_notes_meta()
            .map(|notes| {
                notes.iter().any(|n| {
                    (pin_id.is_some() && n.pin_id == pin_id)
                        || n.canonical_url.as_deref() == Some(canon.as_str())
                })
            })
            .unwrap_or(false)
    }

    #[must_use]
    pub fn recent_visits(&self, limit: usize) -> Vec<(String, String, String)> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        if self.is_private_workspace_active() {
            return Vec::new();
        }
        let profile = self.active_profile_id().as_ulid().to_string();
        let mut stmt = match store.connection().prepare(
            "SELECT url, title, host FROM visited_history
             WHERE deleted_at IS NULL AND profile_id = ?2
             ORDER BY visited_at_ms DESC, id DESC
             LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map((limit as i64, profile), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for row in rows.flatten() {
            if seen.insert(row.0.clone()) {
                out.push(row);
            }
        }
        out
    }

    #[must_use]
    pub fn saved_bookmarks(&self) -> Vec<BookmarkRecord> {
        self.store
            .as_ref()
            .and_then(|s| s.list_bookmarks().ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.profile_id == self.active_profile_id())
            .collect()
    }

    #[must_use]
    pub fn reading_items(&self) -> Vec<ReadingItemRecord> {
        self.store
            .as_ref()
            .and_then(|s| s.list_reading_items().ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn notes_meta(&self) -> Vec<NoteMetaRecord> {
        self.store
            .as_ref()
            .and_then(|s| s.list_notes_meta().ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn downloads(&self) -> Vec<DownloadRecord> {
        self.store
            .as_ref()
            .and_then(|s| s.list_downloads().ok())
            .unwrap_or_default()
    }

    // -------------------------------------------------------------------------
    // Phase 5.3 `omasium-library` Bookmarks & Reading List (`BWB-1523`, `BWB-1524`)
    // -------------------------------------------------------------------------

    pub fn set_reading_list_config(&mut self, cfg: &ReadingListConfig) {
        self.reading_list = ReadingListManager::from_config(cfg);
    }

    #[allow(dead_code)]
    pub fn set_reading_list_manager(&mut self, manager: ReadingListManager) {
        self.reading_list = manager;
    }

    #[must_use]
    pub fn reading_list_manager(&self) -> &ReadingListManager {
        &self.reading_list
    }

    /// Save an extracted article into the local plain-text Reading List (`.md` file
    /// with YAML frontmatter in `reading_list.dir` + SQLite `reading_list`/`reading_fts`).
    pub fn save_to_reading_list(
        &mut self,
        extracted: &ExtractResult,
        req: SaveReadingRequest,
    ) -> Result<ReadingListEntry, LibraryError> {
        let store = self.store.as_mut().ok_or_else(|| LibraryError::Io {
            path: self.reading_list.dir().to_path_buf(),
            source: std::io::Error::other("persistent store unavailable"),
        })?;
        self.reading_list.save_extracted(store, extracted, req)
    }

    #[must_use]
    pub fn list_reading_list_entries(&self, filter: &ReadingListFilter) -> Vec<ReadingListEntry> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        self.reading_list
            .list_items(store, filter)
            .unwrap_or_default()
    }

    pub fn read_reading_document(&self, id: Ulid) -> Result<ReadingDocument, LibraryError> {
        let store = self
            .store
            .as_ref()
            .ok_or(LibraryError::ReadingItemNotFound { id })?;
        self.reading_list.read_document(store, id)
    }

    pub fn set_reading_item_status(
        &mut self,
        id: Ulid,
        status: ReadingStatus,
    ) -> Result<ReadingListEntry, LibraryError> {
        let now_ms = self.state.now_wall_ms();
        let store = self
            .store
            .as_mut()
            .ok_or(LibraryError::ReadingItemNotFound { id })?;
        self.reading_list.set_status(store, id, status, now_ms)
    }

    pub fn delete_reading_item(&mut self, id: Ulid) -> Result<bool, LibraryError> {
        let now_ms = self.state.now_wall_ms();
        let store = self
            .store
            .as_mut()
            .ok_or(LibraryError::ReadingItemNotFound { id })?;
        self.reading_list.delete_item(store, id, now_ms)
    }

    /// 1:1 Netscape Bookmark HTML import into `omasium-store` via `BookmarkLibrary`.
    pub fn import_bookmarks_html(
        &mut self,
        html: &str,
    ) -> Result<NetscapeImportOutcome, LibraryError> {
        let profile_id = self
            .active_tab()
            .map(|t| t.profile_id)
            .unwrap_or_else(|| self.state.default_profile_id());
        let now_ms = self.state.now_wall_ms();
        self.ensure_profile_persisted(profile_id);
        let store = self.store.as_mut().ok_or_else(|| LibraryError::Io {
            path: PathBuf::from("omasium.sqlite"),
            source: std::io::Error::other("persistent store unavailable"),
        })?;
        let opts = NetscapeParseOptions::new(profile_id, now_ms);
        self.bookmark_library
            .import_netscape_html(store, html, &opts)
    }

    pub fn import_prepared_bookmarks(
        &mut self,
        parsed: omasium_library::ParsedNetscapeBookmarks,
    ) -> Result<NetscapeImportOutcome, LibraryError> {
        let profile = self.active_profile_id();
        self.ensure_profile_persisted(profile);
        let opts = NetscapeParseOptions::new(profile, self.state.now_wall_ms());
        let store = self.store.as_mut().ok_or_else(|| LibraryError::Io {
            path: PathBuf::from("omasium.sqlite"),
            source: std::io::Error::other("persistent store unavailable"),
        })?;
        BookmarkLibrary::merge_prepared(store, parsed, &opts)
    }

    pub fn import_bookmarks_html_from_path(
        &mut self,
        path: &Path,
    ) -> Result<NetscapeImportOutcome, LibraryError> {
        let html = fs::read_to_string(path).map_err(|source| LibraryError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.import_bookmarks_html(&html)
    }

    /// 1:1 Netscape Bookmark HTML export combining Saved Bookmarks and current window Pins/Folders.
    pub fn export_bookmarks_html(&self) -> Result<String, LibraryError> {
        let store = self.store.as_ref().ok_or_else(|| LibraryError::Io {
            path: PathBuf::from("omasium.sqlite"),
            source: std::io::Error::other("persistent store unavailable"),
        })?;
        let scope = self
            .state
            .window(self.window_id)
            .and_then(|w| w.workspace_id)
            .map(OrgScope::Workspace)
            .unwrap_or(OrgScope::Window(self.window_id));
        let (pinned_folders, top_level_pins) =
            collect_pinned_folders_from_state(&self.state, scope);
        let opts = NetscapeExportOptions {
            exported_at_secs: (self.state.now_wall_ms() / 1000) as i64,
            ..NetscapeExportOptions::default()
        };
        self.bookmark_library.export_netscape_html(
            store,
            &BookmarkFilter {
                profile_id: Some(self.active_profile_id()),
                ..Default::default()
            },
            &pinned_folders,
            &top_level_pins,
            &opts,
        )
    }

    pub fn export_bookmarks_html_to_path(&self, path: &Path) -> Result<usize, LibraryError> {
        let html = self.export_bookmarks_html()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|source| LibraryError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        fs::write(path, html.as_bytes()).map_err(|source| LibraryError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(html.len())
    }

    // -------------------------------------------------------------------------
    // Phase 5.2B / 5.3 Shield, Downloads & Media Controls (`BWB-1662`/`1663`/`1502`)
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn view_shield_status(&self, view_id: ViewId) -> Option<&ViewShieldSnapshot> {
        self.shield_views.get(&view_id)
    }

    #[must_use]
    pub fn active_shield_snapshot(&self) -> Option<&ViewShieldSnapshot> {
        let vid = self.active_view_id()?;
        self.shield_views.get(&vid)
    }

    /// True ONLY when the active tab has Shield lowered (`ShieldMode::Off`),
    /// driving the subtle top-bar origin indicator (`docs/shield.md` §3).
    #[must_use]
    pub fn active_show_lowered_shield(&self) -> bool {
        if let Some(snap) = self.active_shield_snapshot() {
            return snap.show_lowered_indicator;
        }
        let Some(tab) = self.active_tab() else {
            return false;
        };
        let host = host_from_url(&tab.current_url);
        if host.is_empty() {
            return false;
        }
        self.persisted_shield_override(&host)
            .is_some_and(|ov| ov.mode == StoreShieldMode::Off)
    }

    #[must_use]
    pub fn view_audio_state(&self, view_id: ViewId) -> ViewAudioState {
        self.view_audio.get(&view_id).copied().unwrap_or_default()
    }

    #[must_use]
    pub fn audible_views(&self) -> Vec<(ViewId, ViewAudioState)> {
        self.view_audio
            .iter()
            .filter(|(_, st)| st.audible)
            .map(|(&vid, &st)| (vid, st))
            .collect()
    }

    #[must_use]
    pub fn live_downloads(&self) -> Vec<&LiveDownloadItem> {
        self.live_downloads.values().collect()
    }

    #[must_use]
    pub fn live_download(&self, download_id: u32) -> Option<&LiveDownloadItem> {
        self.live_downloads.get(&download_id)
    }

    #[must_use]
    pub fn active_download_count(&self) -> usize {
        self.live_downloads
            .values()
            .filter(|d| matches!(d.state, DownloadState::InProgress | DownloadState::Paused))
            .count()
    }

    pub fn remove_live_download(&mut self, download_id: u32) -> Option<LiveDownloadItem> {
        self.live_downloads.remove(&download_id)
    }

    pub fn remove_download_record(&mut self, store_id: Ulid) -> bool {
        let now_ms = self.state.now_wall_ms();
        self.live_downloads
            .retain(|_, item| item.store_id != Some(store_id));
        self.store
            .as_mut()
            .and_then(|s| s.soft_delete_download(store_id, now_ms).ok())
            .unwrap_or(false)
    }

    pub fn dismiss_download_pill(&mut self) {
        self.download_pill_dismissed = true;
    }

    #[must_use]
    pub const fn last_download_completed_at(&self) -> Option<Instant> {
        self.last_download_completed_at
    }

    #[must_use]
    pub const fn download_pill_dismissed(&self) -> bool {
        self.download_pill_dismissed
    }

    #[must_use]
    pub fn persisted_shield_override(&self, host: &str) -> Option<ShieldOverrideRecord> {
        let normalized = host.trim().to_ascii_lowercase();
        self.store
            .as_ref()
            .and_then(|s| s.get_shield_override(&normalized).ok().flatten())
    }

    /// Return all persisted per-host Shield overrides `(host, mode, allowed_hosts)`
    /// stored in SQLite for startup/navigation replay to `omasium-cef`.
    #[must_use]
    pub fn all_persisted_shield_overrides(&self) -> Vec<(String, WireShieldMode, Vec<String>)> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        let mut stmt = match store.connection().prepare(
            "SELECT host, mode, allowed_hosts_json FROM shield_overrides
             WHERE deleted_at IS NULL
             ORDER BY host ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for (host, mode_raw, allowed_json) in rows.flatten() {
            let Some(mode) = WireShieldMode::parse(&mode_raw) else {
                continue;
            };
            let allowed: Vec<String> = serde_json::from_str(&allowed_json).unwrap_or_default();
            out.push((host, mode, allowed));
        }
        out
    }

    /// Persist a per-host Shield posture override in SQLite (`shield_overrides`)
    /// and construct the [`HostCommand::SetHostShieldMode`] IPC frame for `omasium-cef`.
    pub fn set_host_shield_mode(&mut self, host: &str, mode: WireShieldMode) -> HostCommand {
        let normalized = host.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            let now_ms = self.state.now_wall_ms();
            if let Some(store) = &mut self.store {
                let existing = store.get_shield_override(&normalized).ok().flatten();
                let (id, allowed_hosts) = match existing {
                    Some(prev) => (prev.id, prev.allowed_hosts),
                    None => (self.ulids.generate(now_ms), Vec::new()),
                };
                let rec = ShieldOverrideRecord {
                    id,
                    host: normalized.clone(),
                    mode: wire_to_store_shield_mode(mode),
                    allowed_hosts,
                    hlc_ts: store.next_hlc(now_ms),
                    deleted_at: None,
                };
                let _ = store.upsert_shield_override(&rec);
            }
            // Mirror immediately on any view currently showing this host so UI updates with 0 ms lag.
            let matching_views: Vec<ViewId> = self
                .state
                .window(self.window_id)
                .map(|w| {
                    w.tabs
                        .iter()
                        .filter_map(|&tid| {
                            let tab = self.state.tab(tid)?;
                            let vid = tab.view_id?;
                            let tab_host = host_from_url(&tab.current_url);
                            (tab_host.eq_ignore_ascii_case(&normalized)
                                || self
                                    .shield_views
                                    .get(&vid)
                                    .is_some_and(|s| s.host.eq_ignore_ascii_case(&normalized)))
                            .then_some(vid)
                        })
                        .collect()
                })
                .unwrap_or_default();
            for vid in matching_views {
                let snap = self.shield_views.entry(vid).or_default();
                snap.host = normalized.clone();
                snap.mode = mode;
                snap.show_lowered_indicator = mode == WireShieldMode::Off;
            }
        }
        HostCommand::SetHostShieldMode {
            host: normalized,
            mode,
        }
    }

    /// Persist a per-site allowlist entry in SQLite (`shield_overrides.allowed_hosts_json`)
    /// and construct the [`HostCommand::AllowShieldHost`] IPC frame for `omasium-cef`.
    pub fn allow_shield_host(&mut self, blocked_host: &str, on_site: &str) -> HostCommand {
        let blocked = blocked_host.trim().to_ascii_lowercase();
        let site = on_site.trim().to_ascii_lowercase();
        if !blocked.is_empty() && !site.is_empty() {
            let now_ms = self.state.now_wall_ms();
            if let Some(store) = &mut self.store {
                let existing = store.get_shield_override(&site).ok().flatten();
                let (id, mode, mut allowed_hosts) = match existing {
                    Some(prev) => (prev.id, prev.mode, prev.allowed_hosts),
                    None => (
                        self.ulids.generate(now_ms),
                        StoreShieldMode::Standard,
                        Vec::new(),
                    ),
                };
                if !allowed_hosts.iter().any(|h| h == &blocked) {
                    allowed_hosts.push(blocked.clone());
                }
                let rec = ShieldOverrideRecord {
                    id,
                    host: site.clone(),
                    mode,
                    allowed_hosts,
                    hlc_ts: store.next_hlc(now_ms),
                    deleted_at: None,
                };
                let _ = store.upsert_shield_override(&rec);
            }
        }
        HostCommand::AllowShieldHost {
            host: blocked,
            on_site: site,
        }
    }

    /// Build a [`HostCommand::ZapSelector`] command for the active web tab.
    #[must_use]
    pub fn zap_selector_active(&self, selector: &str) -> Option<HostCommand> {
        let tab = self.active_tab()?;
        let view_id = tab.view_id?;
        let host = host_from_url(&tab.current_url);
        if host.is_empty() || selector.trim().is_empty() {
            return None;
        }
        Some(HostCommand::ZapSelector {
            view_id: view_id.raw(),
            host,
            selector: selector.trim().to_owned(),
        })
    }

    /// Build a [`HostCommand::UndoZapSelector`] command for the active web tab.
    #[must_use]
    pub fn undo_zap_selector_active(&self) -> Option<HostCommand> {
        let view_id = self.active_view_id()?;
        Some(HostCommand::UndoZapSelector {
            view_id: view_id.raw(),
        })
    }

    /// Build a [`HostCommand::QueryShieldLog`] command for the active web tab.
    #[must_use]
    pub fn query_shield_log_active(&self) -> Option<HostCommand> {
        let view_id = self.active_view_id()?;
        Some(HostCommand::QueryShieldLog {
            view_id: view_id.raw(),
        })
    }

    /// Update tracked mute state for `view_id` and return [`HostCommand::SetTabMuted`].
    pub fn set_view_muted(&mut self, view_id: ViewId, muted: bool) -> HostCommand {
        self.view_audio.entry(view_id).or_default().muted = muted;
        HostCommand::SetTabMuted {
            view_id: view_id.raw(),
            muted,
        }
    }

    /// Toggle mute on the active tab (`Alt+Shift+M`) and return [`HostCommand::SetTabMuted`].
    pub fn toggle_active_tab_mute(&mut self) -> Option<HostCommand> {
        let view_id = self.active_view_id()?;
        let next = !self.view_audio_state(view_id).muted;
        Some(self.set_view_muted(view_id, next))
    }

    #[must_use]
    pub const fn pause_download(&self, download_id: u32) -> HostCommand {
        HostCommand::PauseDownload { download_id }
    }

    #[must_use]
    pub const fn resume_download(&self, download_id: u32) -> HostCommand {
        HostCommand::ResumeDownload { download_id }
    }

    #[must_use]
    pub const fn cancel_download(&self, download_id: u32) -> HostCommand {
        HostCommand::CancelDownload { download_id }
    }

    /// Ingest a live typed [`HelperExtensionEvent`] from `omasium-cef`, updating
    /// Shield view status, `BrowserState` RAM-protection locks (`MediaActivityChanged`
    /// and `DownloadStateChanged`), transient Download Pill linger timestamp, and
    /// SQLite download archive (strictly excluding Private-window downloads per
    /// `docs/downloads-media.md` §1.2).
    pub fn on_helper_extension_event(&mut self, event: HelperExtensionEvent) {
        self.on_helper_extension_event_at(event, Instant::now());
    }

    /// Deterministic timestamped variant of [`Self::on_helper_extension_event`]
    /// for unit testing the 15 s transient Download Pill linger window.
    pub fn on_helper_extension_event_at(&mut self, event: HelperExtensionEvent, now: Instant) {
        match event {
            HelperExtensionEvent::ShieldBlocked {
                view_id,
                entry,
                blocked_count,
            } => {
                let vid = ViewId::new(view_id);
                let snap = self.shield_views.entry(vid).or_default();
                snap.blocked_count = blocked_count;
                if snap.recent_blocks.len() >= MAX_VIEW_SHIELD_LOG {
                    snap.recent_blocks.remove(0);
                }
                snap.recent_blocks.push(entry);
            }
            HelperExtensionEvent::ShieldStatsUpdated {
                view_id,
                host,
                mode,
                blocked_count,
                show_lowered_indicator,
            } => {
                let vid = ViewId::new(view_id);
                let snap = self.shield_views.entry(vid).or_default();
                if snap.host != host || blocked_count == 0 {
                    snap.recent_blocks.clear();
                }
                snap.host = host;
                snap.mode = mode;
                snap.blocked_count = blocked_count;
                snap.show_lowered_indicator = show_lowered_indicator;
            }
            HelperExtensionEvent::ShieldLogSnapshot {
                view_id,
                host,
                mode,
                blocked_count,
                show_lowered_indicator,
                entries,
            } => {
                let vid = ViewId::new(view_id);
                self.shield_views.insert(
                    vid,
                    ViewShieldSnapshot {
                        host,
                        mode,
                        blocked_count,
                        show_lowered_indicator,
                        recent_blocks: entries,
                    },
                );
            }
            HelperExtensionEvent::ShieldCustomRuleApplied { .. } => {}
            HelperExtensionEvent::DownloadStarted {
                download_id,
                view_id,
                url,
                original_url,
                suggested_name,
                full_path,
                mime_type,
                total_bytes,
                is_private,
            } => {
                let vid = ViewId::new(view_id);
                let tab_private = self.view_is_private(vid);
                let effective_private = is_private || tab_private;
                let now_ms = self.state.now_wall_ms();
                let store_id = (!effective_private).then(|| self.ulids.generate(now_ms));
                let item = LiveDownloadItem {
                    download_id,
                    view_id: vid,
                    store_id,
                    url,
                    original_url,
                    filename: suggested_name,
                    full_path,
                    mime_type,
                    received_bytes: 0,
                    total_bytes,
                    percent_complete: 0,
                    current_speed: 0,
                    state: DownloadState::InProgress,
                    is_private: effective_private,
                    origin_xattr_written: false,
                    started_at_ms: now_ms as i64,
                };
                self.live_downloads.insert(download_id, item);
                self.download_pill_dismissed = false;
                self.persist_download_if_ordinary(download_id, None);
                self.engine.push_event(EngineEvent::DownloadStateChanged {
                    view_id: vid,
                    download_id: u64::from(download_id),
                    active: true,
                });
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            HelperExtensionEvent::DownloadProgress {
                download_id,
                view_id,
                full_path,
                received_bytes,
                total_bytes,
                percent_complete,
                current_speed,
                is_paused,
                is_private,
            } => {
                let vid = ViewId::new(view_id);
                if let Some(item) = self.live_downloads.get_mut(&download_id) {
                    if !full_path.is_empty() {
                        item.full_path = full_path;
                    }
                    item.received_bytes = received_bytes;
                    item.total_bytes = total_bytes;
                    item.percent_complete = percent_complete;
                    item.current_speed = current_speed;
                    item.is_private |= is_private;
                    item.state = if is_paused {
                        DownloadState::Paused
                    } else {
                        DownloadState::InProgress
                    };
                }
                self.download_pill_dismissed = false;
                self.persist_download_if_ordinary(download_id, None);
                self.engine.push_event(EngineEvent::DownloadStateChanged {
                    view_id: vid,
                    download_id: u64::from(download_id),
                    active: true,
                });
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            HelperExtensionEvent::DownloadCompleted {
                download_id,
                view_id,
                url,
                full_path,
                mime_type,
                received_bytes,
                total_bytes,
                is_private,
                origin_xattr_written,
            } => {
                let vid = ViewId::new(view_id);
                let now_ms = self.state.now_wall_ms();
                if let Some(item) = self.live_downloads.get_mut(&download_id) {
                    if !url.is_empty() {
                        item.url = url;
                    }
                    if !full_path.is_empty() {
                        item.full_path = full_path;
                    }
                    if !mime_type.is_empty() {
                        item.mime_type = mime_type;
                    }
                    item.received_bytes = received_bytes;
                    item.total_bytes = total_bytes;
                    item.percent_complete = 100;
                    item.current_speed = 0;
                    item.state = DownloadState::Completed;
                    item.is_private |= is_private;
                    item.origin_xattr_written = origin_xattr_written;
                }
                self.last_download_completed_at = Some(now);
                self.download_pill_dismissed = false;
                self.persist_download_if_ordinary(download_id, Some(now_ms as i64));
                self.engine.push_event(EngineEvent::DownloadStateChanged {
                    view_id: vid,
                    download_id: u64::from(download_id),
                    active: false,
                });
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            HelperExtensionEvent::DownloadCancelled {
                download_id,
                view_id,
                full_path,
                interrupted,
                is_private,
                ..
            } => {
                let vid = ViewId::new(view_id);
                let now_ms = self.state.now_wall_ms();
                if let Some(item) = self.live_downloads.get_mut(&download_id) {
                    if !full_path.is_empty() {
                        item.full_path = full_path;
                    }
                    item.current_speed = 0;
                    item.is_private |= is_private;
                    item.state = if interrupted {
                        DownloadState::Failed
                    } else {
                        DownloadState::Cancelled
                    };
                }
                self.persist_download_if_ordinary(download_id, Some(now_ms as i64));
                self.engine.push_event(EngineEvent::DownloadStateChanged {
                    view_id: vid,
                    download_id: u64::from(download_id),
                    active: false,
                });
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            HelperExtensionEvent::AudioStateChanged {
                view_id,
                audible,
                muted,
                has_video_access,
                has_audio_access,
            } => {
                let vid = ViewId::new(view_id);
                self.view_audio.insert(
                    vid,
                    ViewAudioState {
                        audible,
                        muted,
                        has_video_access,
                        has_audio_access,
                    },
                );
                self.engine.push_event(EngineEvent::MediaActivityChanged {
                    view_id: vid,
                    audible,
                    webrtc_active: has_video_access || has_audio_access,
                    pip_active: false,
                });
                let _ = self.state.process_engine_events(&mut self.engine);
            }
            HelperExtensionEvent::ChooseDownloadPath { .. }
            | HelperExtensionEvent::MediaError { .. }
            | HelperExtensionEvent::FaviconUpdated { .. }
            | HelperExtensionEvent::WebAuthnRequest { .. }
            | HelperExtensionEvent::WebAuthnAborted { .. }
            | HelperExtensionEvent::ContextMenuRequested(_)
            | HelperExtensionEvent::DomSnapshotReady { .. }
            | HelperExtensionEvent::ReaderImageReady { .. }
            | HelperExtensionEvent::BrowserChildCreated { .. }
            | HelperExtensionEvent::DevToolsStateChanged { .. }
            | HelperExtensionEvent::FindResultUpdated { .. }
            | HelperExtensionEvent::PdfPrintFinished { .. }
            | HelperExtensionEvent::PermissionRequested { .. }
            | HelperExtensionEvent::PermissionPromptDismissed { .. }
            | HelperExtensionEvent::CdpResponse { .. }
            | HelperExtensionEvent::WebLifecycleStateApplied { .. }
            | HelperExtensionEvent::BeforeUnloadRequested { .. }
            | HelperExtensionEvent::BeforeUnloadCancelled { .. }
            | HelperExtensionEvent::ExternalProtocolRequested { .. } => {}
        }
    }

    fn persist_download_if_ordinary(&mut self, download_id: u32, completed_at_ms: Option<i64>) {
        let Some(item) = self.live_downloads.get(&download_id).cloned() else {
            return;
        };
        if item.is_private {
            return;
        }
        let Some(store_id) = item.store_id else {
            return;
        };
        let profile_id = self
            .state
            .tab_by_view(item.view_id)
            .map(|t| t.profile_id)
            .unwrap_or_else(|| self.state.default_profile_id());
        self.ensure_profile_persisted(profile_id);
        let now_ms = self.state.now_wall_ms();
        let Some(store) = &mut self.store else {
            return;
        };
        let rec = DownloadRecord {
            id: store_id,
            profile_id,
            url: item.url,
            target_path: item.full_path,
            filename: item.filename,
            mime_type: (!item.mime_type.is_empty()).then_some(item.mime_type),
            total_bytes: (item.total_bytes >= 0).then_some(item.total_bytes),
            received_bytes: item.received_bytes.max(0),
            state: item.state,
            started_at_ms: item.started_at_ms,
            completed_at_ms,
            hlc_ts: store.next_hlc(now_ms),
            deleted_at: None,
        };
        let _ = store.upsert_download(&rec);
    }
}

pub const fn wire_to_store_shield_mode(mode: WireShieldMode) -> StoreShieldMode {
    match mode {
        WireShieldMode::Off => StoreShieldMode::Off,
        WireShieldMode::Standard => StoreShieldMode::Standard,
        WireShieldMode::Strict => StoreShieldMode::Strict,
    }
}

pub const fn store_to_wire_shield_mode(mode: StoreShieldMode) -> WireShieldMode {
    match mode {
        StoreShieldMode::Off => WireShieldMode::Off,
        StoreShieldMode::Standard => WireShieldMode::Standard,
        StoreShieldMode::Strict => WireShieldMode::Strict,
    }
}

/// Extract canonical `scheme://host[:port]` origin from an HTTP(S) URL.
#[must_use]
pub fn origin_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else {
        let r = trimmed.strip_prefix("http://")?;
        ("http", r)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..end].trim();
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

fn current_wall_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn init_ram_engine(store: Option<&Store>) -> (RamEngine<LinuxMemorySource>, MemoryConfig, u64) {
    let source = LinuxMemorySource::new();
    let sample = source.sample(Duration::ZERO);
    let total_mib =
        (bytes_to_mib(sample.effective_headroom().mem_total_bytes).round() as u64).max(4096);
    let saved_preset = store
        .and_then(|s| s.get_preference("memory_preset").ok().flatten())
        .and_then(|slug| match slug.as_str() {
            "light" => Some(MemoryPreset::Light),
            "balanced" => Some(MemoryPreset::Balanced),
            "performance" => Some(MemoryPreset::Performance),
            "custom" => Some(MemoryPreset::Custom),
            _ => None,
        })
        .unwrap_or_else(|| MemoryPreset::recommended_for_ram_mib(total_mib));
    let memory_config = MemoryConfig::default();
    let policy = RamPolicy::from_config(
        &memory_config,
        saved_preset,
        total_mib,
        &RamPolicyOverrides::default(),
    );
    (RamEngine::new(source, policy), memory_config, total_mib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multitab_create_switch_e4_hide_opener_return_and_reopen_work_end_to_end() {
        let store = Store::open_in_memory("test-node").unwrap();
        let (mut ctrl, init_effects) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        assert_eq!(ctrl.tab_count(), 1);
        let tab1 = ctrl.active_tab_id().unwrap();
        let view1 = ctrl.active_view_id().unwrap();
        assert!(init_effects.iter().any(|e| matches!(
            e,
            EngineEffect::CreateCefView { view_id, route: Route::Journal, initially_hidden: false }
            if *view_id == view1
        )));

        // Open tab 2 from tab 1 (`opener_tab_id = Some(tab1)`).
        let (tab2, fx2) = ctrl
            .open_new_tab(Page::Web(Route::Draft), Some(tab1), true)
            .unwrap();
        let view2 = ctrl.active_view_id().unwrap();
        assert_eq!(ctrl.tab_count(), 2);
        assert_eq!(ctrl.active_tab_id(), Some(tab2));
        // E4 invariant: switching away from tab 1 immediately hides view 1!
        assert!(fx2.contains(&EngineEffect::SetHidden {
            view_id: view1,
            hidden: true
        }));
        assert!(fx2.iter().any(|e| matches!(
            e,
            EngineEffect::CreateCefView { view_id, route: Route::Draft, .. }
            if *view_id == view2
        )));

        // Open tab 3 (unconnected opener) and test Ctrl+1 / Ctrl+PageUp / Ctrl+PageDown.
        let (tab3, fx3) = ctrl
            .open_new_tab(Page::Web(Route::Geometry), None, true)
            .unwrap();
        assert_eq!(ctrl.tab_count(), 3);
        assert!(fx3.contains(&EngineEffect::SetHidden {
            view_id: view2,
            hidden: true
        }));

        // Ctrl+1 activates tab 1 and hides tab 3.
        let view3 = ctrl.tab(tab3).unwrap().view_id.unwrap();
        let fx_slot1 = ctrl.activate_rail_slot(1).unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(tab1));
        assert!(fx_slot1.contains(&EngineEffect::SetHidden {
            view_id: view3,
            hidden: true
        }));
        assert!(fx_slot1.contains(&EngineEffect::SetHidden {
            view_id: view1,
            hidden: false
        }));

        // Ctrl+PageDown moves to tab 2; closing tab 2 returns focus to opener tab 1!
        let _ = ctrl.step_rail_tab(true).unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(tab2));
        let (next, fx_close) = ctrl.close_tab(tab2).unwrap();
        assert_eq!(next, Some(tab1));
        assert_eq!(ctrl.active_tab_id(), Some(tab1));
        assert!(fx_close.contains(&EngineEffect::CloseCefView {
            view_id: view2,
            forced: true
        }));
        assert_eq!(ctrl.closed_tabs().len(), 1);

        // Ctrl+Shift+T reopens tab 2 at its former index (1) and activates it!
        let (reopened_id, _fx_reopen) = ctrl.reopen_closed_tab().unwrap().unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(reopened_id));
        assert_eq!(ctrl.tab_count(), 3);
        assert_eq!(
            ctrl.state().window(ctrl.window_id()).unwrap().tabs[1],
            reopened_id
        );
        assert_eq!(
            ctrl.tab(reopened_id).unwrap().current_url,
            "omasium://draft/"
        );
    }

    #[test]
    fn popup_keeps_opener_profile_without_replaying_or_persisting_the_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium.sqlite");
        let store = Store::open(&db, "local").unwrap();
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Start, Some(store));
        let profile = ctrl.create_profile("Project").unwrap();
        let source = Route::Web("https://site.test/login".into());
        let (parent, _) = ctrl
            .open_new_tab_in_profile(Page::Web(source.clone()), None, Some(profile), true)
            .unwrap();
        let opener = ctrl.active_view_id().unwrap();
        ctrl.on_cef_committed(opener, 1, &source);
        let id = ViewId::new(POPUP_VIEW_BASE + 5);
        let (child, effects) = ctrl
            .adopt_browser_child(opener, id, "about:blank", false)
            .unwrap();
        assert_eq!(ctrl.active_view_id(), Some(id));
        assert_eq!(ctrl.active_profile_id(), profile);
        assert!(ctrl.active_page().is_web());
        assert_eq!(ctrl.active_tab().unwrap().opener_tab_id, Some(parent));
        assert!(!effects.iter().any(|e| matches!(
            e,
            EngineEffect::CreateCefView { .. } | EngineEffect::NavigateCefView { .. }
        )));
        ctrl.on_cef_committed(id, 1, &Route::Web("https://provider.test/transform".into()));
        ctrl.save_session_snapshot();
        let saved = ctrl.store().unwrap().load_session_snapshot().unwrap();
        assert_eq!(saved.tabs.len(), 2);
        assert_eq!(saved.windows[0].active_tab_id, Some(parent));
        assert_eq!(ctrl.active_view_id(), Some(id));
        assert_eq!(ctrl.recent_visits(10).len(), 1);
        assert_eq!(ctrl.close_tab(child).unwrap().0, Some(parent));
        assert!(!ctrl.has_closed_tabs_to_reopen());
    }

    #[test]
    fn private_children_reject_invalid_targets_and_retain_context_and_background_focus() {
        let (mut ctrl, _) = ShellController::new_private_with_initial_page(Page::Web(Route::Web(
            "https://site.test".into(),
        )));
        let opener = ctrl.active_view_id().unwrap();
        let child = ViewId::new(CHILD_VIEW_BASE + 3);
        for bad in [
            "file:///etc/hosts",
            "javascript:void(0)",
            "omasium://start",
            "view-source:https://example.com/",
        ] {
            assert!(
                ctrl.adopt_browser_child(opener, child, bad, false)
                    .is_none()
            );
        }
        let target = "https://provider.test/";
        assert!(
            ctrl.adopt_browser_child(child, child, target, false)
                .is_none()
        );
        ctrl.adopt_browser_child(opener, child, target, true)
            .unwrap();
        assert_eq!(ctrl.active_view_id(), Some(opener));
        assert!(ctrl.view_is_private(child));
        assert!(
            ctrl.adopt_browser_child(opener, child, target, false)
                .is_none()
        );
    }

    #[test]
    fn store_persists_session_visits_and_bookmarks_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium.sqlite");
        let store = Store::open(&db, "local").unwrap();

        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let v1 = ctrl.active_view_id().unwrap();
        ctrl.on_cef_committed(v1, 1, &Route::Journal);
        ctrl.on_cef_title(v1, 1, "Following the Scheldt");

        // Bookmark active tab (`Ctrl+D`) and verify persistence.
        assert!(!ctrl.is_active_bookmarked());
        assert!(ctrl.toggle_bookmark_active());
        assert!(ctrl.is_active_bookmarked());
        assert_eq!(ctrl.saved_bookmarks().len(), 1);
        assert!(!ctrl.recent_visits(10).is_empty());

        // Open a second tab and persist snapshot.
        let _ = ctrl
            .open_new_tab(Page::Web(Route::Draft), None, true)
            .unwrap();
        ctrl.save_session_snapshot();
        drop(ctrl);

        // Reopen store and restore session: both tabs restored with active tab live!
        let store2 = Store::open(&db, "local").unwrap();
        let (restored, _) =
            ShellController::new_restoring_or_default(Page::Start, Some(store2), true);
        assert_eq!(restored.tab_count(), 2);
        assert_eq!(restored.active_page(), Page::Web(Route::Draft));
        assert_eq!(restored.saved_bookmarks().len(), 1);
    }

    #[test]
    fn pin_and_mru_cycle_follow_browser_state_single_source_of_truth() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Start, None);
        let t1 = ctrl.active_tab_id().unwrap();
        let (t2, _) = ctrl.open_new_tab(Page::About, Some(t1), true).unwrap();

        // Pin active tab -> appears as RailEntry::Pin in visible_rail_entries.
        assert!(ctrl.toggle_pin_active().unwrap());
        assert!(
            ctrl.rail_entries()
                .iter()
                .any(|e| matches!(e, RailEntry::Pin(_)))
        );

        // Frozen Ctrl+Tab MRU cycle previews t1 without changing active tab until commit.
        let preview = ctrl.begin_or_step_mru(true);
        assert_eq!(preview, Some(t1));
        assert_eq!(ctrl.active_tab_id(), Some(t2));
        let _ = ctrl.commit_mru().unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(t1));
    }

    #[test]
    fn native_to_cef_transition_and_host_disconnect_recovery_succeed() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Start, None);
        let tab_id = ctrl.active_tab_id().unwrap();
        let view1 = ctrl.active_view_id().unwrap();
        assert_eq!(ctrl.tab(tab_id).unwrap().current_url, "omasium://start");

        // Navigate native Start tab -> CEF Route::Journal; CEF starts at document 1.
        let fx = ctrl.navigate_active(Page::Web(Route::Journal)).unwrap();
        assert!(fx.iter().any(|e| matches!(
            e,
            EngineEffect::CreateCefView { view_id, route: Route::Journal, initially_hidden: false }
            if *view_id == view1
        )));
        ctrl.on_cef_committed(view1, 1, &Route::Journal);
        ctrl.on_cef_title(view1, 1, "Following the Scheldt");
        assert_eq!(ctrl.tab(tab_id).unwrap().current_url, "omasium://journal/");
        assert_eq!(ctrl.tab(tab_id).unwrap().title, "Following the Scheldt");

        // Helper crash disconnects all views; reload wakes tab cleanly with a new view!
        ctrl.on_cef_host_disconnected(vec![view1]);
        assert!(ctrl.tab(tab_id).unwrap().crashed);
        assert!(ctrl.active_view_id().is_none());

        let recover_fx = ctrl.reload_active().unwrap();
        let new_view = ctrl.active_view_id().unwrap();
        assert_ne!(new_view, view1);
        assert!(recover_fx.iter().any(|e| matches!(
            e,
            EngineEffect::CreateCefView { view_id, route: Route::Journal, initially_hidden: false }
            if *view_id == new_view
        )));
    }

    #[test]
    fn shield_downloads_private_exclusion_and_audio_state_wire_into_core_and_store() {
        let store = Store::open_in_memory("phase52b-test").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let tab_id = ctrl.active_tab_id().unwrap();
        let view_id = ctrl.active_view_id().unwrap();

        // Persist per-host Shield override and allowlist in SQLite.
        let mode_cmd = ctrl.set_host_shield_mode("bank.example.com", WireShieldMode::Off);
        assert!(matches!(
            mode_cmd,
            HostCommand::SetHostShieldMode {
                ref host,
                mode: WireShieldMode::Off
            } if host == "bank.example.com"
        ));
        let allow_cmd = ctrl.allow_shield_host("cdn.example.com", "bank.example.com");
        assert!(matches!(
            allow_cmd,
            HostCommand::AllowShieldHost { ref host, ref on_site }
            if host == "cdn.example.com" && on_site == "bank.example.com"
        ));
        let persisted = ctrl.persisted_shield_override("bank.example.com").unwrap();
        assert_eq!(persisted.mode, StoreShieldMode::Off);
        assert_eq!(persisted.allowed_hosts, vec!["cdn.example.com"]);

        // Ordinary download persists to SQLite and holds active download lock until completion.
        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadStarted {
            download_id: 10,
            view_id: view_id.raw(),
            url: "https://example.com/archive.tar.gz".into(),
            original_url: "https://example.com/archive.tar.gz".into(),
            suggested_name: "archive.tar.gz".into(),
            full_path: "/tmp/archive.tar.gz".into(),
            mime_type: "application/gzip".into(),
            total_bytes: 1024,
            is_private: false,
        });
        assert!(
            ctrl.tab(tab_id)
                .unwrap()
                .lifecycle
                .active_downloads
                .contains(&10)
        );
        assert_eq!(ctrl.downloads().len(), 1);
        assert_eq!(ctrl.downloads()[0].state, DownloadState::InProgress);

        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadCompleted {
            download_id: 10,
            view_id: view_id.raw(),
            url: "https://example.com/archive.tar.gz".into(),
            full_path: "/tmp/archive.tar.gz".into(),
            mime_type: "application/gzip".into(),
            received_bytes: 1024,
            total_bytes: 1024,
            is_private: false,
            origin_xattr_written: true,
        });
        assert!(
            ctrl.tab(tab_id)
                .unwrap()
                .lifecycle
                .active_downloads
                .is_empty()
        );
        assert_eq!(ctrl.downloads().len(), 1);
        assert_eq!(ctrl.downloads()[0].state, DownloadState::Completed);

        // Private download MUST NEVER create a row in SQLite `downloads`.
        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadStarted {
            download_id: 11,
            view_id: view_id.raw(),
            url: "https://private.example/secret.pdf".into(),
            original_url: "https://private.example/secret.pdf".into(),
            suggested_name: "secret.pdf".into(),
            full_path: "/tmp/secret.pdf".into(),
            mime_type: "application/pdf".into(),
            total_bytes: 512,
            is_private: true,
        });
        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadCompleted {
            download_id: 11,
            view_id: view_id.raw(),
            url: "https://private.example/secret.pdf".into(),
            full_path: "/tmp/secret.pdf".into(),
            mime_type: "application/pdf".into(),
            received_bytes: 512,
            total_bytes: 512,
            is_private: true,
            origin_xattr_written: false,
        });
        assert_eq!(ctrl.downloads().len(), 1);

        // Audible state sets BrowserState protection lock & toggles mute cleanly.
        ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
            view_id: view_id.raw(),
            audible: true,
            muted: false,
            has_video_access: false,
            has_audio_access: false,
        });
        assert!(ctrl.tab(tab_id).unwrap().lifecycle.audible);
        assert_eq!(ctrl.audible_views().len(), 1);
        let mute_cmd = ctrl.toggle_active_tab_mute().unwrap();
        assert!(matches!(
            mute_cmd,
            HostCommand::SetTabMuted { view_id: v, muted: true } if v == view_id.raw()
        ));
    }

    #[test]
    fn helper_extension_events_drive_shield_about_snapshot_private_downloads_and_archive_merge() {
        use crate::shell::archive::{ArchiveScope, query_archive_entries};
        use crate::shell::host_protocol::ShieldBlockedEntry;
        use omasium_notes::NotesStore;

        let dir = tempfile::tempdir().unwrap();
        let notes = NotesStore::new(dir.path().join("notes"));
        let store = Store::open_in_memory("phase53-shield-dl").unwrap();
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://news.example.com/front".into())),
            Some(store),
        );
        let view_id = ctrl.active_view_id().unwrap();

        // 1. Live Shield stats + blocked entries update About snapshot & lowered indicator.
        ctrl.on_helper_extension_event(HelperExtensionEvent::ShieldStatsUpdated {
            view_id: view_id.raw(),
            host: "news.example.com".into(),
            mode: WireShieldMode::Standard,
            blocked_count: 2,
            show_lowered_indicator: false,
        });
        ctrl.on_helper_extension_event(HelperExtensionEvent::ShieldBlocked {
            view_id: view_id.raw(),
            entry: ShieldBlockedEntry {
                host: "tracker.adnet.test".into(),
                url: "https://tracker.adnet.test/pixel.js".into(),
                resource_type: "script".into(),
                matched_rule: Some("||tracker.adnet.test^".into()),
                layer: "network".into(),
                timestamp_ms: 1000,
                cname_target: None,
            },
            blocked_count: 3,
        });
        let snap = ctrl.active_shield_snapshot().unwrap();
        assert_eq!(snap.blocked_count, 3);
        assert!(!snap.show_lowered_indicator);
        assert!(!ctrl.active_show_lowered_shield());
        assert_eq!(snap.recent_blocks.len(), 1);
        assert_eq!(snap.recent_blocks[0].host, "tracker.adnet.test");

        // Lowering Shield to Off immediately activates lowered-shield indicator & persists to SQLite.
        let _ = ctrl.set_host_shield_mode("news.example.com", WireShieldMode::Off);
        assert!(ctrl.active_show_lowered_shield());
        let _ = ctrl.allow_shield_host("tracker.adnet.test", "news.example.com");
        let replayed = ctrl.all_persisted_shield_overrides();
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].0, "news.example.com");
        assert_eq!(replayed[0].1, WireShieldMode::Off);
        assert_eq!(replayed[0].2, vec!["tracker.adnet.test"]);

        // 2. Archive Downloads scope merges live in-progress downloads with persisted SQLite rows
        //    without duplicating entries that share `store_id`.
        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadStarted {
            download_id: 77,
            view_id: view_id.raw(),
            url: "https://cdn.example.com/kernel.tar.xz".into(),
            original_url: "https://cdn.example.com/kernel.tar.xz".into(),
            suggested_name: "kernel.tar.xz".into(),
            full_path: "/tmp/kernel.tar.xz".into(),
            mime_type: "application/x-xz".into(),
            total_bytes: 10_000,
            is_private: false,
        });
        ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadProgress {
            download_id: 77,
            view_id: view_id.raw(),
            full_path: "/tmp/kernel.tar.xz".into(),
            received_bytes: 5_000,
            total_bytes: 10_000,
            percent_complete: 50,
            current_speed: 2048,
            is_paused: false,
            is_private: false,
        });
        assert_eq!(ctrl.live_download(77).unwrap().percent_complete, 50);

        let live_vec: Vec<_> = ctrl.live_downloads().into_iter().cloned().collect();
        let merged = query_archive_entries(
            ArchiveScope::Downloads,
            "",
            ctrl.store(),
            &notes,
            &[],
            &[],
            &live_vec,
        );
        assert_eq!(
            merged.len(),
            1,
            "live + SQLite download must deduplicate cleanly"
        );
        assert_eq!(merged[0].live_download_id, Some(77));
        assert!(merged[0].meta.contains("50%"));

        // 3. Private window controller marks views as Private & excludes downloads from SQLite.
        let (mut priv_ctrl, _) = ShellController::new_private_with_initial_page(Page::Web(
            Route::Web("https://private.example.org/doc".into()),
        ));
        let pvid = priv_ctrl.active_view_id().unwrap();
        assert!(priv_ctrl.view_is_private(pvid));
        priv_ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadStarted {
            download_id: 99,
            view_id: pvid.raw(),
            url: "https://private.example.org/file.bin".into(),
            original_url: "https://private.example.org/file.bin".into(),
            suggested_name: "file.bin".into(),
            full_path: "/tmp/file.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_bytes: 4096,
            is_private: false, // Even if helper omits flag, controller enforces view privacy!
        });
        assert!(priv_ctrl.live_download(99).unwrap().is_private);
        assert!(priv_ctrl.downloads().is_empty());
    }

    #[test]
    fn library_reading_list_markdown_frontmatter_and_netscape_html_roundtrip() {
        use omasium_extract::{ExtractOptions, extract_html};

        let dir = tempfile::tempdir().unwrap();
        let rl_dir = dir.path().join("reading-list");
        let store = Store::open_in_memory("phase53-library").unwrap();
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://lwn.net/Articles/999001/".into())),
            Some(store),
        );
        ctrl.set_reading_list_manager(ReadingListManager::with_seed(
            &rl_dir,
            ReadingListConfig::default(),
            42,
        ));

        // 1. Save extracted article via ReadingListManager -> real `.md` + YAML frontmatter + SQLite.
        let html = "<!doctype html><html><head><title>Wayland Explicit Sync</title></head><body><article><h1>Wayland Explicit Sync</h1><p>Zero-copy DMA-BUF presentation uses explicit sync timeline fences to guarantee tear-free frames across compositors.</p></article></body></html>";
        let extracted = extract_html(
            html,
            &ExtractOptions {
                base_url: Some("https://lwn.net/Articles/999001/".into()),
                ..ExtractOptions::default()
            },
        )
        .unwrap();

        // Private write without consent MUST fail with zero files written.
        let denied = ctrl.save_to_reading_list(
            &extracted,
            SaveReadingRequest::private_window(
                "https://lwn.net/Articles/999001/",
                1_700_000_000_000,
                false,
            ),
        );
        assert!(matches!(
            denied,
            Err(LibraryError::PrivateWriteRequiresConsent)
        ));

        let mut req =
            SaveReadingRequest::new("https://lwn.net/Articles/999001/", 1_700_000_000_000);
        req.workspace_name = Some("Wayland".into());
        req.profile_name = Some("Main".into());
        let entry = ctrl.save_to_reading_list(&extracted, req).unwrap();
        assert!(entry.file_path.exists(), "must write real .md file on disk");
        let raw_md = fs::read_to_string(&entry.file_path).unwrap();
        assert!(
            raw_md.starts_with("---\n"),
            "must start with YAML frontmatter"
        );
        assert!(raw_md.contains("title:") && raw_md.contains("Wayland Explicit Sync"));
        assert!(raw_md.contains("workspace:") && raw_md.contains("Wayland"));
        assert!(raw_md.contains("explicit sync timeline fences"));

        // Read back + update status + delete removes BOTH file and SQLite row.
        let doc = ctrl.read_reading_document(entry.id).unwrap();
        assert_eq!(doc.frontmatter.title, "Wayland Explicit Sync");
        assert_eq!(doc.frontmatter.workspace.as_deref(), Some("Wayland"));
        assert_eq!(doc.frontmatter.profile.as_deref(), Some("Main"));
        let archived = ctrl
            .set_reading_item_status(entry.id, ReadingStatus::Archived)
            .unwrap();
        assert_eq!(archived.status, ReadingStatus::Archived);
        assert!(ctrl.delete_reading_item(entry.id).unwrap());
        assert!(!entry.file_path.exists());
        assert!(
            ctrl.list_reading_list_entries(&ReadingListFilter::default())
                .is_empty()
        );

        // 2. Netscape Bookmark HTML 1:1 import -> export -> re-import roundtrip!
        let sample_netscape = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3>dev</H3>
    <DL><p>
        <DT><H3>wayland</H3>
        <DL><p>
            <DT><A HREF="https://hyprland.org/" ADD_DATE="1700000000" TAGS="compositor,wm">Hyprland</A>
        </DL><p>
    </DL><p>
    <DT><A HREF="https://rust-lang.org/" ADD_DATE="1700000010">Rust Language</A>
</DL><p>
"#;
        let import1 = ctrl.import_bookmarks_html(sample_netscape).unwrap();
        assert_eq!(import1.inserted_count, 2);
        assert_eq!(ctrl.saved_bookmarks().len(), 2);

        let exported_path = dir.path().join("exported.html");
        let bytes = ctrl.export_bookmarks_html_to_path(&exported_path).unwrap();
        assert!(bytes > 0);
        let exported_html = fs::read_to_string(&exported_path).unwrap();
        assert!(exported_html.contains("https://hyprland.org/"));
        assert!(exported_html.contains("https://rust-lang.org/"));

        // Re-import exported HTML into a completely fresh controller and verify 1:1 parity!
        let store2 = Store::open_in_memory("phase53-library-roundtrip").unwrap();
        let (mut ctrl2, _) = ShellController::new_with_initial_page(Page::Start, Some(store2));
        let import2 = ctrl2
            .import_bookmarks_html_from_path(&exported_path)
            .unwrap();
        assert_eq!(import2.inserted_count, 2);
        let urls: Vec<String> = ctrl2.saved_bookmarks().into_iter().map(|b| b.url).collect();
        assert!(urls.contains(&"https://hyprland.org/".to_owned()));
        assert!(urls.contains(&"https://rust-lang.org/".to_owned()));
    }

    #[test]
    fn site_review_excludes_siblings_changed_permissions_and_later_visits() {
        use omasium_store::store::SiteCategory;
        let store = Store::open_in_memory("site-controls").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let view = ctrl.active_view_id().unwrap();
        let pid = ctrl.active_profile_id();
        let key = pid.as_ulid().to_string();
        let origin = "https://example.com";
        let commit = |c: &mut ShellController, doc, url: &str| {
            c.on_cef_committed(view, doc, &Route::Web(url.into()))
        };
        commit(&mut ctrl, 1, "https://example.com/forgetterm");
        commit(&mut ctrl, 2, "https://example.com.invalid/page");
        commit(&mut ctrl, 3, "https://example.com:8443/other");
        ctrl.store_mut()
            .unwrap()
            .set_site_permission(&key, origin, "camera", SitePermissionDecision::Allow, 1)
            .unwrap();
        let preview = ctrl
            .store()
            .unwrap()
            .preview_site_records(pid, origin)
            .unwrap();
        assert_eq!(preview.visit_count(), 1);
        commit(&mut ctrl, 4, "https://example.com/later");
        let store = ctrl.store_mut().unwrap();
        store
            .set_site_permission(&key, origin, "camera", SitePermissionDecision::Deny, 2)
            .unwrap();
        assert_eq!(
            store
                .clear_reviewed_site_records(&preview, SiteCategory::Permissions, 3)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .clear_reviewed_site_records(&preview, SiteCategory::History, 3)
                .unwrap(),
            1
        );
        assert!(
            store
                .search_visited("forgetterm", Some(pid), 2)
                .unwrap()
                .is_empty()
        );
        let next = store.preview_site_records(pid, origin).unwrap();
        assert_eq!(next.visit_count(), 1);
        assert_eq!(
            store
                .clear_reviewed_site_records(&next, SiteCategory::Permissions, 4)
                .unwrap(),
            1
        );
        assert_eq!(ctrl.recent_visits(6).len(), 3);
    }

    #[test]
    fn commit_address_and_title_updates_single_visit_row_in_place() {
        let store = Store::open_in_memory("dedup-visit").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let vid = ctrl.active_view_id().unwrap();
        let route = Route::Web("https://example.com/article".into());

        ctrl.on_cef_committed(vid, 1, &route);
        ctrl.on_cef_address(vid, 1, &route);
        ctrl.on_cef_title(vid, 1, "Example Article Title");

        let count: i64 = ctrl
            .store()
            .unwrap()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM visited_history WHERE deleted_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "commit + address + title must produce 1 row");

        let stored_title: String = ctrl
            .store()
            .unwrap()
            .connection()
            .query_row(
                "SELECT title FROM visited_history WHERE deleted_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_title, "Example Article Title");
        let visit = ctrl.last_recorded_visit[&vid].id;
        ctrl.store_mut()
            .unwrap()
            .soft_delete_visited(visit, 42)
            .unwrap();
        ctrl.on_cef_title(vid, 1, "Late title");
        assert!(ctrl.recent_visits(6).is_empty());
        assert!(
            ctrl.store()
                .unwrap()
                .search_visited("Late", None, 6)
                .unwrap()
                .is_empty()
        );
        ctrl.on_cef_committed(vid, 2, &route);
        assert_eq!(ctrl.recent_visits(6).len(), 1);
    }

    #[test]
    fn switching_workspaces_scopes_tabs_and_hides_previous_cef_view() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let main_vid = ctrl.active_view_id().unwrap();
        ctrl.sync_configured_workspaces(&[WorkspaceConfig {
            name: "shell".into(),
            profile: Some("Work".into()),
            project: None,
            desktop: Some(omasium_config::WorkspaceDesktopConfig {
                display: Some("DP-1".into()),
                slot: Some(2),
            }),
            pins: Vec::new(),
            cleanup: None,
        }]);

        let items = ctrl.workspace_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "Main");
        assert!(items[0].is_active);
        assert_eq!(items[1].name, "shell");
        assert_eq!(items[1].profile, "Work");
        assert_eq!(items[1].desktop_display.as_deref(), Some("DP-1"));
        assert_eq!(items[1].desktop_slot, Some(2));

        let effects = ctrl.switch_to_workspace_index(1);
        assert!(effects.contains(&EngineEffect::SetHidden {
            view_id: main_vid,
            hidden: true,
        }));
        assert_eq!(ctrl.workspace_chip_label(), "shell");
        assert_eq!(ctrl.tab_count(), 1);

        let effects_back = ctrl.switch_to_workspace_index(0);
        assert_eq!(ctrl.workspace_chip_label(), "Main");
        assert!(effects_back.contains(&EngineEffect::SetHidden {
            view_id: main_vid,
            hidden: false,
        }));
    }

    #[test]
    fn inline_new_workspace_creates_persists_activates_and_rejects_duplicates() {
        let store = Store::open_in_memory("inline-new-ws").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let main_vid = ctrl.active_view_id().unwrap();

        // Empty name is rejected cleanly.
        assert!(ctrl.create_and_activate_workspace("   ").is_err());

        // Valid name creates, switches immediately, hides prior view, and opens a clean initial tab.
        let (ws_id, created_name, effects) = ctrl
            .create_and_activate_workspace("  Research  ")
            .expect("create workspace succeeds");
        assert_eq!(created_name, "Research");
        assert!(effects.contains(&EngineEffect::SetHidden {
            view_id: main_vid,
            hidden: true,
        }));
        assert_eq!(ctrl.workspace_chip_label(), "Research");
        assert_eq!(ctrl.tab_count(), 1);
        let items = ctrl.workspace_items();
        assert!(
            items
                .iter()
                .any(|w| w.workspace_id == Some(ws_id) && w.name == "Research" && w.is_active)
        );

        // Duplicate name is rejected cleanly.
        assert!(ctrl.create_and_activate_workspace("Research").is_err());
    }

    #[test]
    fn context_menu_tab_actions_duplicate_split_and_close_others() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let first_tid = ctrl.active_tab_id().unwrap();

        let (dup_tid, _) = ctrl.duplicate_tab(first_tid).unwrap();
        assert_ne!(dup_tid, first_tid);
        assert_eq!(ctrl.tab_count(), 2);

        let (split_tid, _) = ctrl.open_url_in_split_view("omasium://draft/").unwrap();
        assert_eq!(ctrl.tab_count(), 3);
        assert!(ctrl.tab(split_tid).unwrap().split_pair_id.is_some());

        let _ = ctrl.close_other_tabs(first_tid).unwrap();
        assert_eq!(ctrl.tab_count(), 1);
        assert_eq!(ctrl.active_tab_id(), Some(first_tid));
    }

    #[test]
    fn move_tab_to_workspace_transfers_live_view_without_reloading_and_keeps_source_valid() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let first_tid = ctrl.active_tab_id().unwrap();
        let (second_tid, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), Some(first_tid), true)
            .unwrap();
        let moved_vid = ctrl.tab(second_tid).unwrap().view_id.expect("live view");

        let (_ws_id, ws_name, _) = ctrl.create_and_activate_workspace("Research").unwrap();
        assert_eq!(ws_name, "Research");
        // Switch back to Main (index 0) and move `second_tid` into Research (index 1).
        let _ = ctrl.switch_to_workspace_index(0);
        assert_eq!(ctrl.tab_count(), 2);

        let (dest_name, effects) = ctrl.move_tab_to_workspace(second_tid, 1).unwrap();
        assert_eq!(dest_name, "Research");
        assert_eq!(ctrl.tab_count(), 1);
        assert_eq!(ctrl.active_tab_id(), Some(first_tid));
        assert!(effects.iter().any(|fx| matches!(
            fx,
            EngineEffect::SetHidden { view_id, hidden: true } if *view_id == moved_vid
        )));

        // Switching to Research finds the exact same live ViewId with zero recreate!
        let _ = ctrl.switch_to_workspace_index(1);
        let transferred = ctrl.tab(second_tid).expect("tab exists in Research");
        assert_eq!(transferred.view_id, Some(moved_vid));
    }

    #[test]
    fn ephemeral_private_workspace_isolates_tabs_and_restores_previous_workspace_on_end() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let main_tid = ctrl.active_tab_id().unwrap();
        assert!(!ctrl.is_private_workspace_active());
        assert_eq!(ctrl.private_workspace_tab_count(), 0);

        let _ = ctrl.switch_or_create_private_workspace(Some(Page::Web(Route::Draft)));
        assert!(ctrl.is_private_workspace_active());
        assert_eq!(ctrl.workspace_chip_label(), "Private");
        assert_eq!(ctrl.private_workspace_tab_count(), 1);
        let priv_tid = ctrl.active_tab_id().unwrap();
        assert!(ctrl.tab(priv_tid).unwrap().is_private);
        assert!(ctrl.move_tab_to_workspace(priv_tid, 0).is_err());

        let (closed_ids, effects) = ctrl.end_private_workspace();
        assert_eq!(closed_ids, vec![priv_tid]);
        assert!(!ctrl.is_private_workspace_active());
        assert_eq!(ctrl.private_workspace_tab_count(), 0);
        assert_eq!(ctrl.active_tab_id(), Some(main_tid));
        assert!(!ctrl.has_closed_tabs_to_reopen());
        assert!(
            effects
                .iter()
                .any(|fx| matches!(fx, EngineEffect::CloseCefView { .. }))
        );
    }

    #[test]
    fn split_view_lifecycle_tracks_both_visible_views_focus_ratio_swap_axis_and_replace() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let t1 = ctrl.active_tab_id().unwrap();
        let (t2, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), Some(t1), false)
            .unwrap();
        let (t3, _) = ctrl
            .open_new_tab(Page::Web(Route::Controls), Some(t1), false)
            .unwrap();

        let _ = ctrl.open_tab_in_split_view(t2).unwrap();
        let split = ctrl.active_split().expect("split active");
        assert_eq!(split.primary, t1);
        assert_eq!(split.secondary, t2);
        let v1 = ctrl.tab(t1).unwrap().view_id.unwrap();
        let v2 = ctrl.tab(t2).unwrap().view_id.unwrap();
        assert!(ctrl.is_view_visible(v1));
        assert!(ctrl.is_view_visible(v2));

        let _ = ctrl.focus_split_pane(SplitPane::Primary).unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(t1));
        assert_eq!(ctrl.set_split_ratio(0.95).unwrap(), 0.75);
        assert_eq!(ctrl.reset_split_ratio().unwrap(), 0.5);

        ctrl.swap_split_panes().unwrap();
        let swapped = ctrl.active_split().unwrap();
        assert_eq!(swapped.primary, t2);
        assert_eq!(swapped.secondary, t1);

        let flipped = ctrl.flip_split_axis().unwrap();
        assert_eq!(flipped, SplitAxis::Vertical);

        // Replacing an already-open split with a third tab succeeds cleanly!
        let _ = ctrl.open_tab_in_split_view(t3).unwrap();
        let replaced = ctrl.active_split().expect("replaced split active");
        assert!(replaced.primary == t3 || replaced.secondary == t3);

        let _ = ctrl.unsplit_active().unwrap();
        assert!(ctrl.active_split().is_none());
    }

    #[test]
    fn workspace_icons_create_update_and_persist_across_sqlite_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium.sqlite");
        {
            let store = Store::open(&db, "test-dev").unwrap();
            let (mut ctrl, _) =
                ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
            ctrl.set_workspace_icon_by_index(0, Some("home".into()))
                .unwrap();
            assert_eq!(ctrl.active_workspace_icon().as_deref(), Some("home"));

            let (_ws_id, name, _) = ctrl
                .create_and_activate_workspace_with_icon("Work", Some("briefcase".into()))
                .unwrap();
            assert_eq!(name, "Work");
            assert_eq!(ctrl.active_workspace_icon().as_deref(), Some("briefcase"));

            let items = ctrl.workspace_items();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].icon.as_deref(), Some("home"));
            assert_eq!(items[1].icon.as_deref(), Some("briefcase"));
        }

        // Reopen from disk and verify BOTH Main icon (app_preferences) and Work icon (workspaces.icon) persist!
        let reopened_store = Store::open(&db, "test-dev").unwrap();
        let (reopened, _) =
            ShellController::new_restoring_or_default(Page::Start, Some(reopened_store), true);
        let items = reopened.workspace_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].icon.as_deref(), Some("home"));
        assert_eq!(items[1].name, "Work");
        assert_eq!(items[1].icon.as_deref(), Some("briefcase"));
    }

    #[test]
    fn tab_folders_group_tabs_pin_unpin_persist_and_ungroup_without_losing_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium.sqlite");
        let store = Store::open(&db, "test-dev").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let t1 = ctrl.active_tab_id().unwrap();
        let (t2, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), Some(t1), false)
            .unwrap();
        let (t3, _) = ctrl
            .open_new_tab(Page::Web(Route::Controls), Some(t1), false)
            .unwrap();

        // Create unpinned tab folder with t1 and move t2 into it; t3 stays ungrouped.
        let fid = ctrl.create_folder_with_tab("Research", t1, false).unwrap();
        ctrl.move_tab_to_folder(t2, Some(fid)).unwrap();

        let folder = ctrl.folder(fid).unwrap();
        assert_eq!(folder.kind, FolderKind::Dynamic);
        assert_eq!(folder.tabs, vec![t1, t2]);
        assert!(folder.pins.is_empty());

        // Rail entries emit 1 Folder entry + 1 ungrouped tab (t3), with no duplicate root rows for t1/t2.
        let entries = ctrl.rail_entries();
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0],
            RailEntry::Folder {
                folder_id,
                contains_active: true,
                item_count: 2,
                ..
            } if folder_id == fid
        ));
        assert!(matches!(entries[1], RailEntry::Tab(tid) if tid == t3));

        // Pin the folder -> promotes to FolderKind::Pinned and converts grouped tabs into persistent pins!
        ctrl.set_folder_pinned(fid, true).unwrap();
        let pinned_folder = ctrl.folder(fid).unwrap();
        assert_eq!(pinned_folder.kind, FolderKind::Pinned);
        assert_eq!(pinned_folder.pins.len(), 2);
        assert!(pinned_folder.tabs.is_empty());
        assert!(ctrl.tab(t1).unwrap().is_pinned());
        assert!(ctrl.tab(t2).unwrap().is_pinned());

        // Unpin the folder -> converts back to FolderKind::Dynamic with both tabs still grouped!
        ctrl.set_folder_pinned(fid, false).unwrap();
        let unpinned_folder = ctrl.folder(fid).unwrap();
        assert_eq!(unpinned_folder.kind, FolderKind::Dynamic);
        assert!(unpinned_folder.pins.is_empty());
        assert_eq!(unpinned_folder.tabs, vec![t1, t2]);
        assert!(!ctrl.tab(t1).unwrap().is_pinned());
        assert_eq!(ctrl.tab(t1).unwrap().folder_id, Some(fid));

        // Reopen from SQLite -> dynamic tab folder & its grouped tabs round-trip cleanly!
        drop(ctrl);
        let reopened_store = Store::open(&db, "test-dev").unwrap();
        let (mut reopened, _) =
            ShellController::new_restoring_or_default(Page::Start, Some(reopened_store), true);
        let folders = reopened.folders_in_active_scope();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].title, "Research");
        assert_eq!(folders[0].kind, FolderKind::Dynamic);
        assert_eq!(folders[0].item_count, 2);

        // Ungrouping dissolves the folder without closing any tabs.
        let reopened_fid = folders[0].id;
        reopened.ungroup_folder(reopened_fid).unwrap();
        assert!(reopened.folders_in_active_scope().is_empty());
        assert_eq!(reopened.tab_count(), 3);
    }

    #[test]
    fn bookmark_folders_create_move_and_dissolve_preserve_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium.sqlite");
        let store = Store::open(&db, "test-dev").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));

        // Empty folder persists in SQLite immediately.
        let created = ctrl.create_bookmark_folder("Dev / Rust").unwrap();
        assert_eq!(created, "dev/rust");
        assert_eq!(ctrl.bookmark_folders(), vec!["dev/rust".to_owned()]);

        // Save active page directly into that folder.
        assert!(ctrl.save_active_bookmark_in_folder(Some("dev/rust")));
        let active_bm = ctrl.active_bookmark_record().expect("active bookmark");
        assert_eq!(active_bm.path_tags, "dev/rust");

        // Move bookmark to a new folder and back.
        ctrl.move_bookmark_to_folder(active_bm.id, Some("reading"))
            .unwrap();
        assert_eq!(ctrl.active_bookmark_record().unwrap().path_tags, "reading");
        assert_eq!(
            ctrl.bookmark_folders(),
            vec!["dev/rust".to_owned(), "reading".to_owned()]
        );

        // Dissolving "reading" removes the folder while preserving the bookmark safely in Unfiled!
        let moved = ctrl.delete_bookmark_folder("reading").unwrap();
        assert_eq!(moved, 1);
        assert_eq!(ctrl.active_bookmark_record().unwrap().path_tags, "");
        assert_eq!(ctrl.bookmark_folders(), vec!["dev/rust".to_owned()]);
    }

    #[test]
    fn rail_drag_drop_reorders_groups_pins_and_unpins_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("dnd.sqlite");
        let store = Store::open(&db, "test-dev").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let (t2, _) = ctrl
            .open_new_tab(
                Page::Web(Route::Web("https://rust-lang.org".into())),
                None,
                false,
            )
            .unwrap();
        let (t3, _) = ctrl
            .open_new_tab(Page::Web(Route::Web("https://docs.rs".into())), None, false)
            .unwrap();

        // Reorder t3 before t2.
        ctrl.handle_rail_tab_drop(t3, RailDropTarget::BeforeTab(t2))
            .unwrap();
        let tabs = ctrl
            .state()
            .window(ctrl.window_id())
            .map(|w| w.tabs.clone())
            .unwrap_or_default();
        assert!(tabs.iter().position(|&id| id == t3) < tabs.iter().position(|&id| id == t2));

        // Drop t2 into a tab-group folder, then pull it back out to OpenUnfiledZone.
        let t1 = ctrl.active_tab_id().unwrap();
        let fid = ctrl.create_folder_with_tab("Docs", t1, false).unwrap();
        ctrl.handle_rail_tab_drop(t2, RailDropTarget::IntoFolder(fid))
            .unwrap();
        assert_eq!(ctrl.tab(t2).unwrap().folder_id, Some(fid));
        ctrl.handle_rail_tab_drop(t2, RailDropTarget::OpenUnfiledZone)
            .unwrap();
        assert_eq!(ctrl.tab(t2).unwrap().folder_id, None);

        // Drop t3 onto PinnedZone -> pins it; drop pin onto OpenUnfiledZone -> unpins it.
        ctrl.handle_rail_tab_drop(t3, RailDropTarget::PinnedZone)
            .unwrap();
        let pin_id = ctrl.tab(t3).unwrap().pin_id.expect("pinned via drop");
        ctrl.handle_rail_pin_drop(pin_id, RailDropTarget::OpenUnfiledZone)
            .unwrap();
        assert_eq!(ctrl.tab(t3).unwrap().pin_id, None);
    }

    #[test]
    fn multi_profile_isolation_site_permissions_and_zoom_persist_per_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("profiles.sqlite");
        let store = Store::open(&db, "test-dev").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));

        let main_vid = ctrl.active_view_id().unwrap();
        ctrl.on_cef_committed(
            main_vid,
            1,
            &Route::Web("https://main-only.example.org/".into()),
        );
        assert_eq!(ctrl.recent_visits(6).len(), 1);
        // Create isolated "Work" profile and assign to a new named workspace.
        let work_pid = ctrl.create_profile("Work").unwrap();
        let (_, _, _) = ctrl
            .create_and_activate_workspace_with_profile(
                "Engineering",
                Some("code".into()),
                Some(work_pid),
            )
            .unwrap();
        let (work_tab, _) = ctrl
            .open_new_tab(
                Page::Web(Route::Web("https://meet.example.com/room".into())),
                None,
                true,
            )
            .unwrap();
        let work_vid = ctrl.tab(work_tab).unwrap().view_id.expect("live view");
        assert!(
            ctrl.view_profile_storage_key(work_vid).is_some(),
            "non-default Work profile must emit a distinct CEF storage_key"
        );

        assert!(ctrl.recent_visits(6).is_empty());
        // Site permission & per-host zoom persist scoped to the Work profile.
        let (pid_str, pname, is_priv) = ctrl.profile_info_for_view(work_vid);
        assert_eq!(pname, "Work");
        assert!(!is_priv);
        ctrl.record_site_permission(
            &pid_str,
            "https://meet.example.com",
            "camera",
            SitePermissionDecision::Allow,
            false,
        );
        assert_eq!(
            ctrl.site_permission_for_view(work_vid, "https://meet.example.com", "camera"),
            Some(SitePermissionDecision::Allow)
        );
        ctrl.save_zoom_for_view(work_vid, "https://meet.example.com/room", 1.5);
        assert_eq!(
            ctrl.saved_zoom_for_view_url(work_vid, "https://meet.example.com/other"),
            Some(1.5)
        );

        // view-source: URLs resolve cleanly while dangerous schemes stay rejected.
        assert!(Route::resolve_navigable("view-source:https://example.com").is_some());
        assert!(Route::resolve_navigable("view-source:file:///etc/passwd").is_none());
    }

    #[test]
    fn ram_engine_ticks_switches_presets_and_freezes_and_wakes_background_tabs() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let (bg_tab, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), None, false)
            .unwrap();
        let bg_vid = ctrl.tab(bg_tab).unwrap().view_id.expect("bg view");

        // Switch presets cleanly and confirm synthetic CDP pressure stays forbidden.
        ctrl.set_memory_preset(MemoryPreset::Light);
        assert_eq!(ctrl.memory_preset(), MemoryPreset::Light);
        let status = ctrl.memory_status();
        assert!(status.synthetic_cdp_pressure_disabled);
        assert_eq!(status.policy_preset, MemoryPreset::Light);

        // Live Linux tick returns telemetry report and populates headroom.
        let (_tick_effects, report) = ctrl.tick_ram_engine();
        assert!(report.is_some());

        // Manual freeze puts eligible hidden tab into T3Frozen and emits CDP freeze effect.
        let (frozen_count, freeze_effects) = ctrl.freeze_idle_tabs_now();
        assert_eq!(frozen_count, 1);
        assert_eq!(ctrl.tab(bg_tab).unwrap().tier(), TabLifecycleTier::T3Frozen);
        assert!(
            freeze_effects.contains(&EngineEffect::SetWebLifecycleState {
                view_id: bg_vid,
                frozen: true,
            })
        );

        // Activating the frozen tab wakes it instantaneously (zero reload) and emits thaw effect.
        let wake_effects = ctrl.activate_tab(bg_tab).unwrap();
        assert_eq!(
            ctrl.tab(bg_tab).unwrap().tier(),
            TabLifecycleTier::T0Focused
        );
        assert!(wake_effects.contains(&EngineEffect::SetWebLifecycleState {
            view_id: bg_vid,
            frozen: false,
        }));
    }

    #[test]
    fn live_ack_mode_defers_freeze_and_protects_beforeunload_drafts() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        ctrl.set_live_lifecycle_ack_mode(true);
        let (bg_tab, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), None, false)
            .unwrap();
        let bg_vid = ctrl.tab(bg_tab).unwrap().view_id.expect("bg view");

        // Under live_ack_mode, freeze emits CDP command but does NOT mark T3Frozen until ack.
        let (issued, freeze_effects) = ctrl.freeze_idle_tabs_now();
        assert_eq!(issued, 1);
        assert!(
            freeze_effects.contains(&EngineEffect::SetWebLifecycleState {
                view_id: bg_vid,
                frozen: true,
            })
        );
        assert_eq!(ctrl.tab(bg_tab).unwrap().tier(), TabLifecycleTier::T2Hidden);

        // Once omasium-cef acknowledges Page.setWebLifecycleState("frozen"), tier commits.
        let _ = ctrl.on_web_lifecycle_state_applied(bg_vid, true, true);
        assert_eq!(ctrl.tab(bg_tab).unwrap().tier(), TabLifecycleTier::T3Frozen);

        // Cooperative hibernation close emits CloseCefView(forced: false) without destroying the tab,
        // and BeforeUnloadCancelled aborts hibernation and marks ActiveDraft protection.
        let _ = ctrl.state.hibernate_tab(bg_tab, &mut ctrl.engine);
        let _ = ctrl.state.process_engine_events(&mut ctrl.engine);
        let close_fx = ctrl.engine.drain_effects();
        assert!(close_fx.contains(&EngineEffect::CloseCefView {
            view_id: bg_vid,
            forced: false,
        }));
        assert!(ctrl.tab(bg_tab).unwrap().view_id.is_some());
        assert!(ctrl.on_before_unload_requested(bg_vid, false));

        let _ = ctrl.on_before_unload_cancelled(bg_vid);
        let tab = ctrl.tab(bg_tab).unwrap();
        assert_eq!(tab.view_id, Some(bg_vid));
        assert!(tab.lifecycle.active_draft);
        assert!(tab.lifecycle.before_unload_protected);
    }

    #[test]
    fn live_cross_window_detach_and_reattach_preserves_view_id_private_and_profile_without_reload()
    {
        let (mut win1, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let work_pid = win1.create_profile("Work").unwrap();
        let (work_tab, _) = win1
            .open_new_tab_in_profile(Page::Web(Route::Draft), None, Some(work_pid), true)
            .unwrap();
        let work_vid = win1.tab(work_tab).unwrap().view_id.expect("work view");

        // Detach live tab from Window 1 -> zero CloseCefView!
        let (transfer, detach_fx) = win1.detach_tab_live(work_tab).unwrap();
        assert_eq!(transfer.view_id, Some(work_vid));
        assert_eq!(transfer.profile_name, "Work");
        assert!(!transfer.is_private);
        assert!(
            !detach_fx
                .iter()
                .any(|fx| matches!(fx, EngineEffect::CloseCefView { view_id, .. } if *view_id == work_vid)),
            "live detach must NEVER close the backing CEF view"
        );
        assert_eq!(win1.tab_count(), 1);

        // Adopt directly into new Window 2 -> zero CreateCefView, same ViewId & profile!
        let (win2, attach_fx) = ShellController::new_with_detached_tab(&transfer, None);
        assert!(
            !attach_fx
                .iter()
                .any(|fx| matches!(fx, EngineEffect::CreateCefView { .. })),
            "live attach must NEVER recreate/reload the CEF view"
        );
        assert_eq!(win2.tab_count(), 1);
        assert_eq!(win2.active_view_id(), Some(work_vid));
        assert_eq!(win2.active_profile_name(), "Work");
        assert!(win2.view_profile_storage_key(work_vid).is_some());

        // Private tab live detach -> new Private window keeps is_private = true and zero reload.
        let _ = win1.switch_or_create_private_workspace(Some(Page::Web(Route::Journal)));
        let (priv_tab, _) = win1
            .open_new_tab(Page::Web(Route::Controls), None, true)
            .unwrap();
        let priv_vid = win1.tab(priv_tab).unwrap().view_id.expect("private view");
        let (priv_transfer, priv_detach_fx) = win1.detach_tab_live(priv_tab).unwrap();
        assert!(priv_transfer.is_private);
        assert_eq!(priv_transfer.view_id, Some(priv_vid));
        assert!(!priv_detach_fx.iter().any(
            |fx| matches!(fx, EngineEffect::CloseCefView { view_id, .. } if *view_id == priv_vid)
        ));
        let (priv_win2, priv_attach_fx) =
            ShellController::new_with_detached_tab(&priv_transfer, None);
        assert!(priv_win2.is_private_workspace_active());
        assert_eq!(priv_win2.active_view_id(), Some(priv_vid));
        assert!(
            !priv_attach_fx
                .iter()
                .any(|fx| matches!(fx, EngineEffect::CreateCefView { .. }))
        );
    }

    #[test]
    fn background_agent_tab_resists_freezing_and_wakes_silently_without_focus_steal() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://owner.example/docs".into())),
            None,
        );
        let owner_tab = ctrl.active_tab_id().unwrap();
        let (agent_tab, _) = ctrl
            .open_new_tab(
                Page::Web(Route::Web("https://agent.example/dashboard".into())),
                Some(owner_tab),
                false,
            )
            .unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(owner_tab));

        // While protected by an active agent-control grant, background freezing skips `agent_tab`.
        let _ = ctrl.set_tab_agent_protection(agent_tab, "agent-control", true);
        let (protected_frozen, protected_fx) = ctrl.freeze_idle_tabs_now();
        assert_eq!(
            protected_frozen, 0,
            "active agent-controlled background tab must not be frozen"
        );
        assert!(protected_fx.is_empty());

        // Once the grant is cleared, freezing can proceed normally.
        let _ = ctrl.set_tab_agent_protection(agent_tab, "agent-control", false);
        let (frozen_count, freeze_fx) = ctrl.freeze_idle_tabs_now();
        assert_eq!(frozen_count, 1);
        let agent_vid = ctrl.tab(agent_tab).unwrap().view_id.unwrap();
        assert!(freeze_fx.iter().any(|fx| matches!(
            fx,
            EngineEffect::SetWebLifecycleState { view_id, frozen: true } if *view_id == agent_vid
        )));
        ctrl.on_web_lifecycle_state_applied(agent_vid, true, true);
        assert_eq!(
            ctrl.tab(agent_tab).unwrap().tier(),
            TabLifecycleTier::T3Frozen
        );

        // Waking the frozen background tab for automation thaws it silently without activating it.
        let (woken_vid, wake_fx) = ctrl.wake_tab_in_background(agent_tab).unwrap();
        assert_eq!(woken_vid, agent_vid);
        assert_eq!(
            ctrl.active_tab_id(),
            Some(owner_tab),
            "wake_tab_in_background must never steal active tab focus"
        );
        assert!(
            wake_fx.iter().any(|fx| matches!(
                fx,
                EngineEffect::SetWebLifecycleState { view_id, frozen: false } if *view_id == agent_vid
            )),
            "expected thaw effect for frozen background tab: {wake_fx:?}"
        );
    }
}
